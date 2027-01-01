//! What every routing strategy shares: choosing a hop and classifying its failure.

use std::collections::HashSet;

use libp2p::PeerId;

use kwaai_inference::kv::{KvState, KV_MISMATCH};

use crate::block_rpc::{InferenceRequest, PayloadType, SamplingParams};
use crate::shard_cmd::{BlockServerEntry, HopFailureKind};

/// Per-hop timing record: (peer display name, start_block, end_block, elapsed_ms).
pub type HopTiming = (String, usize, usize, f64);

/// Marker in the error a hop timeout produces, so the failure classifier can
/// tell it apart from an error the peer itself reported.
pub(crate) const HOP_TIMEOUT_MARKER: &str = "hop timeout after";

/// What the native p2p layer says when a call outlives its request timeout,
/// on the calling side (`P2PError::Timeout`) and on the serving side, which
/// gives up waiting for its handler and replies with the reason (#393).
const P2P_TIMEOUT_MARKERS: [&str; 2] = ["Request timed out after", "handler timed out"];

/// Classify a hop failure from its error text.
///
/// Split out of the dispatch loop so the policy — which failures blacklist a
/// peer for the rest of the run and which leave it eligible — is testable
/// without a live peer.
pub fn classify_hop_failure(err: &str) -> HopFailureKind {
    // Native daemon wording first; the second is p2pd's.
    if kv_refusal(err).is_some() {
        HopFailureKind::KvStale
    } else if err.contains("does not support protocol") || err.contains("protocols not supported") {
        HopFailureKind::NoHandler
    } else if err.contains(HOP_TIMEOUT_MARKER)
        || P2P_TIMEOUT_MARKERS.iter().any(|m| err.contains(m))
    {
        HopFailureKind::Timeout
    } else if err.contains("stream reset")
        || err.contains("early eof")
        || err.contains("connection closed")
        // A resend the hop refused because it ran the step: its reply was lost.
        || err.contains(kwaai_inference::shard::STEP_ALREADY_IN_KV)
    {
        HopFailureKind::Transient
    } else {
        HopFailureKind::Other
    }
}

/// `KV_MISS` or `KV_MISMATCH` when `err` is a hop refusing a step for the
/// state of its session, which a fresh prefill always cures.
pub fn kv_refusal(err: &str) -> Option<&'static str> {
    use kwaai_inference::kv::{KV_MISMATCH, KV_MISS};
    [KV_MISMATCH, KV_MISS]
        .into_iter()
        .map(|c| c.split(':').next().unwrap_or(c))
        .find(|code| err.contains(code))
}

/// The entries of `chain` that may serve the hop at `pos`, most preferred
/// first. Only entries starting exactly at `pos` qualify — one starting
/// earlier would re-apply layers, since a request carries no block range.
/// Handed a pinned path that is the planned entry alone; a wider chain ranks
/// its alternatives reached-first, then by span, trust, and self-dispatch.
/// Peers in `failed_peers` are skipped unless every entry at `pos` failed:
/// then they are the last resort, as when pinning (#393), so a path pinned
/// through a failed sole server is dispatched rather than refused here.
pub fn hop_candidates<'a>(
    chain: &'a [BlockServerEntry],
    pos: usize,
    failed_peers: &HashSet<PeerId>,
    unreached: &HashSet<PeerId>,
    our_peer_id: Option<&PeerId>,
) -> Vec<&'a BlockServerEntry> {
    let at_pos = || {
        chain
            .iter()
            .filter(|e| e.start_block == pos && e.end_block > pos)
    };
    let mut candidates: Vec<&BlockServerEntry> = at_pos()
        .filter(|e| !failed_peers.contains(&e.peer_id))
        .collect();
    if candidates.is_empty() {
        candidates = at_pos().collect();
    }
    candidates.sort_by(|a, b| {
        unreached
            .contains(&a.peer_id)
            .cmp(&unreached.contains(&b.peer_id))
            .then_with(|| b.end_block.cmp(&a.end_block))
            .then_with(|| {
                b.trust_score
                    .partial_cmp(&a.trust_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                let a_self = our_peer_id == Some(&a.peer_id);
                let b_self = our_peer_id == Some(&b.peer_id);
                b_self.cmp(&a_self)
            })
    });
    candidates
}

/// A [`forward_through_chain`] failure at a block position no candidate could
/// serve. Displays as its message, so callers formatting the error see no change.
#[derive(Debug)]
pub struct ChainPositionError {
    pub block: usize,
    pub(crate) message: String,
}

impl std::fmt::Display for ChainPositionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ChainPositionError {}

/// A hop refused a step because its session is gone or differs; see [`kv_refusal`].
#[derive(Debug)]
pub struct KvRefused {
    pub block: usize,
    pub(crate) message: String,
}

impl std::fmt::Display for KvRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KvRefused {}

/// Whether a hop's [`KvRefused`] is a cache fallback rather than its fault:
/// only when the step sent it an expectation, which a lost session fails
/// honestly. On any other step the hop lost a session mid-run, or names a
/// refusal it was never asked to make, so it is blacklisted and recorded.
pub(crate) fn kv_refusal_excused(kind: HopFailureKind, req: &InferenceRequest) -> bool {
    kind == HopFailureKind::KvStale && req.expect_kv.is_some()
}

