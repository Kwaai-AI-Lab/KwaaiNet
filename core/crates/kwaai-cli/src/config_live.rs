//! The running node's config: one snapshot, replaced only by a validated reload.
//!
//! `run-node` reads `config.yaml` once, at start-up, applies its CLI flags,
//! and installs the result here. From then on every daemon-side consumer —
//! the gRPC service and everything it calls into `shard_cmd`, `rag_cmd`,
//! `peers_view` and friends, and the announce loop in `node_native` — takes
//! its config from [`ConfigStore::snapshot`], never from the file.
//!
//! Why: the file is the operator's, and it changes under a live node — `config
//! set`, a hand edit, a half-finished write. Re-reading it per run made a
//! mid-write file fail runs on a live node, and made keys change without
//! anyone asking. Now a file change takes effect only when someone asks for it
//! with [`ConfigStore::reload`], which rejects a file that does not parse or
//! validate and keeps the old snapshot, or changes it through the node with
//! [`ConfigStore::edit`]. The `config_reload` and `config_set` ops call them.
//!
//! A run takes the snapshot once, at its start, as an `Arc`, so a reload never
//! changes a run already in flight — only the runs that start after it.
//!
//! # What a reload applies
//!
//! | Key | On reload | Read by |
//! |-----|-----------|---------|
//! | `shard.max_tokens`, `shard.forward_chain.originate`, `shard.local_route` | applied | each `ShardRun` |
//! | `reputation.enabled` | applied | each run and peer listing; an open subscription keeps the value it began with |
//! | `rag_kbs`, `rag` | applied | each RAG op |
//! | `announce_online_without_shard`, `contribute.auto_update` | applied | each announce tick |
//! | everything else | restart | read once at start-up: listeners and ports, identity, the swarm, the model and block range the node serves, supervised children, log level |
//!
//! [`LIVE_KEYS`] is that table in code. A key is listed only when the code
//! really reads it per operation: claiming a change applied when it did not is
//! the failure this avoids. [`merge_live`] copies exactly those keys, and does
//! not compile until a new config field is put on one side or the other.
//!
//! A restart-required key that differs in the file is **not** put into the
//! snapshot: the snapshot keeps the running value, so nothing in the daemon
//! reports a port or a model it is not actually using. [`Change`] reports it
//! instead. `start`'s CLI flags only touch restart-required keys, so they stay
//! applied across a reload and never reach `config.yaml`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

use anyhow::{Context, Result};
use serde_yaml::{Mapping, Value};
use tracing::{debug, error, info};

use crate::config::{
    ContributeConfig, ForwardChainConfig, KwaaiNetConfig, ReputationConfig, ShardConfig,
};
use crate::config_edit::{invalid, Edit};

// ---------------------------------------------------------------------------
// Which keys a running node applies without a restart
// ---------------------------------------------------------------------------

/// Keys (or whole sub-trees) the node reads per operation. See the module
/// docs; [`merge_live`] must copy exactly these.
pub const LIVE_KEYS: &[&str] = &[
    "shard.max_tokens",
    "shard.forward_chain.originate",
    "shard.local_route",
    "reputation.enabled",
    "rag_kbs",
    "rag",
    "announce_online_without_shard",
    "contribute.auto_update",
];

