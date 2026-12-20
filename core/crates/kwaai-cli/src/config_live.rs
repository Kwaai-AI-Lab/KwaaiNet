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
//! validate and keeps the old snapshot.
//!
//! A run takes the snapshot once, at its start, as an `Arc`, so a reload never
//! changes a run already in flight — only the runs that start after it.
//!
//! # What a reload applies
//!
//! Every top-level key is classified, and [`classify_keys!`] below makes that
//! exhaustive at compile time: a new field on
//! [`KwaaiNetConfig`] does not build until it is put in one of the lists.
//!
//! | Key | On reload | Why |
//! |-----|-----------|-----|
//! | `model`, `model_dht_prefix`, `model_repository` | applied | The default model of a new gRPC `ShardRun` / `BlockCoverage` and `Status.model`. What this node *serves and announces* is fixed at start-up: restart for that. |
//! | `shard` (`max_tokens`, `forward_chain.originate`, …) | applied | Read per `ShardRun`. The serving-side keys (`backend`, `forward_chain.serve`, `kv_*`) are read by the `shard serve` child when it starts, so they reach serving on a restart. |
//! | `reputation` | applied | Read per run. |
//! | `rag_kbs`, `rag` | applied | Read per RAG op. `rag_init` also updates them in place (see [`ConfigStore::update_persisted`]). |
//! | `announce_online_without_shard` | applied | Read on every announce. |
//! | `contribute` | applied | `auto_update` is read on every announce tick. `shards` decides which children start, so it takes a restart. |
//! | `port`, `grpc_port`, `public_name`, `public_ip`, `public_port`, `announce_addr`, `identity_key` | restart | Listeners, ports, the announced identity. |
//! | `no_relay`, `force_private`, `native_p2p`, `enable_upnp`, `enable_mdns`, `enable_quic`, `ipv6`, `only_global_ips`, `max_connections`, `identify_min_confirmations`, `identify_timeout_secs` | restart | Swarm transport and behaviour, built once. |
//! | `initial_peers`, `trusted_relays`, `decentralized_dht`, `dht_replication`, `announce_self` | restart | The swarm's bootstraps, relays and DHT mode. Runs and `Status` use the running values so they agree with the swarm. |
//! | `blocks`, `start_block`, `start_block_auto` | restart | The served range. `shard serve` still moves it live through the SIGHUP re-announce, which updates the snapshot too. |
//! | `use_gpu`, `inference_url`, `ollama_manage`, `ollama_port` | restart | Local inference state and the Ollama watcher, built once. |
//! | `vpk_enabled`, `vpk_mode`, `vpk_local_port`, `storage` | restart | Supervised children and the announce record, built once. |
//! | `auto_rebalance`, `rebalance_interval_secs`, `rebalance_min_redundancy` | restart | Read by the `shard serve` child at its start. |
//! | `health_monitoring`, `log_level` | restart | Built once at start-up. |
//!
//! A restart-required key that differs in the file is **not** put into the
//! snapshot: the snapshot keeps the running value, so nothing in the daemon
//! reports a port or a peer list it is not actually using. The reload reports
//! it in [`ReloadReport::pending_restart`] instead.
//!
//! CLI flags (`start`'s [`StartOverrides`]) are re-applied over the file on
//! every reload — they are this run's intent and outrank the file, exactly as
//! at start-up — and are never written into `config.yaml`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use anyhow::{Context, Result};
use tracing::{debug, error, info};

use crate::cli::StartOverrides;
use crate::config::KwaaiNetConfig;

/// What a successful [`ConfigStore::reload`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReloadReport {
    /// Reload-applied keys whose value changed; new runs see them.
    pub applied: Vec<&'static str>,
    /// Restart-required keys whose value in the file differs from the running
    /// one. The snapshot keeps the running value until a restart.
    pub pending_restart: Vec<&'static str>,
}

/// The node's config snapshot and the only way to change it.
pub struct ConfigStore {
    current: RwLock<Arc<KwaaiNetConfig>>,
    /// The flags this run was started with, re-applied on every reload.
    overrides: StartOverrides,
    /// The file a reload reads and a persisted update writes.
    path: PathBuf,
    /// Serialises reloads and persisted updates, so a reload cannot interleave
    /// with a read-modify-write and drop it.
    write: Mutex<()>,
}

