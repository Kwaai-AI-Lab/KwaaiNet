//! The running node's config: one checked copy, replaced only by a checked
//! reload.
//!
//! `run-node` reads `config.yaml` once, at start-up, applies its flags, and
//! [`install`]s the result. From then on everything in the node that asks
//! for config — [`KwaaiNetConfig::load`], [`KwaaiNetConfig::load_or_create`],
//! [`snapshot`](ConfigStore::snapshot) — gets this copy, never the file.
//!
//! Why: the file is the operator's, and it changes under a live node — a
//! `config set`, a hand edit, a half-finished write. Read per request, a
//! broken file would fail requests on a live node and keys would change with
//! nobody asking. Now a file change reaches the node only on
//! [`reload`](ConfigStore::reload) (SIGHUP, or the `Daemon` service's
//! `ReloadConfig` that `config set` sends), which checks the new file first and keeps the old copy, logging why, if
//! the file does not parse or does not pass [`validate`](crate::ops::validate).
//!
//! A reload takes only the [live keys](crate::keys::LIVE_KEYS) into the copy.
//! A restart-required key keeps its running value, so nothing in the node
//! reports a port or a model it is not using; [`Change`] says which keys wait
//! for a restart. The start-up flags stay applied across a reload and never
//! reach `config.yaml`: most touch only restart-required keys, and the
//! [overlay](ConfigStore::with_overlay) puts back the ones that touch a live
//! key (`--no-contribute`, `--shard`).
//!
//! Until R13 and R18 the node still writes two things to the file itself —
//! the block range and the knowledge base list. Those go through
//! [`KwaaiNetConfig::save`], which writes only what the caller changed
//! relative to this copy and then [`absorb`](ConfigStore::absorb)s it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use serde_yaml::Value;
use tracing::{info, warn};

use crate::edit::{self, Op};
use crate::keys::{diff_paths, effective_value, merge_live, restart_required};
use crate::ops::{self, KeyError};
use crate::KwaaiNetConfig;

/// What a reload changed. Keys are dotted leaf paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Change {
    /// Keys whose value in the file differs from what the node last read.
    pub changed: Vec<String>,
    /// The part of `changed` the node only picks up on a restart.
    pub restart_required: Vec<String>,
    /// Every key now waiting for a restart, from this reload or an earlier one.
    pub restart_pending: Vec<String>,
}

/// Why a reload kept the old copy.
#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    #[error("{path} could not be read: {message}")]
    Unreadable { path: PathBuf, message: String },
    #[error("{path} is not valid:\n{}", ops::describe(.problems))]
    Invalid {
        path: PathBuf,
        problems: Vec<KeyError>,
    },
}

/// Applied to the copy after every change: the start flags, for this run.
type Overlay = Box<dyn Fn(&mut KwaaiNetConfig) + Send + Sync>;

/// The node's config copy and the only way to change it.
pub struct ConfigStore {
    path: PathBuf,
    state: RwLock<State>,
    overlay: Option<Overlay>,
}

struct State {
    /// What the node runs with: the file at start-up, the start flags, and
    /// the live keys of every reload since.
    running: Arc<KwaaiNetConfig>,
    /// The file as the node started with it (no flags).
    started: KwaaiNetConfig,
    /// The file as last read or written by this node.
    file: KwaaiNetConfig,
}

impl ConfigStore {
    /// A store whose copy is `running` — the config start-up loaded, with
    /// its flags applied. `file` is what the file held (defaults when there
    /// was none), to compare later reloads with.
    pub fn new(running: KwaaiNetConfig, file: KwaaiNetConfig, path: PathBuf) -> Self {
        Self {
            path,
            state: RwLock::new(State {
                running: Arc::new(running),
                started: file.clone(),
                file,
            }),
            overlay: None,
        }
    }

    /// Apply `overlay` to the copy after every reload and absorbed write, so
    /// what it sets outlasts a change to the file. Start-up passes this run's
    /// flags: `--no-contribute` must keep the workers off however often
    /// `contribute.storage` is reloaded.
    pub fn with_overlay(
        mut self,
        overlay: impl Fn(&mut KwaaiNetConfig) + Send + Sync + 'static,
    ) -> Self {
        self.overlay = Some(Box::new(overlay));
        self
    }

    fn overlaid(&self, mut cfg: KwaaiNetConfig) -> KwaaiNetConfig {
        if let Some(overlay) = &self.overlay {
            overlay(&mut cfg);
        }
        cfg
    }