/// Does a change to the dotted `key` need a restart to reach the running
/// node? True for a key nobody has classified.
pub fn restart_required(key: &str) -> bool {
    !LIVE_KEYS.iter().any(|live| {
        key == *live
            || key
                .strip_prefix(live)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// `running` with the [`LIVE_KEYS`] taken from `fresh`.
///
/// The patterns have no `..`, so a new config field is a compile error here
/// until it is copied (live) or bound to `_` (restart).
fn merge_live(running: &KwaaiNetConfig, fresh: &KwaaiNetConfig) -> KwaaiNetConfig {
    let KwaaiNetConfig {
        shard,
        reputation,
        contribute,
        rag_kbs,
        rag,
        announce_online_without_shard,
        // Listeners, ports and identity.
        port: _,
        grpc_port: _,
        public_name: _,
        public_ip: _,
        public_port: _,
        announce_addr: _,
        identity_key: _,
        // The swarm: transport, behaviour, peers and DHT mode.
        no_relay: _,
        force_private: _,
        native_p2p: _,
        enable_upnp: _,
        enable_mdns: _,
        enable_quic: _,
        ipv6: _,
        only_global_ips: _,
        max_connections: _,
        identify_min_confirmations: _,
        identify_timeout_secs: _,
        initial_peers: _,
        trusted_relays: _,
        decentralized_dht: _,
        dht_replication: _,
        announce_self: _,
        // What the node serves (the SIGHUP re-announce moves the range).
        model: _,
        model_dht_prefix: _,
        model_repository: _,
        blocks: _,
        start_block: _,
        start_block_auto: _,
        // Local inference, supervised children and the announce record.
        use_gpu: _,
        inference_url: _,
        ollama_manage: _,
        ollama_port: _,
        vpk_enabled: _,
        vpk_mode: _,
        vpk_local_port: _,
        storage: _,
        auto_rebalance: _,
        rebalance_interval_secs: _,
        rebalance_min_redundancy: _,
        // Process set-up.
        health_monitoring: _,
        log_level: _,
    } = fresh;
    let ShardConfig {
        max_tokens,
        local_route,
        forward_chain: ForwardChainConfig {
            originate,
            serve: _,
        },
        // Read by the `shard serve` child when it starts.
        backend: _,
        kv_idle_secs: _,
        kv_max_sessions: _,
        #[cfg(feature = "synthetic")]
            synthetic: _,
    } = shard;
    let ReputationConfig {
        enabled,
        max_observations_per_peer: _,
    } = reputation;
    let ContributeConfig {
        auto_update,
        // Which children the supervisor starts.
        storage: _,
        shards: _,
    } = contribute;

    let mut next = running.clone();
    next.shard.max_tokens = *max_tokens;
    next.shard.local_route = *local_route;
    next.shard.forward_chain.originate = *originate;
    next.reputation.enabled = *enabled;
    next.contribute.auto_update = *auto_update;
    next.rag_kbs = rag_kbs.clone();
    next.rag = rag.clone();
    next.announce_online_without_shard = *announce_online_without_shard;
    next
}

/// The config as a YAML value with every field present: what the node
/// effectively runs with. Every comparison of two typed configs goes through
/// this, never plain `to_value`.
///
/// Plain serialization skips some structs while they equal their default
/// (`shard`, `shard.forward_chain`, `reputation`, `contribute`) and writes
/// all their fields the moment one differs. Diffing that shows the default
/// siblings as changed too — `shard.max_tokens` going from unset to 99 would
/// also report `shard.backend`. Expanding them on both sides makes a diff
/// list only what really changed. A struct given a new skip-when-default
/// attribute must be added here.
pub fn effective_value(cfg: &KwaaiNetConfig) -> Result<Value> {
    let mut v = serde_yaml::to_value(cfg).context("serializing config")?;
    let mut shard = serde_yaml::to_value(&cfg.shard).context("serializing config")?;
    shard
        .as_mapping_mut()
        .context("shard serializes as a mapping")?
        .insert(
            Value::String("forward_chain".into()),
            serde_yaml::to_value(&cfg.shard.forward_chain).context("serializing config")?,
        );
    let reputation = serde_yaml::to_value(&cfg.reputation).context("serializing config")?;
    let contribute = serde_yaml::to_value(&cfg.contribute).context("serializing config")?;
    let map = v
        .as_mapping_mut()
        .context("config serializes as a mapping")?;
    // Replace, not fill: a struct that is present may still have skipped a
    // default sub-struct (`shard.forward_chain`).
    map.insert(Value::String("shard".into()), shard);
    map.insert(Value::String("reputation".into()), reputation);
    map.insert(Value::String("contribute".into()), contribute);
    Ok(v)
}

/// Dotted leaf paths whose values differ between two documents. Mappings are
/// compared key by key — a mapping on one side and nothing on the other
/// counts as an empty mapping, so the paths are always leaves (`shard` going
/// from absent to `{max_tokens: 5}` is `shard.max_tokens`, not `shard`).
pub fn diff_paths(a: &Value, b: &Value) -> Vec<String> {
    let mut out = Vec::new();
    diff_into(Some(a), Some(b), "", &mut out);
    out
}

fn diff_into(a: Option<&Value>, b: Option<&Value>, prefix: &str, out: &mut Vec<String>) {
    let empty = Mapping::new();
    let as_map = |v: Option<&Value>| match v {
        Some(Value::Mapping(m)) => Some(m.clone()),
        None => Some(empty.clone()),
        _ => None,
    };
    let either_map = matches!(a, Some(Value::Mapping(_))) || matches!(b, Some(Value::Mapping(_)));
    if either_map {
        if let (Some(ma), Some(mb)) = (as_map(a), as_map(b)) {
            let mut keys: Vec<&Value> = ma.keys().collect();
            for k in mb.keys() {
                if !ma.contains_key(k) {
                    keys.push(k);
                }
            }
            for k in keys {
                diff_into(ma.get(k), mb.get(k), &join(prefix, &key_text(k)), out);
            }
            return;
        }
    }
    if a != b && !prefix.is_empty() {
        out.push(prefix.to_string());
    }
}

pub(crate) fn key_text(k: &Value) -> String {
    match k {
        Value::String(s) => s.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
    }
}

pub(crate) fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

/// Serialises config.yaml writers inside one process, so a reload cannot
/// interleave with a read-modify-write and drop it.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Take the in-process config write lock. A panic while it was held leaves
/// nothing half-done in memory, so poisoning is ignored.
pub fn write_lock() -> MutexGuard<'static, ()> {
    WRITE_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a change to a running node's config did. Keys are dotted leaf paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Change {
    /// Keys whose value in the file differs from what the node last read.
    pub changed: Vec<String>,
    /// The subset of `changed` the node only picks up on a restart.
    pub restart_required: Vec<String>,
    /// Every key now waiting for a restart, from this change or an earlier one.
    pub restart_pending: Vec<String>,
}

/// The node's config snapshot and the only way to change it.
pub struct ConfigStore {
    /// The file a reload reads and a persisted update writes.
    path: PathBuf,
    state: RwLock<State>,
}

struct State {
    /// What operations read: the start-up config with the start flags
    /// applied, and the live keys refreshed since.
    running: Arc<KwaaiNetConfig>,
    /// config.yaml as the node started with it (no start flags).
    started: KwaaiNetConfig,
    /// config.yaml as last read or written by this node.
    file: KwaaiNetConfig,
}

/// What a change makes of the two copies a store holds.
struct Next {
    running: KwaaiNetConfig,
    file: KwaaiNetConfig,
}

impl ConfigStore {
    /// A store over `config.yaml` whose first snapshot is `running` — the
    /// config start-up already loaded, with the start flags applied.
    pub fn new(running: KwaaiNetConfig) -> Self {
        Self::with_path(running, crate::config::config_file())
    }

    /// [`new`](Self::new) over an explicit file, which is read here, flag-free,
    /// to compare later edits with.
    pub fn with_path(running: KwaaiNetConfig, path: PathBuf) -> Self {
        let file = match KwaaiNetConfig::read_from(&path) {
            Ok((file, _)) => file,
            Err(_) if !path.exists() => KwaaiNetConfig::default(),
            Err(_) => running.clone(),
        };
        Self {
            path,
            state: RwLock::new(State {
                running: Arc::new(running),
                started: file.clone(),
                file,
            }),
        }
    }

    /// The current snapshot. Take it once per run or op and use that `Arc`
    /// throughout, so a reload part-way through cannot mix two configs.
    pub fn snapshot(&self) -> Arc<KwaaiNetConfig> {
        self.read().running.clone()
    }

    /// The file this store reads and writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keys whose value in the file waits for a restart.
    pub fn restart_pending(&self) -> Result<Vec<String>> {
        self.read().restart_pending()
    }

    /// Re-read the file, validate it, and make its live keys the snapshot for
    /// new runs.
    ///
    /// A file that is missing, unreadable, unparsable or invalid is an error
    /// and the snapshot is left exactly as it was.
    pub fn reload(&self) -> Result<Change> {
        let guard = write_lock();
        if !self.path.exists() {
            return Err(invalid(format!("{} does not exist", self.path.display())));
        }
        let mut fresh = crate::config_edit::load_file(&self.path)?;
        validate(&fresh)
            .map_err(|e| invalid(format!("{} is not valid: {e:#}", self.path.display())))?;
        fresh.normalise();
        let changed = diff_paths(
            &effective_value(&self.read().file)?,
            &effective_value(&fresh)?,
        );
        let next = Next {
            running: fresh.clone(),
            file: fresh,
        };
        let change = Change {
            restart_required: changed
                .iter()
                .filter(|k| restart_required(k))
                .cloned()
                .collect(),
            changed,
            restart_pending: self.adopt(next, &guard)?,
        };
        info!(?change, "config reloaded from {}", self.path.display());
        Ok(change)
    }

    /// Validate `edit`, write it to the file, and make its live keys the
    /// snapshot. An invalid edit changes neither. Only the edit reaches the
    /// snapshot: anything else in the file waits for a [`reload`](Self::reload).
    pub fn edit(&self, edit: &Edit) -> Result<Change> {
        let guard = write_lock();
        let next =
            self.edited(|cfg| Ok(crate::config_edit::apply(&effective_value(cfg)?, edit)?.config))?;
        let applied = crate::config_edit::apply_to_file(&self.path, edit, &guard)?;
        Ok(Change {
            changed: applied.changed,
            restart_required: applied.restart_required,
            restart_pending: self.adopt(next, &guard)?,
        })
    }

    /// Change config the daemon itself owns — `rag_init` registering a KB —
    /// as an [`edit`](Self::edit) of only the keys `mutate` changes. It runs
    /// once on the file and once on the snapshot, which may differ.
    ///
    /// A file that exists but cannot be parsed is an error, and neither copy
    /// changes. Writing over it would destroy whatever the operator was in the
    /// middle of; the change can be retried once the file is fixed.
    pub fn update_persisted(&self, mutate: impl Fn(&mut KwaaiNetConfig)) -> Result<()> {
        let guard = write_lock();
        let next = self.edited(|cfg| {
            let mut cfg = cfg.clone();
            mutate(&mut cfg);
            Ok(cfg)
        })?;
        let edit = crate::config_edit::read_doc(&self.path)
            .and_then(|doc| {
                crate::config_edit::edit_from_mutation(&doc, |c| {
                    mutate(c);
                    Ok(())
                })
            })
            .context("the change was not saved")?;
        crate::config_edit::apply_to_file(&self.path, &edit, &guard)?;
        self.adopt(next, &guard)?;
        Ok(())
    }

    /// The snapshot, and the file as last read, each with one change applied.
    fn edited(&self, change: impl Fn(&KwaaiNetConfig) -> Result<KwaaiNetConfig>) -> Result<Next> {
        let state = self.read();
        Ok(Next {
            running: change(&state.running)?,
            file: change(&state.file)?,
        })
    }

    /// Fail if a persisted update would, because the file does not parse. For
    /// ops that must not create or delete data they then cannot register.
    pub fn ensure_readable(&self) -> Result<()> {
        if self.path.exists() {
            KwaaiNetConfig::read_from(&self.path)
                .context("nothing was changed; fix the file and retry")?;
        }
        Ok(())
    }

    /// Take the block range the SIGHUP re-announce just moved to: the node is
    /// serving it, so it is neither stale in the snapshot nor waiting for a
    /// restart.
    pub fn follow_block_range(&self, start_block: Option<u32>, blocks: u32) {
        let _write = write_lock();
        let mut guard = self.write();
        let state = &mut *guard;
        let running = Arc::make_mut(&mut state.running);
        for cfg in [running, &mut state.started, &mut state.file] {
            cfg.start_block = start_block;
            cfg.blocks = blocks;
        }
    }

    /// Take the live keys of `next` into the snapshot; returns the keys now
    /// waiting for a restart. The caller has validated.
    fn adopt(&self, next: Next, _locked: &MutexGuard<'static, ()>) -> Result<Vec<String>> {
        let mut state = self.write();
        state.running = Arc::new(merge_live(&state.running, &next.running));
        state.file = next.file;
        state.restart_pending()
    }

    /// Answer a `load_or_create` that should not have happened — see
    /// [`KwaaiNetConfig::load_or_create`].
    pub(crate) fn snapshot_from_stray_load(&self) -> KwaaiNetConfig {
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Ordering::Relaxed) {
            error!(
                "KwaaiNetConfig::load_or_create called inside the running node; answering \
                 from the config snapshot. This is a bug — take config from \
                 config_live. Call site:\n{}",
                std::backtrace::Backtrace::force_capture()
            );
        } else {
            debug!("KwaaiNetConfig::load_or_create answered from the config snapshot");
        }
        (*self.snapshot()).clone()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn restart_pending(&self) -> Result<Vec<String>> {
        let paths = diff_paths(
            &effective_value(&self.started)?,
            &effective_value(&self.file)?,
        );
        Ok(paths.into_iter().filter(|k| restart_required(k)).collect())
    }
}

/// A store over `config.yaml` for a server spawned without `run-node`, as
/// tests do.
impl From<KwaaiNetConfig> for ConfigStore {
    fn from(running: KwaaiNetConfig) -> Self {
        Self::new(running)
    }
}

/// The process's store, once `run-node` has installed one.
static LIVE: OnceLock<Arc<ConfigStore>> = OnceLock::new();

/// Make `store` the process's config. `run-node` calls this once, before it
/// starts anything that reads config; a second call is ignored and returns
/// `false`.
pub fn install(store: Arc<ConfigStore>) -> bool {
    LIVE.set(store).is_ok()
}

/// The installed store, or `None` outside the running node.
pub fn installed() -> Option<&'static Arc<ConfigStore>> {
    LIVE.get()
}

/// The running node's snapshot; outside it, a fresh read of the file.
///
/// For code shared between the CLI and the node that has no config in hand —
/// [`KwaaiNetConfig::announce_state`], the auto-update gate. Inside the node it
/// never touches the file.
pub fn current_or_load() -> Result<Arc<KwaaiNetConfig>> {
    match installed() {
        Some(store) => Ok(store.snapshot()),
        None => KwaaiNetConfig::load_or_create().map(Arc::new),
    }
}

/// Where config comes from for code both the CLI and the node run, such as
/// `rag_cmd::init_kb`.
pub enum ConfigSource<'a> {
    /// The CLI: read the file now, write only what changed straight back.
    Disk,
    /// The running node: its snapshot, and [`ConfigStore::update_persisted`].
    Live(&'a ConfigStore),
}

impl ConfigSource<'_> {
    /// The config to read from.
    pub fn current(&self) -> Result<Arc<KwaaiNetConfig>> {
        match self {
            ConfigSource::Disk => KwaaiNetConfig::load_or_create().map(Arc::new),
            ConfigSource::Live(store) => Ok(store.snapshot()),
        }
    }

    /// See [`ConfigStore::ensure_readable`]. Off the node, `current` reads the
    /// file and fails first.
    pub fn ensure_readable(&self) -> Result<()> {
        match self {
            ConfigSource::Disk => Ok(()),
            ConfigSource::Live(store) => store.ensure_readable(),
        }
    }

    /// Apply `edit` and persist it.
    pub fn update(&self, edit: impl Fn(&mut KwaaiNetConfig)) -> Result<()> {
        match self {
            ConfigSource::Disk => {
                let doc = crate::config_edit::read_doc(&crate::config::config_file())?;
                let edit = crate::config_edit::edit_from_mutation(&doc, |cfg| {
                    edit(cfg);
                    Ok(())
                })?;
                crate::config_write::via_file(&edit).map(drop)
            }
            ConfigSource::Live(store) => store.update_persisted(edit),
        }
    }
}

