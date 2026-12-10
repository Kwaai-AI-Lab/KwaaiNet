//! The running node's config: one snapshot of config.yaml, replaced only by
//! an explicit, validated reload.
//!
//! `run-node` loads config.yaml once at start-up (applying its ephemeral CLI
//! flags in memory) and wraps the result in a [`ConfigHandle`]. Everything
//! the daemon runs — the gRPC service and its whole call graph, the announce
//! loop — takes config from [`ConfigHandle::current`]. Nothing inside the
//! daemon reads config.yaml itself; `tests/daemon_config_reads.rs` enforces
//! that from the source.
//!
//! Each operation takes one `Arc` at its start and keeps it, so a reload
//! never changes a run in flight; only operations started afterwards see the
//! new snapshot. A file that fails to read, parse or validate is rejected and
//! the old snapshot stays in place.
//!
//! Which keys a reload applies, and which only take effect on restart
//! (listeners, ports, identity, anything bound at start-up), is tabulated in
//! `docs/CONFIG_RELOAD.md` and mirrored by [`key_apply`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use tracing::info;

use crate::cli::StartOverrides;
use crate::config::KwaaiNetConfig;

/// When a changed config key takes effect on a running node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyApply {
    /// Applied by [`ConfigHandle::reload`] to operations started afterwards.
    Reload,
    /// Bound at start-up; a reload records it but the node keeps the old
    /// value until it is restarted.
    Restart,
    /// Re-read from config.yaml by the announce loop on SIGHUP and on each
    /// re-announce tick, as before the snapshot existed — see
    /// [`ConfigHandle::refresh_announce_keys`]. Also applied by a reload.
    ReAnnounce,
}

/// Per-key reload behaviour, by dotted key prefix; the longest matching
/// prefix wins. Kept in step with `docs/CONFIG_RELOAD.md`, and every key the
/// config serialises must match an entry (see the tests below).
pub const KEY_APPLY: &[(&str, KeyApply)] = &[
    // Read per gRPC operation from the snapshot.
    ("model", KeyApply::Reload),
    ("model_dht_prefix", KeyApply::Reload),
    ("model_repository", KeyApply::Reload),
    ("shard.max_tokens", KeyApply::Reload),
    ("shard.forward_chain.originate", KeyApply::Reload),
    ("reputation", KeyApply::Reload),
    ("rag_kbs", KeyApply::Reload),
    ("rag", KeyApply::Reload),
    // The announce loop's own keys: the existing SIGHUP / re-announce path.
    ("start_block", KeyApply::ReAnnounce),
    ("blocks", KeyApply::ReAnnounce),
    ("contribute.auto_update", KeyApply::ReAnnounce),
    ("announce_online_without_shard", KeyApply::ReAnnounce),
    // Bound at start-up.
    ("start_block_auto", KeyApply::Restart),
    ("port", KeyApply::Restart),
    ("grpc_port", KeyApply::Restart),
    ("use_gpu", KeyApply::Restart),
    ("log_level", KeyApply::Restart),
    ("public_name", KeyApply::Restart),
    ("public_ip", KeyApply::Restart),
    ("public_port", KeyApply::Restart),
    ("announce_addr", KeyApply::Restart),
    ("identity_key", KeyApply::Restart),
    ("no_relay", KeyApply::Restart),
    // The swarm's bootstraps are bound at start-up; ShardRun / BlockCoverage
    // discovery and the Status / Network labels follow the snapshot.
    ("initial_peers", KeyApply::Restart),
    ("trusted_relays", KeyApply::Restart),
    ("force_private", KeyApply::Restart),
    ("enable_upnp", KeyApply::Restart),
    ("enable_quic", KeyApply::Restart),
    ("ipv6", KeyApply::Restart),
    ("only_global_ips", KeyApply::Restart),
    ("max_connections", KeyApply::Restart),
    ("announce_self", KeyApply::Restart),
    ("dht_replication", KeyApply::Restart),
    // Swarm mode and the peer-cache writer are bound at start-up; only
    // ShardRun / BlockCoverage discovery follow the snapshot.
    ("decentralized_dht", KeyApply::Restart),
    ("health_monitoring", KeyApply::Restart),
    ("vpk_enabled", KeyApply::Restart),
    ("vpk_mode", KeyApply::Restart),
    ("vpk_local_port", KeyApply::Restart),
    ("ollama_manage", KeyApply::Restart),
    ("ollama_port", KeyApply::Restart),
    ("storage", KeyApply::Restart),
    ("identify_min_confirmations", KeyApply::Restart),
    ("identify_timeout_secs", KeyApply::Restart),
    ("auto_rebalance", KeyApply::Restart),
    ("rebalance_interval_secs", KeyApply::Restart),
    ("rebalance_min_redundancy", KeyApply::Restart),
    ("contribute", KeyApply::Restart),
    ("shard", KeyApply::Restart),
    ("native_p2p", KeyApply::Restart),
    // Not read by the running node at all; CLI commands read it per run.
    ("inference_url", KeyApply::Restart),
];