/// Why a hop's successful reply to `req` cannot be used, if it cannot: a step
/// carrying an expectation must come back with the hop holding exactly that
/// state plus the step. A server older than `expect_kv` ignores it and runs
/// the step on whatever it holds, perhaps nothing, so its reply has no `kv`.
pub(crate) fn unconfirmed_kv(req: &InferenceRequest, got: Option<&KvState>) -> Option<String> {
    let want = req.expect_kv?;
    let n = match req.payload_type {
        PayloadType::TokenIds => req.data.len() / 4,
        PayloadType::HiddenStates => req.shape.get(1).copied().unwrap_or(0) as usize,
    };
    let end = u64::from(want.len) + n as u64;
    match got {
        Some(kv) if u64::from(kv.len) == end => None,
        Some(kv) => Some(format!(
            "{KV_MISMATCH} (reply holds {}, expected {end})",
            kv.len
        )),
        None => Some(format!(
            "{KV_MISMATCH} (reply carries no session state; expected {end} — a server without expect_kv)"
        )),
    }
}

/// The request a hop's hidden states go on in, by star or chain. `sample` rides
/// along: only the last node acts on it.
pub(crate) fn hidden_states_request(
    session_id: u64,
    seq_pos: u32,
    shape: Vec<u32>,
    data: Vec<u8>,
    sample: Option<SamplingParams>,
) -> InferenceRequest {
    InferenceRequest {
        session_id,
        seq_pos,
        payload_type: PayloadType::HiddenStates,
        shape,
        data,
        sample,
        expect_kv: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The p2p layer's own timeouts are timeouts, not generic failures: the
    /// 30 s request timeout fired first in #393 and was logged as `Other`.
    #[test]
    fn a_p2p_request_timeout_is_classified_timeout() {
        for err in [
            "block forward: Request timed out after 30000ms".to_string(),
            "remote error: handler timed out".to_string(),
            format!("{HOP_TIMEOUT_MARKER} 300s — peer unresponsive or compute too slow"),
        ] {
            assert_eq!(classify_hop_failure(&err), HopFailureKind::Timeout, "{err}");
        }
        assert_eq!(classify_hop_failure("Dial failed"), HopFailureKind::Other);
    }

    #[test]
    fn a_kv_refusal_is_classified_kv_stale() {
        use kwaai_inference::kv::{KV_MISMATCH, KV_MISS};
        for (err, code) in [
            (format!("remote: {KV_MISS} (session 7)"), "KV_MISS"),
            (format!("block forward: {KV_MISMATCH}"), "KV_MISMATCH"),
            ("KV_MISS".to_string(), "KV_MISS"),
        ] {
            assert_eq!(kv_refusal(&err), Some(code), "{err}");
            assert_eq!(classify_hop_failure(&err), HopFailureKind::KvStale, "{err}");
        }
        assert_eq!(kv_refusal("stream reset"), None);
    }

    /// Only a hop that was sent an expectation may refuse for its session
    /// without being blacklisted.
    #[test]
    fn a_kv_refusal_is_excused_only_on_a_step_that_expected_state() {
        use kwaai_inference::kv::KvExpect;
        let mut req = hidden_states_request(7, 9, vec![1, 1, 4], vec![0; 8], None);
        assert!(!kv_refusal_excused(HopFailureKind::KvStale, &req));
        req.expect_kv = Some(KvExpect {
            len: 9,
            digest: [1; 32],
        });
        assert!(kv_refusal_excused(HopFailureKind::KvStale, &req));
        assert!(!kv_refusal_excused(HopFailureKind::Other, &req));
    }

    /// A reply to a step that carried an expectation is used only if the hop
    /// reports exactly that state plus the step.
    #[test]
    fn a_reply_that_does_not_confirm_an_expectation_is_refused() {
        use kwaai_inference::kv::KvExpect;
        let kv = |len| KvState {
            len,
            digest: [0; 32],
            expires_in_s: 600,
        };
        let expect = Some(KvExpect {
            len: 9,
            digest: [1; 32],
        });
        // Hidden states, 3 positions.
        let mut hid = hidden_states_request(7, 9, vec![1, 3, 4], vec![0; 24], None);
        assert_eq!(unconfirmed_kv(&hid, None), None, "no expectation, no check");
        hid.expect_kv = expect;
        assert_eq!(unconfirmed_kv(&hid, Some(&kv(12))), None);
        for got in [None, Some(kv(3)), Some(kv(9)), Some(kv(13))] {
            let why = unconfirmed_kv(&hid, got.as_ref()).expect("refused");
            assert_eq!(kv_refusal(&why), Some("KV_MISMATCH"), "{why}");
        }
        // Token ids, 2 positions: an older server's reply has no `kv`.
        let (shape, data) = crate::block_rpc::token_ids_to_bytes(&[5, 6]);
        let ids = InferenceRequest {
            session_id: 7,
            seq_pos: 9,
            payload_type: PayloadType::TokenIds,
            shape,
            data,
            sample: None,
            expect_kv: expect,
        };
        assert_eq!(unconfirmed_kv(&ids, Some(&kv(11))), None);
        assert!(unconfirmed_kv(&ids, None).is_some());
    }

    #[test]
    fn the_next_hop_request_carries_sample_on() {
        let p = SamplingParams {
            temperature: 0.7,
            top_k: 40,
            top_p: 0.9,
        };
        let r = hidden_states_request(7, 3, vec![1, 1, 2], vec![0; 4], Some(p));
        assert_eq!((r.session_id, r.seq_pos), (7, 3));
        assert_eq!(r.payload_type, PayloadType::HiddenStates);
        assert_eq!(r.sample, Some(p));
    }
}
