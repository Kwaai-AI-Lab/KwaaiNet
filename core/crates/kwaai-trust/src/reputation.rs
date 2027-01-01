//! Local peer reputation store — subjective, evidence-based trust scores.
//!
//! Each node maintains its own view of peer reliability: latency, availability,
//! and observed vs. claimed throughput.  No global scores, no central authority.
//!
//! Persisted to `reputation.json` in the node's home directory, whose path the
//! caller passes in: this crate knows no KwaaiNet configuration. The running
//! node keeps the one live copy ([`crate::service::LocalTrust`]); everyone
//! else asks it, or reads the file while the node is stopped.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// The store's file name inside the node's home directory.
pub const REPUTATION_FILE: &str = "reputation.json";

/// The store's path inside the node's home directory `home`.
pub fn reputation_file(home: &Path) -> PathBuf {
    home.join(REPUTATION_FILE)
}

// ---------------------------------------------------------------------------
// Observation (single measurement sample)
// ---------------------------------------------------------------------------

/// Capacity Lease negotiation outcome, tagged onto an observation for
/// diagnostics — orthogonal to `success`, which alone drives `score()`.
/// A clean `DeniedHonest` still means `success: true` (the peer answered
/// correctly, it was just full); only `BrokenPromise` (granted, then failed
/// to honor) should also carry `success: false` on the same observation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum LeaseOutcome {
    Granted,
    DeniedHonest,
    BrokenPromise,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerObservation {
    pub timestamp_secs: u64,
    pub latency_ms: f64,
    pub success: bool,
    /// Tokens/sec measured by the caller for this hop (None when not applicable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_tps: Option<f64>,
    /// Tokens/sec the peer claimed in its DHT announcement (None when unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_tps: Option<f64>,
    /// Diagnostic tag from a Capacity Lease negotiation, if this observation
    /// came from one. `#[serde(default)]` keeps existing `reputation.json`
    /// files (written before this field existed) loading cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_outcome: Option<LeaseOutcome>,
}

// ---------------------------------------------------------------------------
// PeerRecord (ring buffer of observations per peer)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRecord {
    pub peer_id_b58: String,
    pub public_name: String,
    pub observations: VecDeque<PeerObservation>,
    pub first_seen_secs: u64,
    pub last_seen_secs: u64,
}

impl PeerRecord {
    fn new(peer_id_b58: &str, public_name: &str, now: u64) -> Self {
        Self {
            peer_id_b58: peer_id_b58.to_string(),
            public_name: public_name.to_string(),
            observations: VecDeque::new(),
            first_seen_secs: now,
            last_seen_secs: now,
        }
    }
}

// ---------------------------------------------------------------------------
// TrustTier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TrustTier {
    Unknown,
    Known,
    Verified,
    Trusted,
}

impl TrustTier {
    pub fn as_str(self) -> &'static str {
        match self {
            TrustTier::Unknown => "UNKNOWN",
            TrustTier::Known => "KNOWN",
            TrustTier::Verified => "VERIFIED",
            TrustTier::Trusted => "TRUSTED",
        }
    }
}

// ---------------------------------------------------------------------------
// TrustScore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TrustScore {
    pub score: f64,
    pub tier: TrustTier,
    pub sample_count: usize,
    pub avg_latency_ms: f64,
    pub availability: f64,
    pub throughput_ratio: Option<f64>,
}

// ---------------------------------------------------------------------------
// What a caller asks for, and what it gets back
// ---------------------------------------------------------------------------

/// Which peers a request is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerSelector {
    /// Every peer the store holds.
    All,
    /// The peer with exactly this base58 peer id. Prefixes are the command
    /// line's convenience, resolved there against the full list.
    Peer(String),
}

/// One peer's record and its score, as a plain value.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerReputation {
    pub peer_id: String,
    pub public_name: String,
    pub score: f64,
    pub tier: TrustTier,
    pub sample_count: usize,
    pub avg_latency_ms: f64,
    pub availability: f64,
    pub throughput_ratio: Option<f64>,
    pub first_seen_secs: u64,
    pub last_seen_secs: u64,
}