/// How a change to the dotted `key` takes effect, or `None` if it is not
/// classified.
pub fn key_apply(key: &str) -> Option<KeyApply> {
    KEY_APPLY
        .iter()
        .filter(|(prefix, _)| {
            key == *prefix
                || key
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, a)| *a)
}

/// What a successful [`ConfigHandle::reload`] changed, as dotted keys.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReloadReport {
    /// Changed keys the new snapshot applies to operations started from now.
    pub applied: Vec<String>,
    /// Changed keys bound at start-up: in the snapshot, but the node keeps
    /// running with the old value until it is restarted.
    pub restart_required: Vec<String>,
}

/// The running node's shared config snapshot. Cheap to clone; every clone
/// sees the same snapshot.
#[derive(Clone)]
pub struct ConfigHandle {
    inner: Arc<Inner>,
}

struct Inner {
    /// The config.yaml a reload reads.
    path: PathBuf,
    /// `run-node`'s CLI flags, re-applied on every reload so a reload never
    /// drops them. They are never written to the file.
    overrides: StartOverrides,
    current: RwLock<Arc<KwaaiNetConfig>>,
    /// Serialises reload, write-through and the announce-key refresh so none
    /// of them loses another's update.
    writer: Mutex<()>,
}

impl std::fmt::Debug for ConfigHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigHandle")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl ConfigHandle {
    /// Wrap `run-node`'s start-up config. `initial` already has `overrides`
    /// applied; reloads read `crate::config::config_file()`.
    pub fn new(initial: KwaaiNetConfig, overrides: StartOverrides) -> Self {
        Self::with_path(initial, overrides, crate::config::config_file())
    }

    /// As [`new`](Self::new), reloading from `path`.
    pub fn with_path(initial: KwaaiNetConfig, overrides: StartOverrides, path: PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                path,
                overrides,
                current: RwLock::new(Arc::new(initial)),
                writer: Mutex::new(()),
            }),
        }
    }

    /// The current snapshot. Take it once at the start of an operation and
    /// keep it for the operation's lifetime.
    pub fn current(&self) -> Arc<KwaaiNetConfig> {
        self.inner
            .current
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The config.yaml this handle reloads from. Test-only: code in the
    /// daemon has no business with the file itself.
    #[cfg(test)]
    pub fn path(&self) -> &std::path::Path {
        &self.inner.path
    }

    fn swap(&self, next: Arc<KwaaiNetConfig>) {
        *self
            .inner
            .current
            .write()
            .unwrap_or_else(|p| p.into_inner()) = next;
    }

    fn lock_writer(&self) -> std::sync::MutexGuard<'_, ()> {
        self.inner.writer.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Read config.yaml, parse and validate it — nothing else. Does not
    /// create the file: a node that is running already has one, and a
    /// missing file mid-run is far more likely a writer's rename than intent.
    fn read_validated(&self) -> Result<KwaaiNetConfig> {
        let path = &self.inner.path;
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        if text.trim().is_empty() {
            anyhow::bail!(
                "{} is empty (a write in progress?) — keeping the current config",
                path.display()
            );
        }
        let (cfg, _migrated) = KwaaiNetConfig::from_yaml_text(&text)
            .with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()
            .with_context(|| format!("validating {}", path.display()))?;
        Ok(cfg)
    }

    /// Re-read config.yaml and, if it reads, parses and validates, make it
    /// the snapshot (with `run-node`'s flags re-applied). On any error the
    /// current snapshot is left exactly as it was.
    ///
    /// Operations already running keep the snapshot they started with. The
    /// returned report lists what changed, split by whether the change takes
    /// effect now or needs a restart.
    #[allow(dead_code)] // the reload RPC is T4; tests drive it today
    pub(crate) fn reload(&self) -> Result<ReloadReport> {
        let _w = self.lock_writer();
        let mut next = self.read_validated()?;
        let file_blocks = next.blocks;
        self.inner.overrides.apply_to(&mut next);
        // The block range follows the file once the node re-reads it, even
        // over `--blocks`, as `refresh_announce_keys` has always had it; a
        // reload must not flip the range that the next tick flips back.
        next.blocks = file_blocks;
        let report = diff(&self.current(), &next);
        self.swap(Arc::new(next));
        info!(
            applied = ?report.applied,
            restart_required = ?report.restart_required,
            "config reloaded"
        );
        Ok(report)
    }

    /// Write-through for the daemon's own config writers (RAG KB creation):
    /// read config.yaml, apply `edit`, save it, and apply the same `edit` to
    /// the snapshot.
    ///
    /// The file side is read-modify-write so edits made on disk since the
    /// last reload (`shard serve`'s block range, a hand or GUI edit) are
    /// kept, not overwritten. The snapshot side only gains `edit` — other
    /// pending file edits still wait for a reload. If the file cannot be read
    /// or validated, or `edit` fails, nothing is written and the snapshot is
    /// unchanged. An `edit` that leaves the file as it was does not rewrite
    /// it, so a pure check (an `edit` that only returns `Err` or `Ok`) costs
    /// no write.
    pub(crate) fn persist_with<F>(&self, edit: F) -> Result<Arc<KwaaiNetConfig>>
    where
        F: Fn(&mut KwaaiNetConfig) -> Result<()>,
    {
        let _w = self.lock_writer();
        let mut on_disk = self.read_validated()?;
        let before = serde_yaml::to_string(&on_disk).context("serializing config")?;
        edit(&mut on_disk)?;
        if serde_yaml::to_string(&on_disk).context("serializing config")? != before {
            on_disk.save_to(&self.inner.path)?;
        }
        let mut next = (*self.current()).clone();
        edit(&mut next)?;
        let next = Arc::new(next);
        self.swap(next.clone());
        Ok(next)
    }

    /// The announce loop's pre-existing contract, kept as it was before the
    /// snapshot: on SIGHUP and on each re-announce tick it picks up, from
    /// config.yaml, exactly the keys it always re-read there —
    /// `start_block` / `blocks` (written by `shard serve`, which then sends
    /// SIGHUP), `contribute.auto_update` and `announce_online_without_shard`.
    /// Nothing else is taken from the file. A file that does not read, parse
    /// and validate changes nothing.
    ///
    /// Returns the new snapshot when any of those keys changed.
    pub(crate) fn refresh_announce_keys(&self) -> Option<Arc<KwaaiNetConfig>> {
        let _w = self.lock_writer();
        let fresh = self.read_validated().ok()?;
        let cur = self.current();
        let same = fresh.start_block == cur.start_block
            && fresh.blocks == cur.blocks
            && fresh.contribute.auto_update == cur.contribute.auto_update
            && fresh.announce_online_without_shard == cur.announce_online_without_shard;
        if same {
            return None;
        }
        if fresh.start_block != cur.start_block || fresh.blocks != cur.blocks {
            info!(
                "Block range updated: [{}–{}) → [{}–{})",
                cur.start_block(),
                cur.effective_end_block(),
                fresh.start_block(),
                fresh.start_block() + fresh.blocks,
            );
        }
        let mut next = (*cur).clone();
        next.start_block = fresh.start_block;
        // The file wins here even over a `--blocks` flag, exactly as the
        // SIGHUP path always behaved; `shard serve` owns the range it wrote.
        next.blocks = fresh.blocks;
        next.contribute.auto_update = fresh.contribute.auto_update;
        next.announce_online_without_shard = fresh.announce_online_without_shard;
        let next = Arc::new(next);
        self.swap(next.clone());
        Some(next)
    }
}

