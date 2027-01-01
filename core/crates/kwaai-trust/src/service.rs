//! The `Trust` service: the running node's peer reputation.
//!
//! [`Trust`] is the interface, in plain types; [`LocalTrust`] is the node's
//! implementation, the one live [`ReputationStore`] it records observations
//! into. The gRPC adapter, behind the `grpc` feature, only converts messages
//! (`grpc.rs`).
//!
//! The node is the only process that writes `reputation.json` (until R14,
//! `shard run` in the command line still does too). It records into memory
//! and saves when its owner calls [`LocalTrust::flush`] — on a timer and at
//! shutdown — so a command that asks the node sees observations the file
//! does not hold yet. A reset is saved at once, so the file a stopped node
//! leaves behind never brings a forgotten peer back.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::reputation::{
    PeerObservation, PeerReputation, PeerSelector, ReputationStore, TrustScore,
};

/// The node's peer reputation, as other processes may ask for it.
pub trait Trust: Send + Sync {
    /// The peers `peers` names, with their scores: all of them sorted by
    /// score descending, or the one peer if the store knows it (else none).
    fn list_reputation(&self, peers: &PeerSelector) -> Result<Vec<PeerReputation>, TrustError>;

    /// Forget the peers `peers` names. Returns the peer ids forgotten, sorted;
    /// empty when the store knew none of them.
    fn reset_reputation(&self, peers: &PeerSelector) -> Result<Vec<String>, TrustError>;
}

/// Why a `Trust` request did not produce a result. Each variant is one gRPC
/// status code and `ErrorInfo` reason; see `proto/trust.proto`.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    /// The request names no peers: no selector, or an empty peer id.
    #[error("{0}")]
    InvalidArgument(String),
}

impl TrustError {
    /// The `ErrorInfo` reason this error travels under.
    pub fn reason(&self) -> Reason {
        match self {
            Self::InvalidArgument(_) => Reason::InvalidArgument,
        }
    }
}

/// The typed kinds of failure, as the `ErrorInfo` reason names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    InvalidArgument,
}

impl Reason {
    pub const ALL: [Reason; 1] = [Self::InvalidArgument];

    /// The wire spelling, fixed by `proto/trust.proto`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "INVALID_ARGUMENT",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

/// Refuse a selector that names nobody.
fn check(peers: &PeerSelector) -> Result<(), TrustError> {
    match peers {
        PeerSelector::Peer(id) if id.trim().is_empty() => Err(TrustError::InvalidArgument(
            "the peer id is empty; name a peer, or ask for all".into(),
        )),
        _ => Ok(()),
    }
}

/// The running node's reputation store: the one live copy, and its file.
pub struct LocalTrust {
    path: PathBuf,
    state: Mutex<State>,
    /// Save after every observation. Only `shard run` in the command line,
    /// which writes the file itself until R14 and exits without a flush.
    write_through: bool,
}

struct State {
    store: ReputationStore,
    /// Changed in memory since the last successful save.
    dirty: bool,
}

impl LocalTrust {
    /// The store saved at `path`, or an empty one if there is none yet.
    pub fn open(path: PathBuf) -> Self {
        let store = ReputationStore::load(&path);
        Self::with_store(path, store)
    }

    /// A store already in hand, to be saved at `path`.
    pub fn with_store(path: PathBuf, store: ReputationStore) -> Self {
        Self {
            path,
            state: Mutex::new(State {
                store,
                dirty: false,
            }),
            write_through: false,
        }
    }

    /// As [`open`](Self::open), but every observation is saved as it is
    /// recorded, as the command line's `shard run` always has. The running
    /// node never uses this.
    pub fn open_write_through(path: PathBuf) -> Self {
        Self {
            write_through: true,
            ..Self::open(path)
        }
    }

    /// Where [`flush`](Self::flush) saves.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Add an observation of a peer, in memory. Visible to
    /// [`Trust::list_reputation`] at once; on disk after the next flush.
    pub fn record(&self, peer_id_b58: &str, public_name: &str, obs: PeerObservation) {
        let mut state = self.lock();
        state.store.record(peer_id_b58, public_name, obs);
        state.dirty = true;
        if self.write_through {
            match state.store.save(&self.path) {
                Ok(()) => state.dirty = false,
                Err(e) => tracing::debug!("could not save the reputation store: {e:#}"),
            }
        }
    }

    /// One peer's score, for callers inside the node's own process.
    pub fn score(&self, peer_id_b58: &str) -> TrustScore {
        self.lock().store.score(peer_id_b58)
    }

    /// Save the store if it changed since the last save.
    pub fn flush(&self) -> anyhow::Result<()> {
        let mut state = self.lock();
        if !state.dirty {
            return Ok(());
        }
        state.store.save(&self.path)?;
        state.dirty = false;
        Ok(())
    }

    /// Whether there are changes the file does not hold yet.
    pub fn is_dirty(&self) -> bool {
        self.lock().dirty
    }

    /// A panic while holding the lock leaves a store that is still whole:
    /// every mutation is a single map operation.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Trust for LocalTrust {
    fn list_reputation(&self, peers: &PeerSelector) -> Result<Vec<PeerReputation>, TrustError> {
        check(peers)?;
        Ok(self.lock().store.list(peers))
    }