/// What a reload refuses beyond a parse failure: values start-up would accept
/// but that would break the ops that read them.
fn validate(cfg: &KwaaiNetConfig) -> Result<()> {
    let problems = problems(cfg);
    anyhow::ensure!(problems.is_empty(), "{}", problems.join("; "));
    Ok(())
}

/// Every reason [`validate`] would refuse `cfg`.
pub(crate) fn problems(cfg: &KwaaiNetConfig) -> Vec<String> {
    let mut out = Vec::new();
    if cfg.model.trim().is_empty() {
        out.push("model is empty".to_string());
    }
    for name in cfg.rag_kbs.keys() {
        if let Err(e) = crate::config::validate_kb_name(name) {
            out.push(format!("rag_kbs.{name}: {e:#}"));
        }
    }
    #[cfg(feature = "storage")]
    for (name, kb) in cfg
        .rag_kbs
        .iter()
        .map(|(n, k)| (n.as_str(), k))
        .chain(cfg.rag.as_ref().map(|k| ("rag", k)))
    {
        if let Some(tid) = kb.tenant_id.as_deref() {
            if let Err(e) = tid.parse::<uuid::Uuid>() {
                out.push(format!("KB '{name}': tenant_id {tid:?} is not a UUID: {e}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::StartOverrides;

    /// A store over a config file in a fresh tempdir, started the way
    /// `run-node` starts one: the file's config with `overrides` applied.
    fn store_over(
        file: &KwaaiNetConfig,
        overrides: StartOverrides,
    ) -> (tempfile::TempDir, PathBuf, ConfigStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        file.save_to(&path).expect("write config");
        let mut running = file.clone();
        overrides.apply_to(&mut running);
        let store = ConfigStore::with_path(running, path.clone());
        (dir, path, store)
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    /// Change every live key, and one restart key beside each nested live
    /// one: the merge must take exactly the live ones.
    #[test]
    fn merge_live_copies_exactly_the_live_keys() {
        let running = KwaaiNetConfig::default();
        let mut fresh = running.clone();
        fresh.shard.max_tokens = Some(7);
        fresh.shard.forward_chain.originate = !running.shard.forward_chain.originate;
        fresh.shard.local_route = Some(crate::config::LocalRoute::Never);
        fresh.reputation.enabled = !running.reputation.enabled;
        fresh.announce_online_without_shard = !running.announce_online_without_shard;
        fresh.contribute.auto_update = !running.contribute.auto_update;
        fresh.set_rag_kb("kb1", crate::config::RagConfig::default());
        fresh.rag = Some(crate::config::RagConfig::default());
        let live_only = effective_value(&fresh).unwrap();

        fresh.shard.kv_idle_secs = Some(9_999);
        fresh.shard.forward_chain.serve = !running.shard.forward_chain.serve;
        fresh.reputation.max_observations_per_peer += 1;
        fresh.contribute.storage = !running.contribute.storage;
        fresh.model = "org/Other".into();
        fresh.port = running.port.wrapping_add(1);

        let merged = effective_value(&merge_live(&running, &fresh)).unwrap();
        assert_eq!(diff_paths(&live_only, &merged), Vec::<String>::new());

        // And the table names every one of them, each covering a real change.
        let changed = diff_paths(&effective_value(&running).unwrap(), &merged);
        for key in &changed {
            assert!(!restart_required(key), "{key} was merged but not listed");
        }
        for live in LIVE_KEYS {
            assert!(
                changed
                    .iter()
                    .any(|k| k == live || k.starts_with(&format!("{live}."))),
                "{live} is listed but was not merged: {changed:?}"
            );
        }
    }

    #[test]
    fn a_key_is_live_by_whole_path_segments() {
        assert!(!restart_required("rag_kbs.kb1.top_k"));
        assert!(!restart_required("rag.top_k"));
        for key in ["model", "port", "shard.backend", "ragged", "no_such_key"] {
            assert!(restart_required(key), "{key}");
        }
    }

    /// The flags survive a reload because no flag sets a live key.
    #[test]
    fn no_start_flag_sets_a_live_key() {
        let mut flagged = KwaaiNetConfig::default();
        let base = effective_value(&flagged).unwrap();
        StartOverrides {
            model: Some("org/Flag".into()),
            blocks: Some(3),
            port: Some(1),
            grpc_port: Some(2),
            no_gpu: true,
            public_name: Some("n".into()),
            public_ip: Some("192.0.2.1".into()),
            announce_addr: Some("a".into()),
            identity_key: Some("k".into()),
            no_relay: true,
            shard: true,
            no_contribute: true,
        }
        .apply_to(&mut flagged);
        let set = diff_paths(&base, &effective_value(&flagged).unwrap());
        assert!(set.len() >= 11, "the flags did not apply: {set:?}");
        for key in set {
            assert!(restart_required(&key), "a start flag sets live key {key}");
        }
    }

    #[test]
    fn a_valid_reload_applies_to_new_snapshots_only() {
        let (_dir, path, store) = store_over(&KwaaiNetConfig::default(), StartOverrides::default());
        let in_flight = store.snapshot();
        assert_eq!(store.reload().unwrap(), Change::default());

        let mut edited = KwaaiNetConfig::default();
        edited.shard.max_tokens = Some(7);
        edited.save_to(&path).unwrap();

        let change = store.reload().expect("valid file reloads");
        assert_eq!(change.changed, ["shard.max_tokens"]);
        assert!(change.restart_required.is_empty(), "{change:?}");
        assert!(change.restart_pending.is_empty(), "{change:?}");
        assert_eq!(store.snapshot().shard.max_tokens(), 7);

        // A run that took its snapshot before the reload keeps it.
        assert_eq!(
            in_flight.shard.max_tokens(),
            crate::config::DEFAULT_MAX_TOKENS
        );
    }

    #[test]
    fn restart_required_keys_are_held_and_reported() {
        let (_dir, path, store) = store_over(&KwaaiNetConfig::default(), StartOverrides::default());
        let running = store.snapshot();

        let mut edited = KwaaiNetConfig {
            port: running.port.wrapping_add(1),
            model: "org/Other-Model".to_string(),
            ..Default::default()
        };
        edited.shard.max_tokens = Some(9);
        edited.save_to(&path).unwrap();

        let change = store.reload().unwrap();
        assert_eq!(sorted(change.restart_required), ["model", "port"]);
        let next = store.snapshot();
        assert_eq!(next.port, running.port, "port must wait for a restart");
        assert_eq!(next.model, running.model, "the node still serves this");
        // The live key in the same file still lands.
        assert_eq!(next.shard.max_tokens(), 9);

        // A second reload changes nothing, and still says what is waiting.
        let change = store.reload().unwrap();
        assert!(change.changed.is_empty(), "{change:?}");
        assert_eq!(sorted(change.restart_pending), ["model", "port"]);

        // Putting the file back clears it.
        KwaaiNetConfig::default().save_to(&path).unwrap();
        assert!(store.reload().unwrap().restart_pending.is_empty());
    }

    #[test]
    fn start_flags_survive_a_reload_and_are_never_pending() {
        let overrides = StartOverrides {
            model: Some("org/Flag-Model".to_string()),
            ..Default::default()
        };
        let (_dir, path, store) = store_over(&KwaaiNetConfig::default(), overrides);
        assert!(store.restart_pending().unwrap().is_empty());

        let edited = KwaaiNetConfig {
            model: "org/File-Model".to_string(),
            ..Default::default()
        };
        edited.save_to(&path).unwrap();
        store.reload().unwrap();
        assert_eq!(store.snapshot().model, "org/Flag-Model");
    }

    /// The re-announce path: the node already serves the new range.
    #[test]
    fn a_followed_block_range_is_running_and_not_pending() {
        let (_dir, path, store) = store_over(&KwaaiNetConfig::default(), StartOverrides::default());
        let edited = KwaaiNetConfig {
            start_block: Some(4),
            blocks: 3,
            ..Default::default()
        };
        edited.save_to(&path).unwrap();
        store.follow_block_range(Some(4), 3);
        assert_eq!(store.snapshot().start_block, Some(4));
        assert_eq!(store.snapshot().blocks, 3);
        assert_eq!(store.reload().unwrap(), Change::default());
    }

    #[test]
    fn a_bad_file_is_rejected_and_the_snapshot_stays() {
        let start = KwaaiNetConfig {
            model: "org/Running-Model".to_string(),
            ..Default::default()
        };
        let (_dir, path, store) = store_over(&start, StartOverrides::default());
        let before = store.snapshot();

        let bad = [
            ("unparsable", "model: [half-writ"),
            ("wrong type", "max_connections: lots\n"),
            ("empty model", "model: ''\n"),
            (
                "bad KB name",
                "rag_kbs:\n  '../escape':\n    embed_model: m\n",
            ),
            (
                "bad tenant",
                "rag_kbs:\n  kb:\n    embed_model: m\n    tenant_id: not-a-uuid\n",
            ),
        ];
        for (what, text) in bad {
            std::fs::write(&path, text).unwrap();
            assert!(store.reload().is_err(), "{what} file must be rejected");
            assert!(
                Arc::ptr_eq(&before, &store.snapshot()),
                "{what} file changed the snapshot"
            );
        }

        std::fs::remove_file(&path).unwrap();
        assert!(store.reload().is_err(), "a missing file must be rejected");
        assert!(Arc::ptr_eq(&before, &store.snapshot()));
        assert!(!path.exists(), "reload must not create the file");
        assert_eq!(store.snapshot().model, "org/Running-Model");
    }

    #[cfg(feature = "storage")]
    #[test]
    fn rag_reads_the_snapshot_after_the_file_is_corrupted() {
        let tenant = uuid::Uuid::new_v4();
        let mut start = KwaaiNetConfig::default();
        start.set_rag_kb(
            "kb1",
            crate::config::RagConfig {
                tenant_id: Some(tenant.to_string()),
                storage_url: Some("local".to_string()),
                ..Default::default()
            },
        );
        let (_dir, path, store) = store_over(&start, StartOverrides::default());

        std::fs::write(&path, "rag_kbs: [half-writ").unwrap();
        assert!(store.reload().is_err());

        let (rag, tid) = crate::rag_cmd::rag_config_from(&store.snapshot(), "kb1")
            .expect("the KB is still in the snapshot");
        assert_eq!(tid, tenant);
        assert_eq!(rag.storage_url.as_deref(), Some("local"));
    }

    #[test]
    fn a_persisted_update_never_overwrites_an_unreadable_file() {
        let (_dir, path, store) = store_over(&KwaaiNetConfig::default(), StartOverrides::default());
        let before = store.snapshot();
        std::fs::write(&path, "model: [half-writ").unwrap();

        assert!(store
            .update_persisted(|c| c.announce_online_without_shard = true)
            .is_err());
        assert!(store.ensure_readable().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "model: [half-writ");
        assert!(Arc::ptr_eq(&before, &store.snapshot()));
    }

    #[test]
    fn a_persisted_update_reaches_file_and_snapshot_but_not_the_flags() {
        let overrides = StartOverrides {
            port: Some(4242),
            ..Default::default()
        };
        let (_dir, path, store) = store_over(&KwaaiNetConfig::default(), overrides);

        store
            .update_persisted(|c| c.announce_online_without_shard = true)
            .unwrap();

        let (on_disk, _) = KwaaiNetConfig::read_from(&path).unwrap();
        assert!(on_disk.announce_online_without_shard);
        assert_ne!(
            on_disk.port, 4242,
            "a CLI flag must never reach config.yaml"
        );
        let snap = store.snapshot();
        assert!(snap.announce_online_without_shard);
        assert_eq!(snap.port, 4242);
    }

    /// A broken hand edit a reload refuses must not go live with the next
    /// unrelated change, and neither must a valid one nobody reloaded.
    #[test]
    fn a_change_takes_nothing_else_in_the_file_live() {
        let mut start = KwaaiNetConfig::default();
        let good = uuid::Uuid::new_v4().to_string();
        let kb = |tid: &str| crate::config::RagConfig {
            tenant_id: Some(tid.to_string()),
            ..Default::default()
        };
        start.set_rag_kb("docs", kb(&good));
        let (_dir, path, store) = store_over(&start, StartOverrides::default());

        let mut hand = start.clone();
        hand.set_rag_kb("docs", kb("not-a-uuid"));
        hand.reputation.enabled = !start.reputation.enabled;
        hand.save_to(&path).unwrap();
        assert!(store.reload().is_err());

        store.edit(&Edit::set("shard.max_tokens", "99")).unwrap();
        store
            .update_persisted(|c| c.set_rag_kb("new", kb(&good)))
            .unwrap();

        let snap = store.snapshot();
        assert_eq!(snap.shard.max_tokens(), 99);
        assert!(snap.rag_kbs.contains_key("new"));
        assert_eq!(snap.rag_kbs["docs"].tenant_id.as_deref(), Some(&*good));
        assert_eq!(snap.reputation.enabled, start.reputation.enabled);

        // The file holds both the changes and the hand edits.
        let (disk, _) = KwaaiNetConfig::read_from(&path).unwrap();
        assert_eq!(disk.shard.max_tokens(), 99);
        assert_eq!(
            disk.rag_kbs["docs"].tenant_id.as_deref(),
            Some("not-a-uuid")
        );
        assert_eq!(disk.reputation.enabled, hand.reputation.enabled);

        // Once fixed, a reload takes the rest and says what it changed.
        hand.set_rag_kb("docs", kb(&good));
        hand.shard.max_tokens = Some(99);
        hand.set_rag_kb("new", kb(&good));
        hand.save_to(&path).unwrap();
        assert_eq!(store.reload().unwrap().changed, ["reputation.enabled"]);
        assert_eq!(store.snapshot().reputation.enabled, hand.reputation.enabled);
    }
}