/// The dotted keys whose values differ between `old` and `new`.
fn diff(old: &KwaaiNetConfig, new: &KwaaiNetConfig) -> ReloadReport {
    let mut a = BTreeLeaves::default();
    let mut b = BTreeLeaves::default();
    flatten("", &serde_yaml::to_value(old).unwrap_or_default(), &mut a);
    flatten("", &serde_yaml::to_value(new).unwrap_or_default(), &mut b);
    // A key one side does not serialise holds its default there; see
    // `default_leaves`.
    let defaults = default_leaves();
    let value = |side: &BTreeLeaves, k: &String| side.get(k).or(defaults.get(k)).cloned();
    let mut report = ReloadReport::default();
    let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for k in keys {
        if value(&a, k) == value(&b, k) {
            continue;
        }
        match key_apply(k) {
            Some(KeyApply::Reload) | Some(KeyApply::ReAnnounce) => report.applied.push(k.clone()),
            // Unclassified keys are reported as needing a restart: the safe
            // claim when nothing is known to re-read them.
            Some(KeyApply::Restart) | None => report.restart_required.push(k.clone()),
        }
    }
    report
}

type BTreeLeaves = std::collections::BTreeMap<String, serde_yaml::Value>;

/// Leaf values of the sections `KwaaiNetConfig` skips serialising while they
/// equal their default (`skip_serializing_if = "..._is_default"`). Without
/// them, changing one key of such a section makes its untouched siblings
/// appear out of nowhere on one side of the diff, and read as changed.
fn default_leaves() -> BTreeLeaves {
    use crate::config::{ContributeConfig, ForwardChainConfig, ReputationConfig, ShardConfig};
    let mut out = BTreeLeaves::default();
    let sections: [(&str, serde_yaml::Value); 4] = [
        ("reputation", to_value(&ReputationConfig::default())),
        ("contribute", to_value(&ContributeConfig::default())),
        ("shard", to_value(&ShardConfig::default())),
        (
            "shard.forward_chain",
            to_value(&ForwardChainConfig::default()),
        ),
    ];
    for (prefix, v) in sections {
        flatten(prefix, &v, &mut out);
    }
    out
}