    /// The file this store reloads from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The current copy. Take it once per request and use that `Arc`
    /// throughout, so a reload part-way through cannot mix two configs.
    pub fn snapshot(&self) -> Arc<KwaaiNetConfig> {
        self.read().running.clone()
    }

    /// The file's contents as this node last checked them.
    pub fn file(&self) -> KwaaiNetConfig {
        self.read().file.clone()
    }

    /// Keys whose value in the file waits for a restart.
    pub fn restart_pending(&self) -> Vec<String> {
        self.read().restart_pending()
    }

    /// Re-read the file, check it, and take its live keys into the copy.
    ///
    /// A file that cannot be read, does not parse, or fails
    /// [`validate`](crate::ops::validate) is an error, logged with the reason,
    /// and the copy is left exactly as it was. A missing file is all
    /// defaults, as at start-up.
    pub fn reload(&self) -> Result<Change, ReloadError> {
        let result = self.read_checked().map(|fresh| self.adopt(fresh));
        match &result {
            Ok(change) => info!(
                changed = ?change.changed,
                restart_required = ?change.restart_required,
                "config reloaded from {}",
                self.path.display()
            ),
            Err(e) => warn!("config reload refused, the node keeps its running config: {e}"),
        }
        result
    }

    fn read_checked(&self) -> Result<KwaaiNetConfig, ReloadError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(ReloadError::Unreadable {
                    path: self.path.clone(),
                    message: e.to_string(),
                })
            }
        };
        let (report, cfg) = ops::check_text(&self.path.display().to_string(), &text);
        let Some(cfg) = cfg else {
            return Err(ReloadError::Invalid {
                path: self.path.clone(),
                problems: report.errors,
            });
        };
        // Refuse a problem the new file brings; one the running node already
        // started with is only repeated as a warning.
        let changed = diff_paths(&effective_value(&self.file()), &effective_value(&cfg));
        let (caused, had) = ops::split_by_change(report.errors, &changed);
        if !caused.is_empty() {
            return Err(ReloadError::Invalid {
                path: self.path.clone(),
                problems: caused,
            });
        }
        for p in had {
            warn!(
                "config {}: {} (unchanged, so the reload goes ahead)",
                p.key, p.message
            );
        }
        Ok(cfg)
    }

    fn adopt(&self, fresh: KwaaiNetConfig) -> Change {
        let mut state = self.write();
        let changed = diff_paths(&effective_value(&state.file), &effective_value(&fresh));
        let restart = changed
            .iter()
            .filter(|k| restart_required(k))
            .cloned()
            .collect();
        state.running = Arc::new(self.overlaid(merge_live(&state.running, &fresh)));
        state.file = fresh;
        Change {
            changed,
            restart_required: restart,
            restart_pending: state.restart_pending(),
        }
    }

    /// Take the block range the SIGHUP re-announce moves to from the file
    /// as last checked: the shard worker that wrote it is serving it, so it
    /// is neither stale in the copy nor waiting for a restart. Returns the
    /// range now in the copy.
    pub fn follow_block_range(&self) -> (Option<u32>, u32, bool) {
        let mut guard = self.write();
        let state = &mut *guard;
        let (start, blocks, auto) = (
            state.file.start_block,
            state.file.blocks,
            state.file.start_block_auto,
        );
        let running = Arc::make_mut(&mut state.running);
        for cfg in [running, &mut state.started] {
            cfg.start_block = start;
            cfg.blocks = blocks;
            cfg.start_block_auto = auto;
        }
        (start, blocks, auto)
    }

    /// Take an edit the node itself wrote to the file into the copy and the
    /// file record, so the node sees what it saved without a reload.
    pub fn absorb(&self, ops: &[Op]) {
        if ops.is_empty() {
            return;
        }
        let mut state = self.write();
        let running = self.overlaid(apply_ops(&state.running, ops));
        let file = apply_ops(&state.file, ops);
        state.running = Arc::new(running);
        state.file = file;
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn restart_pending(&self) -> Vec<String> {
        diff_paths(
            &effective_value(&self.started),
            &effective_value(&self.file),
        )
        .into_iter()
        .filter(|k| restart_required(k))
        .collect()
    }
}

/// `cfg` with `ops` applied to its effective value. Ops come from a diff of
/// two configs, so the result always deserializes; if it somehow did not,
/// `cfg` is kept.
fn apply_ops(cfg: &KwaaiNetConfig, ops: &[Op]) -> KwaaiNetConfig {
    let mut v: Value = effective_value(cfg);
    for op in ops {
        edit::apply_to_value(&mut v, op);
    }
    serde_yaml::from_value(v).unwrap_or_else(|_| cfg.clone())
}