impl PeerReputation {
    /// `peer_id` is the store's key, which is what reset and lookups use.
    fn new(peer_id: &str, record: &PeerRecord, score: TrustScore) -> Self {
        Self {
            peer_id: peer_id.to_string(),
            public_name: record.public_name.clone(),
            score: score.score,
            tier: score.tier,
            sample_count: score.sample_count,
            avg_latency_ms: score.avg_latency_ms,
            availability: score.availability,
            throughput_ratio: score.throughput_ratio,
            first_seen_secs: record.first_seen_secs,
            last_seen_secs: record.last_seen_secs,
        }
    }
}

// ---------------------------------------------------------------------------
// ReputationStore
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReputationStore {
    peers: HashMap<String, PeerRecord>,
    #[serde(default = "default_max_obs")]
    max_observations: usize,
}

fn default_max_obs() -> usize {
    100
}

impl Default for ReputationStore {
    fn default() -> Self {
        Self {
            peers: HashMap::new(),
            max_observations: 100,
        }
    }
}

impl ReputationStore {
    #[cfg(test)]
    pub fn with_max_observations(max: usize) -> Self {
        Self {
            peers: HashMap::new(),
            max_observations: max,
        }
    }

    // ── Persistence ──────────────────────────────────────────────────────────

    /// The store at `path`: empty when there is no file, and empty (with a
    /// warning) when the file does not parse.
    pub fn load(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(path)
            .context("read reputation file")
            .and_then(|s| serde_json::from_str(&s).context("parse reputation json"))
        {
            Ok(store) => store,
            Err(e) => {
                tracing::warn!("Could not load reputation store: {e} — starting fresh");
                Self::default()
            }
        }
    }