fn to_value<T: serde::Serialize>(v: &T) -> serde_yaml::Value {
    serde_yaml::to_value(v).unwrap_or_default()
}

/// Flatten a YAML value to dotted leaf keys. Maps under `rag_kbs` and other
/// keyed collections flatten too; a key's classification is by prefix.
fn flatten(prefix: &str, v: &serde_yaml::Value, out: &mut BTreeLeaves) {
    match v {
        serde_yaml::Value::Mapping(m) if !m.is_empty() => {
            for (k, v) in m {
                let k = match k {
                    serde_yaml::Value::String(s) => s.clone(),
                    other => serde_yaml::to_string(other)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                };
                let key = if prefix.is_empty() {
                    k
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(&key, v, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).expect("write config");
    }

    fn handle_in(dir: &tempfile::TempDir) -> ConfigHandle {
        let path = dir.path().join("config.yaml");
        let cfg = KwaaiNetConfig {
            model: "old/model".into(),
            ..Default::default()
        };
        cfg.save_to(&path).expect("seed config");
        ConfigHandle::with_path(cfg, StartOverrides::default(), path)
    }

    #[test]
    fn a_valid_reload_applies_for_new_readers_but_not_held_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle_in(&dir);
        let before = h.current();
        assert_eq!(before.model, "old/model");

        let mut edited = (*before).clone();
        edited.model = "new/model".into();
        edited.shard.max_tokens = Some(42);
        edited.shard.forward_chain.originate = !before.shard.forward_chain.originate;
        edited.port = before.port.wrapping_add(1);
        edited.save_to(h.path()).unwrap();

        let report = h.reload().expect("valid file reloads");
        let now = h.current();
        assert_eq!(now.model, "new/model");
        assert_eq!(now.shard.max_tokens, Some(42));
        assert_eq!(
            now.shard.forward_chain.originate,
            edited.shard.forward_chain.originate
        );
        // The in-flight run's Arc is untouched.
        assert_eq!(before.model, "old/model");
        assert_eq!(before.shard.max_tokens, None);

        for k in ["model", "shard.max_tokens", "shard.forward_chain.originate"] {
            assert!(report.applied.iter().any(|a| a == k), "{k}: {report:?}");
        }
        assert_eq!(report.restart_required, vec!["port".to_string()]);
    }

    #[test]
    fn an_invalid_reload_is_rejected_and_the_snapshot_stays() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle_in(&dir);
        let good = h.current();
        let full = std::fs::read_to_string(h.path()).unwrap();
        let cases: Vec<(&str, String)> = vec![
            ("garbage", "model: [unterminated\n  :: {{{".into()),
            ("empty (truncated to nothing)", String::new()),
            (
                "truncated mid-file",
                full[..full.len() / 2].to_string() + "  shard: {max_tok",
            ),
            ("wrong type", "model: old/model\nport: not-a-port\n".into()),
            (
                "fails validation",
                "model: old/model\nshard:\n  max_tokens: 0\n".into(),
            ),
            ("empty model", "model: \"\"\n".into()),
        ];
        for (what, text) in cases {
            write(h.path(), &text);
            assert!(h.reload().is_err(), "{what}: reload must fail");
            assert!(
                Arc::ptr_eq(&good, &h.current()),
                "{what}: snapshot must be unchanged"
            );
        }
        std::fs::remove_file(h.path()).unwrap();
        assert!(h.reload().is_err(), "missing file must fail");
        assert!(Arc::ptr_eq(&good, &h.current()));
    }

    #[test]
    fn reload_keeps_the_run_node_flags_and_never_writes_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        KwaaiNetConfig::default().save_to(&path).unwrap();
        let overrides = StartOverrides {
            model: Some("flag/model".into()),
            port: Some(4242),
            blocks: Some(3),
            ..Default::default()
        };
        let mut initial = KwaaiNetConfig::default();
        overrides.apply_to(&mut initial);
        let h = ConfigHandle::with_path(initial, overrides, path.clone());
        let report = h.reload().unwrap();
        assert_eq!(h.current().model, "flag/model");
        assert_eq!(h.current().port, 4242);
        // The range follows the file on reload, as on SIGHUP.
        assert_eq!(h.current().blocks, KwaaiNetConfig::default().blocks);
        assert_eq!(report.applied, vec!["blocks".to_string()]);
        assert!(report.restart_required.is_empty(), "{report:?}");
        assert!(
            h.refresh_announce_keys().is_none(),
            "no flip back on the tick"
        );

        // The one path that writes the file must not carry the flags into it.
        h.persist_with(|c| {
            c.public_name = Some("daemon-wrote-this".into());
            Ok(())
        })
        .unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("daemon-wrote-this"), "the write happened");
        assert!(
            !on_disk.contains("flag/model") && !on_disk.contains("4242"),
            "a flag reached config.yaml:\n{on_disk}"
        );
        assert_eq!(h.current().model, "flag/model", "snapshot keeps the flag");
    }

    #[test]
    fn a_check_only_edit_does_not_rewrite_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle_in(&dir);
        // Hand-written text a rewrite would normalise away.
        let text = "# operator comment\nmodel: old/model\n";
        write(h.path(), text);
        h.persist_with(|_| Ok(())).unwrap();
        assert_eq!(std::fs::read_to_string(h.path()).unwrap(), text);
        assert!(h.persist_with(|_| anyhow::bail!("refused")).is_err());
        assert_eq!(std::fs::read_to_string(h.path()).unwrap(), text);
    }

    #[test]
    fn persist_with_writes_through_without_clobbering_disk_edits() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle_in(&dir);
        // Another writer changed the file; the node has not reloaded.
        let mut disk = (*h.current()).clone();
        disk.shard.max_tokens = Some(7);
        disk.save_to(h.path()).unwrap();

        h.persist_with(|c| {
            c.public_name = Some("written-by-daemon".into());
            Ok(())
        })
        .unwrap();
        let (on_disk, _) =
            KwaaiNetConfig::from_yaml_text(&std::fs::read_to_string(h.path()).unwrap()).unwrap();
        assert_eq!(on_disk.shard.max_tokens, Some(7), "disk edit kept");
        assert_eq!(on_disk.public_name.as_deref(), Some("written-by-daemon"));
        let snap = h.current();
        assert_eq!(snap.public_name.as_deref(), Some("written-by-daemon"));
        assert_eq!(snap.shard.max_tokens, None, "pending edit waits for reload");

        // A corrupt file blocks the write and leaves both sides alone.
        write(h.path(), "{{{ not yaml");
        assert!(h.persist_with(|_| Ok(())).is_err());
        assert_eq!(std::fs::read_to_string(h.path()).unwrap(), "{{{ not yaml");
        assert!(Arc::ptr_eq(&snap, &h.current()));
    }

    #[test]
    fn the_announce_refresh_takes_only_its_own_keys() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle_in(&dir);
        let cur = h.current();
        let mut disk = (*cur).clone();
        disk.start_block = Some(8);
        disk.blocks = 4;
        disk.contribute.auto_update = !cur.contribute.auto_update;
        disk.announce_online_without_shard = !cur.announce_online_without_shard;
        disk.model = "someone/else".into();
        disk.shard.max_tokens = Some(9);
        disk.save_to(h.path()).unwrap();
        let next = h.refresh_announce_keys().expect("keys changed");
        assert_eq!((next.start_block, next.blocks), (Some(8), 4));
        assert_eq!(next.contribute.auto_update, disk.contribute.auto_update);
        assert_eq!(
            next.announce_online_without_shard,
            disk.announce_online_without_shard
        );
        assert_eq!(next.model, "old/model", "only the announce keys are taken");
        assert_eq!(next.shard.max_tokens, None);
        assert!(h.refresh_announce_keys().is_none(), "unchanged → None");
        write(h.path(), "garbage: [");
        assert!(h.refresh_announce_keys().is_none());
        assert_eq!(h.current().start_block, Some(8));
    }

    #[test]
    fn every_config_key_is_classified() {
        // Populate the Option and map fields so their nested keys serialise.
        let mut cfg = KwaaiNetConfig {
            rag: Some(Default::default()),
            ..Default::default()
        };
        cfg.rag_kbs.insert("kb".into(), Default::default());
        let mut leaves = BTreeLeaves::default();
        flatten("", &serde_yaml::to_value(&cfg).unwrap(), &mut leaves);
        assert!(
            leaves.len() > 40,
            "flatten found only {} keys",
            leaves.len()
        );
        let missing: Vec<&String> = leaves.keys().filter(|k| key_apply(k).is_none()).collect();
        assert!(missing.is_empty(), "unclassified config keys: {missing:?}");

        // Fields skipped when unset never serialise above, so also take the
        // field names straight from the struct definition.
        let src = include_str!("config.rs");
        let start = src
            .find("pub struct KwaaiNetConfig {")
            .expect("KwaaiNetConfig definition");
        let body = &src[start..start + src[start..].find("\n}").expect("struct end")];
        let fields: Vec<&str> = body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("pub ")?.split_once(':'))
            .map(|(name, _)| name.trim())
            .collect();
        assert!(fields.len() > 40, "found only {} fields", fields.len());
        let missing: Vec<&&str> = fields.iter().filter(|f| key_apply(f).is_none()).collect();
        assert!(
            missing.is_empty(),
            "unclassified config fields: {missing:?}"
        );
    }

    #[test]
    fn the_doc_table_matches_the_code() {
        let doc = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../docs/CONFIG_RELOAD.md"),
        )
        .expect("docs/CONFIG_RELOAD.md");
        let mut rows = 0;
        for (key, apply) in KEY_APPLY {
            let want = match apply {
                KeyApply::Reload => "reload",
                KeyApply::Restart => "restart",
                KeyApply::ReAnnounce => "re-announce",
            };
            let row = doc
                .lines()
                .find(|l| l.starts_with(&format!("| `{key}` |")))
                .unwrap_or_else(|| panic!("docs/CONFIG_RELOAD.md has no row for `{key}`"));
            let cell = row.split('|').nth(2).unwrap_or("").trim().to_lowercase();
            assert!(
                cell.starts_with(&format!("**{want}**")),
                "`{key}` is {want} in code but the doc says: {row}"
            );
            rows += 1;
        }
        assert_eq!(rows, KEY_APPLY.len());
    }

    #[test]
    fn save_replaces_the_file_atomically_and_keeps_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-config.yaml");
        let link = dir.path().join("config.yaml");
        KwaaiNetConfig::default().save_to(&real).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(not(unix))]
        std::fs::copy(&real, &link).unwrap();

        let cfg = KwaaiNetConfig {
            model: "atomic/model".into(),
            ..Default::default()
        };
        cfg.save_to(&link).unwrap();
        let (back, _) =
            KwaaiNetConfig::from_yaml_text(&std::fs::read_to_string(&link).unwrap()).unwrap();
        assert_eq!(back.model, "atomic/model");
        #[cfg(unix)]
        {
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the symlink was replaced by a file"
            );
            assert!(std::fs::read_to_string(&real)
                .unwrap()
                .contains("atomic/model"));
        }
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }

    #[test]
    fn longest_prefix_wins() {
        assert_eq!(key_apply("shard.max_tokens"), Some(KeyApply::Reload));
        assert_eq!(key_apply("shard.backend"), Some(KeyApply::Restart));
        assert_eq!(key_apply("rag_kbs.foo.top_k"), Some(KeyApply::Reload));
        assert_eq!(key_apply("ragged"), None);
        assert_eq!(
            key_apply("contribute.auto_update"),
            Some(KeyApply::ReAnnounce)
        );
        assert_eq!(key_apply("contribute.storage"), Some(KeyApply::Restart));
    }
}