impl ConfigStore {
    /// A store over `config.yaml` whose first snapshot is `initial` — the config
    /// start-up already loaded, with `overrides` applied.
    pub fn new(initial: KwaaiNetConfig, overrides: StartOverrides) -> Self {
        Self::with_path(initial, overrides, crate::config::config_file())
    }

    /// [`new`](Self::new) over an explicit file.
    pub fn with_path(initial: KwaaiNetConfig, overrides: StartOverrides, path: PathBuf) -> Self {
        Self {
            current: RwLock::new(Arc::new(initial)),
            overrides,
            path,
            write: Mutex::new(()),
        }
    }

    /// The current snapshot. Take it once per run or op and use that `Arc`
    /// throughout, so a reload part-way through cannot mix two configs.
    pub fn snapshot(&self) -> Arc<KwaaiNetConfig> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Re-read the file, validate it, and make it the snapshot for new runs.
    ///
    /// A file that is missing, unreadable, unparsable or invalid is an error
    /// and the snapshot is left exactly as it was. Restart-required keys keep
    /// their running values; see the module docs.
    ///
    /// Internal for now: the RPC that triggers it is separate work.
    #[allow(dead_code)]
    pub fn reload(&self) -> Result<ReloadReport> {
        let _write = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut next, _migrated) = KwaaiNetConfig::read_from(&self.path)?;
        self.overrides.apply_to(&mut next);
        validate(&next).with_context(|| format!("{} is not valid", self.path.display()))?;

        let running = self.snapshot();
        let pending_restart = pin_restart_required(&mut next, &running);
        let applied = changed_reload_applied(&next, &running);

        self.store(next);
        info!(
            applied = ?applied,
            pending_restart = ?pending_restart,
            "config reloaded from {}",
            self.path.display()
        );
        Ok(ReloadReport {
            applied,
            pending_restart,
        })
    }

    /// Change config the daemon itself owns — `rag_init` registering a KB —
    /// on disk and in the snapshot alike.
    ///
    /// `edit` is applied to a fresh read of the file, which is then written
    /// back, so edits other writers made since start-up survive; and to the
    /// current snapshot, which is all the running node sees of it. Nothing
    /// else in the file reaches the snapshot: that still waits for a reload.
    ///
    /// A file that exists but cannot be read or parsed is an error, and
    /// neither copy changes. Writing over it would destroy whatever the
    /// operator was in the middle of; the change can be retried once the file
    /// is fixed.
    pub fn update_persisted(&self, edit: impl Fn(&mut KwaaiNetConfig)) -> Result<()> {
        let _write = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        let mut on_disk = if self.path.exists() {
            KwaaiNetConfig::read_from(&self.path)
                .with_context(|| {
                    format!(
                        "{} could not be read, so the change was not saved; fix the file and retry",
                        self.path.display()
                    )
                })?
                .0
        } else {
            KwaaiNetConfig::default()
        };
        edit(&mut on_disk);
        on_disk.save_to(&self.path)?;

        let mut next = (*self.snapshot()).clone();
        edit(&mut next);
        self.store(next);
        Ok(())
    }

    /// Change the snapshot only, for a value the node already took from
    /// somewhere authoritative — the SIGHUP re-announce's block range.
    pub fn patch_in_memory(&self, edit: impl FnOnce(&mut KwaaiNetConfig)) {
        let _write = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = (*self.snapshot()).clone();
        edit(&mut next);
        self.store(next);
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

    fn store(&self, next: KwaaiNetConfig) {
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(next);
    }
}