static INSTALLED: OnceLock<Arc<ConfigStore>> = OnceLock::new();

/// Make `store` this process's config. `run-node` calls it once, before it
/// starts anything that reads config; a second call is ignored and returns
/// false.
pub fn install(store: Arc<ConfigStore>) -> bool {
    INSTALLED.set(store).is_ok()
}

/// The installed store: `Some` only inside the running node.
pub fn installed() -> Option<&'static Arc<ConfigStore>> {
    INSTALLED.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_over(text: &str) -> (tempfile::TempDir, ConfigStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, text).unwrap();
        let file = KwaaiNetConfig::from_text(text).unwrap();
        let mut running = file.clone();
        running.port = 4242; // a start flag
        (dir, ConfigStore::new(running, file, path))
    }

    #[test]
    fn a_valid_reload_takes_live_keys_and_reports_restart_keys() {
        let (_d, store) = store_over("port: 8080\nmodel: a/b\n");
        std::fs::write(
            store.path(),
            "port: 9000\nmodel: a/b\nshard:\n  max_tokens: 64\n",
        )
        .unwrap();
        let change = store.reload().expect("valid");
        let snap = store.snapshot();
        assert_eq!(snap.shard.max_tokens, Some(64), "live key applied");
        assert_eq!(
            snap.port, 4242,
            "the start flag stays; port waits for a restart"
        );
        assert_eq!(change.changed, vec!["port", "shard.max_tokens"]);
        assert_eq!(change.restart_required, vec!["port"]);
        assert_eq!(change.restart_pending, vec!["port"]);
    }

    /// The acceptance check: an invalid file leaves the running values as
    /// they were, and the error says why.
    #[test]
    fn an_invalid_reload_keeps_the_running_values() {
        let (_d, store) = store_over("model: a/b\nshard:\n  max_tokens: 32\n");
        let before = store.snapshot();
        for (broken, why) in [
            ("model: a/b\nshard:\n  max_tokens: [64\n", "does not parse"),
            ("model: a/b\nshard:\n  max_tokens: lots\n", "wrong type"),
            (
                "model: a/b\nmax_connections: 2\nshard:\n  max_tokens: 64\n",
                "invalid value",
            ),
            ("- just\n- a list\n", "not a mapping"),
        ] {
            std::fs::write(store.path(), broken).unwrap();
            let err = store.reload().expect_err(why);
            assert!(matches!(err, ReloadError::Invalid { .. }), "{why}: {err}");
            let after = store.snapshot();
            assert_eq!(
                effective_value(&after),
                effective_value(&before),
                "{why}: the running config changed"
            );
            assert_eq!(after.shard.max_tokens, Some(32), "{why}");
        }
        // And a good file afterwards is taken as usual.
        std::fs::write(store.path(), "model: a/b\nshard:\n  max_tokens: 64\n").unwrap();
        store.reload().expect("valid again");
        assert_eq!(store.snapshot().shard.max_tokens, Some(64));
    }

    #[test]
    fn a_deleted_file_reloads_as_defaults_for_live_keys() {
        let (_d, store) = store_over("shard:\n  max_tokens: 32\n");
        std::fs::remove_file(store.path()).unwrap();
        store.reload().expect("no file is valid");
        assert_eq!(store.snapshot().shard.max_tokens, None);
    }

    #[test]
    fn absorb_takes_the_nodes_own_write() {
        let (_d, store) = store_over("model: a/b\n");
        store.absorb(&[Op::Set(edit::path("rag_kbs.mine.top_k"), Value::from(9))]);
        let snap = store.snapshot();
        assert_eq!(snap.rag_kbs.get("mine").map(|k| k.top_k), Some(9));
        assert_eq!(snap.port, 4242, "the start flag is untouched");
    }

    #[test]
    fn the_block_range_follows_the_checked_file() {
        let (_d, store) = store_over("start_block: 0\nblocks: 8\n");
        std::fs::write(
            store.path(),
            "start_block: 8\nblocks: 4\nstart_block_auto: true\n",
        )
        .unwrap();
        store.reload().unwrap();
        assert_eq!(
            store.snapshot().start_block,
            Some(0),
            "a restart key, until followed"
        );
        assert_eq!(store.follow_block_range(), (Some(8), 4, true));
        assert_eq!(store.snapshot().start_block, Some(8));
        assert!(store.restart_pending().is_empty(), "the node serves it now");
    }
}