    fn reset_reputation(&self, peers: &PeerSelector) -> Result<Vec<String>, TrustError> {
        check(peers)?;
        let mut state = self.lock();
        let removed = match peers {
            PeerSelector::All => state.store.reset_all(),
            PeerSelector::Peer(id) => {
                if state.store.reset(id) {
                    vec![id.clone()]
                } else {
                    Vec::new()
                }
            }
        };
        if !removed.is_empty() {
            state.dirty = true;
            // Saved now, not at the next flush: a node killed before then
            // would leave a file that still holds what was reset. A failed
            // save stays dirty, so the next flush tries again.
            match state.store.save(&self.path) {
                Ok(()) => state.dirty = false,
                Err(e) => {
                    tracing::warn!("could not save the reputation store after a reset: {e:#}")
                }
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(ts: u64) -> PeerObservation {
        PeerObservation {
            timestamp_secs: ts,
            latency_ms: 20.0,
            success: true,
            observed_tps: None,
            claimed_tps: None,
            lease_outcome: None,
        }
    }

    fn temp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::reputation::reputation_file(dir.path());
        (dir, path)
    }

    #[test]
    fn an_observation_is_listed_before_it_is_saved() {
        let (_dir, path) = temp();
        let trust = LocalTrust::open(path.clone());
        trust.record("peerA", "alpha", obs(1));

        let rows = trust.list_reputation(&PeerSelector::All).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].peer_id, "peerA");
        assert_eq!(rows[0].public_name, "alpha");
        assert!(!path.exists(), "nothing is written until a flush");
        assert!(trust.is_dirty());

        trust.flush().unwrap();
        assert!(!trust.is_dirty());
        let on_disk = ReputationStore::load(&path).list(&PeerSelector::All);
        assert_eq!(on_disk, rows, "the file holds what the node listed");
    }

    #[test]
    fn one_peer_is_an_exact_match() {
        let (_dir, path) = temp();
        let trust = LocalTrust::open(path);
        trust.record("peerAB", "ab", obs(1));
        let one = |id: &str| {
            trust
                .list_reputation(&PeerSelector::Peer(id.into()))
                .unwrap()
        };
        assert_eq!(one("peerAB").len(), 1);
        assert!(one("peerA").is_empty(), "a prefix is not a peer id");
        assert!(one("nobody").is_empty());
    }

    #[test]
    fn a_reset_takes_effect_at_once_and_is_saved() {
        let (_dir, path) = temp();
        let trust = LocalTrust::open(path.clone());
        trust.record("peerA", "a", obs(1));
        trust.record("peerB", "b", obs(1));

        let removed = trust
            .reset_reputation(&PeerSelector::Peer("peerA".into()))
            .unwrap();
        assert_eq!(removed, vec!["peerA".to_string()]);
        let left: Vec<_> = trust
            .list_reputation(&PeerSelector::All)
            .unwrap()
            .into_iter()
            .map(|r| r.peer_id)
            .collect();
        assert_eq!(left, vec!["peerB".to_string()]);
        // The reset wrote the file, peerB's unsaved observation with it.
        let on_disk = ReputationStore::load(&path);
        assert!(on_disk.peer_record("peerA").is_none());
        assert!(on_disk.peer_record("peerB").is_some());
        assert!(!trust.is_dirty());

        let none = trust
            .reset_reputation(&PeerSelector::Peer("peerA".into()))
            .unwrap();
        assert!(none.is_empty(), "an unknown peer resets nothing");

        let all = trust.reset_reputation(&PeerSelector::All).unwrap();
        assert_eq!(all, vec!["peerB".to_string()]);
        assert!(trust
            .list_reputation(&PeerSelector::All)
            .unwrap()
            .is_empty());
        assert!(ReputationStore::load(&path)
            .list(&PeerSelector::All)
            .is_empty());
    }

    #[test]
    fn an_empty_peer_id_is_refused() {
        let (_dir, path) = temp();
        let trust = LocalTrust::open(path);
        trust.record("peerA", "a", obs(1));
        for call in [
            trust
                .list_reputation(&PeerSelector::Peer(String::new()))
                .err(),
            trust
                .reset_reputation(&PeerSelector::Peer("  ".into()))
                .err(),
        ] {
            assert_eq!(call.map(|e| e.reason()), Some(Reason::InvalidArgument));
        }
        assert_eq!(trust.list_reputation(&PeerSelector::All).unwrap().len(), 1);
    }

    #[test]
    fn write_through_saves_every_observation() {
        let (_dir, path) = temp();
        let trust = LocalTrust::open_write_through(path.clone());
        trust.record("peerA", "a", obs(1));
        assert!(!trust.is_dirty());
        assert!(ReputationStore::load(&path).peer_record("peerA").is_some());
    }

    #[test]
    fn flush_without_changes_writes_nothing() {
        let (_dir, path) = temp();
        let trust = LocalTrust::open(path.clone());
        trust.flush().unwrap();
        assert!(!path.exists());
    }
}