/// A store over `config.yaml` with no CLI flags — for a server spawned
/// without `run-node`, as tests do.
impl From<KwaaiNetConfig> for ConfigStore {
    fn from(initial: KwaaiNetConfig) -> Self {
        Self::new(initial, StartOverrides::default())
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
    /// The CLI: read the file now, write it straight back.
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

    /// Apply `edit` and persist it.
    pub fn update(&self, edit: impl Fn(&mut KwaaiNetConfig)) -> Result<()> {
        match self {
            ConfigSource::Disk => {
                let mut cfg = KwaaiNetConfig::load_or_create()?;
                edit(&mut cfg);
                cfg.save()
            }
            ConfigSource::Live(store) => store.update_persisted(edit),
        }
    }
}

/// What a reload refuses beyond a parse failure: values start-up would accept
/// but that would break the ops that read them.
fn validate(cfg: &KwaaiNetConfig) -> Result<()> {
    anyhow::ensure!(!cfg.model.trim().is_empty(), "model is empty");
    for name in cfg.rag_kbs.keys() {
        crate::config::validate_kb_name(name).with_context(|| format!("rag_kbs.{name}"))?;
    }
    #[cfg(feature = "storage")]
    let kbs = cfg
        .rag_kbs
        .iter()
        .map(|(n, k)| (n.as_str(), k))
        .chain(cfg.rag.as_ref().map(|k| ("rag", k)));
    #[cfg(feature = "storage")]
    for (name, kb) in kbs {
        if let Some(tid) = kb.tenant_id.as_deref() {
            tid.parse::<uuid::Uuid>()
                .with_context(|| format!("KB '{name}': tenant_id {tid:?} is not a UUID"))?;
        }
    }
    Ok(())
}

/// Whether two values of a key differ, compared through their serialised form
/// (not every config type implements `PartialEq`).
fn differs<T: serde::Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_value(a).ok() != serde_json::to_value(b).ok()
}

/// Classify every top-level key of [`KwaaiNetConfig`] as restart-required or
/// reload-applied, and generate the code that acts on it. The destructuring in
/// `_every_key_is_classified` has no `..`, so a field missing from both lists
/// is a compile error, not a key that silently reloads.
macro_rules! classify_keys {
    (restart: [$($r:ident),* $(,)?], reload: [$($a:ident),* $(,)?] $(,)?) => {
        /// Keys a reload leaves at their running value.
        #[allow(dead_code)]
        pub const RESTART_REQUIRED: &[&str] = &[$(stringify!($r)),*];
        /// Keys a reload applies to new runs.
        #[allow(dead_code)]
        pub const RELOAD_APPLIED: &[&str] = &[$(stringify!($a)),*];

        #[allow(dead_code)]
        fn _every_key_is_classified(cfg: KwaaiNetConfig) {
            let KwaaiNetConfig { $($r: _,)* $($a: _,)* } = cfg;
        }

        /// Put the running value of every restart-required key back into
        /// `next`, returning the keys that had differed.
        fn pin_restart_required(
            next: &mut KwaaiNetConfig,
            running: &KwaaiNetConfig,
        ) -> Vec<&'static str> {
            let mut held = Vec::new();
            $(
                if differs(&next.$r, &running.$r) {
                    held.push(stringify!($r));
                    next.$r = running.$r.clone();
                }
            )*
            held
        }

        /// Reload-applied keys whose value changes from `running` to `next`.
        fn changed_reload_applied(
            next: &KwaaiNetConfig,
            running: &KwaaiNetConfig,
        ) -> Vec<&'static str> {
            let mut changed = Vec::new();
            $(
                if differs(&next.$a, &running.$a) {
                    changed.push(stringify!($a));
                }
            )*
            changed
        }
    };
}

classify_keys! {
    restart: [
        // Listeners, ports and identity.
        port, grpc_port, public_name, public_ip, public_port, announce_addr, identity_key,
        // Swarm transport and behaviour.
        no_relay, force_private, native_p2p, enable_upnp, enable_mdns, enable_quic, ipv6,
        only_global_ips, max_connections, identify_min_confirmations, identify_timeout_secs,
        // The swarm's peers and DHT mode.
        initial_peers, trusted_relays, decentralized_dht, dht_replication, announce_self,
        // The served range (moved live only by the SIGHUP re-announce).
        blocks, start_block, start_block_auto,
        // Local inference and Ollama supervision.
        use_gpu, inference_url, ollama_manage, ollama_port,
        // Supervised children and the announce record.
        vpk_enabled, vpk_mode, vpk_local_port, storage,
        auto_rebalance, rebalance_interval_secs, rebalance_min_redundancy,
        // Process set-up.
        health_monitoring, log_level,
    ],
    reload: [
        model, model_dht_prefix, model_repository,
        shard, reputation, rag_kbs, rag,
        announce_online_without_shard, contribute,
    ],
}
