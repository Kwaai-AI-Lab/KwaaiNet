//! What every routing strategy shares: choosing a hop and classifying its failure.

use std::collections::HashSet;

use libp2p::PeerId;

use crate::block_rpc::{InferenceRequest, PayloadType, SamplingParams};
use crate::shard_cmd::{BlockServerEntry, HopFailureKind};

/// Per-hop timing record: (peer display name, start_block, end_block, elapsed_ms).
pub type HopTiming = (String, usize, usize, f64);

/// Marker in the error a hop timeout produces, so the failure classifier can
/// tell it apart from an error the peer itself reported.
pub(crate) const HOP_TIMEOUT_MARKER: &str = "hop timeout after";

/// Classify a hop failure from its error text.
///
/// Split out of the dispatch loop so the policy — which failures blacklist a
/// peer for the rest of the run and which leave it eligible — is testable
/// without a live peer.
pub fn classify_hop_failure(err: &str) -> HopFailureKind {
    // Native daemon wording first; the second is p2pd's.
    if err.contains("does not support protocol") || err.contains("protocols not supported") {
        HopFailureKind::NoHandler
    } else if err.contains(HOP_TIMEOUT_MARKER) {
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

/// The entries of `chain` that may serve the hop at `pos`, most preferred
/// first. Only entries starting exactly at `pos` qualify — one starting
/// earlier would re-apply layers, since a request carries no block range.
/// Handed a pinned path that is the planned entry alone; a wider chain ranks
/// its alternatives reached-first, then by span, trust, and self-dispatch.
pub fn hop_candidates<'a>(
    chain: &'a [BlockServerEntry],
    pos: usize,
    failed_peers: &HashSet<PeerId>,
    unreached: &HashSet<PeerId>,
    our_peer_id: Option<&PeerId>,
) -> Vec<&'a BlockServerEntry> {
    let mut candidates: Vec<&BlockServerEntry> = chain
        .iter()
        .filter(|e| e.start_block == pos && e.end_block > pos)
        .filter(|e| !failed_peers.contains(&e.peer_id))
        .collect();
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