    /// Write the store to `path`, in the format [`load`](Self::load) reads.
    ///
    /// Written to a temporary file beside it and renamed into place, so a
    /// reader never sees half a file. The temporary name carries the process
    /// id: the node and `shard run` (until R14) may save at the same moment.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, json).context("write reputation file")?;
        std::fs::rename(&tmp, path).context("replace reputation file")
    }

    // ── Mutation ─────────────────────────────────────────────────────────────

    /// Add one observation of a peer. In memory only: the owner saves.
    pub fn record(&mut self, peer_id_b58: &str, public_name: &str, obs: PeerObservation) {
        let now = obs.timestamp_secs;
        let record = self
            .peers
            .entry(peer_id_b58.to_string())
            .or_insert_with(|| PeerRecord::new(peer_id_b58, public_name, now));

        // Update display name if it changed.
        if !public_name.is_empty() {
            record.public_name = public_name.to_string();
        }
        record.last_seen_secs = now;

        // Cap ring buffer at max_observations.
        if record.observations.len() >= self.max_observations {
            record.observations.pop_front();
        }
        record.observations.push_back(obs);
    }

    /// Forget a peer. In memory only: the owner saves. Whether it was known.
    pub fn reset(&mut self, peer_id_b58: &str) -> bool {
        self.peers.remove(peer_id_b58).is_some()
    }

    /// Forget every peer; the ids forgotten, sorted.
    pub fn reset_all(&mut self) -> Vec<String> {
        let mut ids: Vec<String> = self.peers.drain().map(|(id, _)| id).collect();
        ids.sort();
        ids
    }

    // ── Scoring ──────────────────────────────────────────────────────────────

    /// Compute a local trust score for a peer.
    ///
    /// Scoring formula (from reputation.md):
    /// ```text
    /// s_availability  = successes / total
    /// s_throughput    = (avg_observed_tps / claimed_tps).clamp(0, 1)   (0 when no tps data)
    /// s_latency       = exp(−avg_latency_ms / 500)
    /// score_metrics   = 0.5 × s_avail + 0.3 × s_tput + 0.2 × s_lat
    /// ```
    pub fn score(&self, peer_id_b58: &str) -> TrustScore {
        let Some(record) = self.peers.get(peer_id_b58) else {
            return TrustScore {
                score: 0.0,
                tier: TrustTier::Unknown,
                sample_count: 0,
                avg_latency_ms: 0.0,
                availability: 0.0,
                throughput_ratio: None,
            };
        };

        let n = record.observations.len();
        if n == 0 {
            return TrustScore {
                score: 0.0,
                tier: TrustTier::Unknown,
                sample_count: 0,
                avg_latency_ms: 0.0,
                availability: 0.0,
                throughput_ratio: None,
            };
        }

        let successes = record.observations.iter().filter(|o| o.success).count() as f64;
        let s_availability = successes / n as f64;

        let total_latency: f64 = record.observations.iter().map(|o| o.latency_ms).sum();
        let avg_latency_ms = total_latency / n as f64;
        let s_latency = (-avg_latency_ms / 500.0_f64).exp();

        // Throughput ratio: use observations that have both observed and claimed tps.
        let tps_pairs: Vec<(f64, f64)> = record
            .observations
            .iter()
            .filter_map(|o| o.observed_tps.zip(o.claimed_tps))
            .collect();

        let throughput_ratio = if tps_pairs.is_empty() {
            None
        } else {
            let avg_observed: f64 =
                tps_pairs.iter().map(|(o, _)| o).sum::<f64>() / tps_pairs.len() as f64;
            let avg_claimed: f64 =
                tps_pairs.iter().map(|(_, c)| c).sum::<f64>() / tps_pairs.len() as f64;
            Some((avg_observed / avg_claimed).clamp(0.0, 1.0))
        };
        let s_throughput = throughput_ratio.unwrap_or(0.0);

        let score = 0.5 * s_availability + 0.3 * s_throughput + 0.2 * s_latency;

        let tier = if n < 5 {
            TrustTier::Unknown
        } else if score < 0.40 {
            TrustTier::Known
        } else if score < 0.70 {
            TrustTier::Verified
        } else {
            TrustTier::Trusted
        };

        TrustScore {
            score,
            tier,
            sample_count: n,
            avg_latency_ms,
            availability: s_availability,
            throughput_ratio,
        }
    }

    // ── Queries ──────────────────────────────────────────────────────────────

    /// All known peers with their computed trust score, sorted by score descending.
    pub fn all_scored(&self) -> Vec<(String, TrustScore)> {
        let mut scored: Vec<(String, TrustScore)> = self
            .peers
            .keys()
            .map(|id| (id.clone(), self.score(id)))
            .collect();
        scored.sort_by(|a, b| {
            b.1.score
                .partial_cmp(&a.1.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        scored
    }

    pub fn peer_record(&self, peer_id_b58: &str) -> Option<&PeerRecord> {
        self.peers.get(peer_id_b58)
    }

    /// The peers `selector` names, each with its score: all of them sorted
    /// by score descending (then peer id), or the one peer, exactly, if known.
    pub fn list(&self, selector: &PeerSelector) -> Vec<PeerReputation> {
        let row = |id: &str| {
            self.peers
                .get(id)
                .map(|record| PeerReputation::new(id, record, self.score(id)))
        };
        match selector {
            PeerSelector::All => self
                .all_scored()
                .into_iter()
                .filter_map(|(id, _)| row(&id))
                .collect(),
            PeerSelector::Peer(id) => row(id).into_iter().collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Timestamp helper
// ---------------------------------------------------------------------------

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(latency_ms: f64, success: bool) -> PeerObservation {
        PeerObservation {
            timestamp_secs: 1_000_000,
            latency_ms,
            success,
            observed_tps: None,
            claimed_tps: None,
            lease_outcome: None,
        }
    }

    #[test]
    fn unknown_with_no_data() {
        let store = ReputationStore::default();
        let s = store.score("nonexistent");
        assert_eq!(s.tier, TrustTier::Unknown);
        assert_eq!(s.sample_count, 0);
    }

    #[test]
    fn unknown_with_few_samples() {
        let mut store = ReputationStore::default();
        for _ in 0..4 {
            store.record("peer1", "Alice", obs(10.0, true));
        }
        let s = store.score("peer1");
        assert_eq!(s.tier, TrustTier::Unknown);
        assert_eq!(s.sample_count, 4);
    }

    #[test]
    fn trusted_with_good_data() {
        let mut store = ReputationStore::default();
        for _ in 0..10 {
            store.record("peer2", "Bob", obs(50.0, true));
        }
        let s = store.score("peer2");
        // availability=1.0, latency=exp(-0.1)≈0.905, tput=0 → score≈0.5+0+0.181≈0.681
        assert!(s.score >= 0.60, "expected ≥ 0.60, got {}", s.score);
        assert!(s.tier >= TrustTier::Verified);
    }

    #[test]
    fn known_with_high_latency_and_failures() {
        let mut store = ReputationStore::default();
        for i in 0..10 {
            store.record("peer3", "Eve", obs(2000.0, i % 2 == 0));
        }
        let s = store.score("peer3");
        // availability≈0.5, latency=exp(-4)≈0.018, tput=0 → score≈0.25+0+0.0036≈0.25
        assert!(s.score < 0.40, "expected < 0.40, got {}", s.score);
        assert_eq!(s.tier, TrustTier::Known);
    }

    #[test]
    fn throughput_ratio_recorded() {
        let mut store = ReputationStore::default();
        for _ in 0..10 {
            store.record(
                "peer4",
                "Test",
                PeerObservation {
                    timestamp_secs: 1_000_000,
                    latency_ms: 50.0,
                    success: true,
                    observed_tps: Some(6.0),
                    claimed_tps: Some(10.0),
                    lease_outcome: None,
                },
            );
        }
        let s = store.score("peer4");
        assert!((s.throughput_ratio.unwrap() - 0.6).abs() < 0.01);
    }

    #[test]
    fn ring_buffer_capped() {
        let mut store = ReputationStore::with_max_observations(5);
        for i in 0..10u64 {
            store.record(
                "peer5",
                "Capped",
                PeerObservation {
                    timestamp_secs: i,
                    latency_ms: 10.0,
                    success: true,
                    observed_tps: None,
                    claimed_tps: None,
                    lease_outcome: None,
                },
            );
        }
        let record = store.peer_record("peer5").unwrap();
        assert_eq!(record.observations.len(), 5);
        // Should contain the 5 most recent (timestamps 5..9)
        assert_eq!(record.observations.front().unwrap().timestamp_secs, 5);
    }

    #[test]
    fn reset_clears_peer() {
        let mut store = ReputationStore::default();
        store.record("peer6", "Clear", obs(10.0, true));
        assert!(store.peer_record("peer6").is_some());
        store.reset("peer6");
        assert!(store.peer_record("peer6").is_none());
    }
}

/// `reputation.json` as `main` writes it today loads unchanged, and writes
/// back in the same shape.
#[cfg(test)]
mod file_format {
    use super::*;

    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/reputation-main.json"
    );
    const ALPHA: &str = "12D3KooWH3uVF6wv47WnArKHk5p6cvgCJEb74UTmxztmQDc298L3";
    const EMPTY: &str = "12D3KooWQYhTNQdmr3ArTeUHRYzFg94BKyTkoWBDWez9kSCVe2Xo";

    #[test]
    fn todays_file_loads_unchanged() {
        let store = ReputationStore::load(Path::new(FIXTURE));
        let rows = store.list(&PeerSelector::All);
        let ids: Vec<&str> = rows.iter().map(|r| r.peer_id.as_str()).collect();
        assert_eq!(ids, vec![ALPHA, EMPTY], "every peer, by score");

        let alpha = &rows[0];
        assert_eq!(alpha.public_name, "bootstrap-1.example.org");
        assert_eq!(alpha.sample_count, 3);
        assert!((alpha.availability - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(alpha.throughput_ratio, Some(0.4775));
        assert_eq!(
            (alpha.first_seen_secs, alpha.last_seen_secs),
            (1_700_000_000, 1_700_000_600)
        );
        let record = store.peer_record(ALPHA).unwrap();
        let outcomes: Vec<_> = record
            .observations
            .iter()
            .map(|o| o.lease_outcome)
            .collect();
        assert_eq!(
            outcomes,
            vec![
                None,
                Some(LeaseOutcome::BrokenPromise),
                Some(LeaseOutcome::DeniedHonest)
            ]
        );
        assert_eq!(rows[1].sample_count, 0);
    }

    #[test]
    fn a_save_writes_the_same_document() {
        let original: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(FIXTURE).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = reputation_file(dir.path());
        ReputationStore::load(Path::new(FIXTURE))
            .save(&path)
            .unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written, original);
    }

    #[test]
    fn a_file_without_max_observations_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = reputation_file(dir.path());
        std::fs::write(&path, r#"{"peers":{}}"#).unwrap();
        let store = ReputationStore::load(&path);
        assert!(store.list(&PeerSelector::All).is_empty());
        assert_eq!(store.max_observations, 100);
    }
}
