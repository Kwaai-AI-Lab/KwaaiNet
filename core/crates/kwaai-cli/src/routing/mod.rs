//! How one token step travels the pinned path. Each strategy lives in its
//! own file; discovery, path pinning and circuits stay in `shard_cmd`.

pub mod conversation_cache;
pub mod forward_chain;
mod hop;
mod star;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::peer_rpc::PeerRpc;
use anyhow::Result;
use kwaai_inference::kv::{KvExpect, KvState};
use libp2p::PeerId;

use self::forward_chain::ChainOriginator;
use crate::block_rpc::{InferenceRequest, InferenceResponse, PayloadType};
use crate::config::KwaaiNetConfig;
use crate::display::print_warning;
use crate::reputation::ReputationStore;
use crate::shard_cmd::{BlockServerEntry, ProgressSink, TokenContext};

#[cfg(test)]
pub use hop::{classify_hop_failure, hop_candidates};
pub use hop::{ChainPositionError, HopTiming, KvRefused};
pub use star::forward_through_chain;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RouteMode {
    /// Every hop returns to the originator.
    Star,
    /// Hop to hop; the last returns to the originator.
    Chain,
}

impl RouteMode {
    /// A typed `--route` wins; otherwise `shard.forward_chain.originate`.
    pub fn resolve(flag: Option<RouteMode>, cfg: &KwaaiNetConfig) -> Self {
        flag.unwrap_or(if cfg.shard.forward_chain.originate {
            Self::Chain
        } else {
            Self::Star
        })
    }
}

/// A run's routing strategy.
pub enum Router {
    Star,
    Chain(ChainOriginator),
}

impl Router {
    /// A chain the node cannot set up degrades to star with a warning rather
    /// than failing the run.
    pub async fn open<P: PeerRpc>(mode: RouteMode, rpc: &P, our_peer_id: &PeerId) -> Self {
        match mode {
            RouteMode::Star => Self::Star,
            RouteMode::Chain => match ChainOriginator::open(rpc, our_peer_id).await {
                Ok(o) => Self::Chain(o),
                Err(e) => {
                    print_warning(&format!("forward chain unavailable ({e:#}) — using star"));
                    Self::Star
                }
            },
        }
    }

    /// One line for `--stats`.
    pub fn summary(&self) -> String {
        match self {
            Self::Star => "star".into(),
            Self::Chain(o) => match &o.fallback {
                None => format!("forward chain ({} decode steps)", o.steps),
                Some(why) => format!("forward chain for {} steps, then star: {why}", o.steps),
            },
        }
    }

    /// Run one token step. Same contract as [`forward_through_chain`]; a
    /// forward chain carries decode steps only.
    #[allow(clippy::too_many_arguments)]
    pub async fn forward<P: PeerRpc>(
        &mut self,
        client: &mut P,
        chain: &[BlockServerEntry],
        total_blocks: usize,
        session_id: u64,
        seq_pos: u32,
        first_request: InferenceRequest,
        our_peer_id: Option<&PeerId>,
        failed_peers: &mut HashSet<PeerId>,
        unreached: &HashSet<PeerId>,
        sink: Option<&dyn ProgressSink>,
        reputation: Option<Arc<Mutex<ReputationStore>>>,
        token_ctx: TokenContext,
    ) -> Result<InferenceResponse> {
        self.forward_kv(
            client,
            chain,
            total_blocks,
            session_id,
            seq_pos,
            first_request,
            our_peer_id,
            failed_peers,
            unreached,
            sink,
            reputation,
            token_ctx,
            &mut StepKv::default(),
        )
        .await
    }

    /// [`Router::forward`], attaching `kv.expect` per hop and collecting each
    /// hop's reported state into `kv.reported`. A step expecting state goes star.
    #[allow(clippy::too_many_arguments)]
    pub async fn forward_kv<P: PeerRpc>(
        &mut self,
        client: &mut P,
        chain: &[BlockServerEntry],
        total_blocks: usize,
        session_id: u64,
        seq_pos: u32,
        first_request: InferenceRequest,
        our_peer_id: Option<&PeerId>,
        failed_peers: &mut HashSet<PeerId>,
        unreached: &HashSet<PeerId>,
        sink: Option<&dyn ProgressSink>,
        reputation: Option<Arc<Mutex<ReputationStore>>>,
        token_ctx: TokenContext,
        kv: &mut StepKv,
    ) -> Result<InferenceResponse> {
        match self {
            Self::Chain(o) if o.fallback.is_none() && by_chain(&first_request, kv, chain.len()) => {
                o.step(
                    client,
                    chain,
                    total_blocks,
                    session_id,
                    seq_pos,
                    first_request,
                    our_peer_id,
                    failed_peers,
                    unreached,
                    sink,
                    reputation,
                    token_ctx,
                    kv,
                )
                .await
            }
            _ => {
                forward_through_chain(
                    client,
                    chain,
                    total_blocks,
                    session_id,
                    seq_pos,
                    first_request,
                    our_peer_id,
                    failed_peers,
                    unreached,
                    sink,
                    reputation,
                    token_ctx,
                    kv,
                )
                .await
            }
        }
    }
}

/// One hop's session state as it reported it after a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopKv {
    pub peer_id: PeerId,
    pub start_block: usize,
    pub kv: Option<KvState>,
}

/// Per-hop KV bookkeeping for one step: what each hop must hold going in,
/// and what each reported holding after.
#[derive(Debug, Default)]
pub struct StepKv {
    pub expect: Vec<(PeerId, usize, KvExpect)>,
    pub reported: Vec<HopKv>,
}

impl StepKv {
    /// What the hop `peer` serving from `start_block` is expected to hold.
    pub fn expect_for(&self, peer: &PeerId, start_block: usize) -> Option<KvExpect> {
        self.expect
            .iter()
            .find(|(p, s, _)| p == peer && *s == start_block)
            .map(|(_, _, e)| *e)
    }

    pub fn report(&mut self, peer_id: PeerId, start_block: usize, kv: Option<KvState>) {
        self.reported.push(HopKv {
            peer_id,
            start_block,
            kv,
        });
    }
}

/// Whether a step may go by forward chain: a decode step over several hops
/// that proves no hop's state, since a chain request never carries one.
fn by_chain(req: &InferenceRequest, kv: &StepKv, hops: usize) -> bool {
    kv.expect.is_empty() && is_decode_step(req) && hops > 1
}

/// Whether a step is one sampled token, the only kind a chain server takes;
/// prefill chunks go star.
fn is_decode_step(req: &InferenceRequest) -> bool {
    req.payload_type == PayloadType::TokenIds && req.seq_pos > 0 && req.data.len() == 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_rpc::token_ids_to_bytes;

    fn token_step(seq_pos: u32, ids: &[u32]) -> InferenceRequest {
        let (shape, data) = token_ids_to_bytes(ids);
        InferenceRequest {
            session_id: 1,
            seq_pos,
            payload_type: PayloadType::TokenIds,
            shape,
            data,
            sample: None,
            expect_kv: None,
        }
    }

    /// A prefill chunk past the first sits at `seq_pos > 0` too; sending it by
    /// chain would be refused and drop the rest of the run to star.
    #[test]
    fn only_a_single_token_decode_step_goes_by_chain() {
        assert!(is_decode_step(&token_step(7, &[42])));
        assert!(!is_decode_step(&token_step(0, &[42])), "a one-token prompt");
        assert!(!is_decode_step(&token_step(0, &[1, 2, 3])), "first chunk");
        assert!(!is_decode_step(&token_step(256, &[1, 2, 3])), "later chunk");
    }

    /// A resumed turn's first step goes star even when it is a single token.
    #[test]
    fn a_step_expecting_kv_never_goes_by_chain() {
        let step = token_step(7, &[42]);
        assert!(by_chain(&step, &StepKv::default(), 2));
        assert!(!by_chain(&step, &StepKv::default(), 1));
        let kv = StepKv {
            expect: vec![(
                PeerId::random(),
                0,
                KvExpect {
                    len: 7,
                    digest: [0; 32],
                },
            )],
            reported: vec![],
        };
        assert!(!by_chain(&step, &kv, 2));
    }

    #[test]
    fn originating_is_off_unless_asked() {
        let mut cfg = KwaaiNetConfig::default();
        assert!(cfg.shard.forward_chain.serve, "serving defaults on");
        assert_eq!(RouteMode::resolve(None, &cfg), RouteMode::Star);
        assert_eq!(
            RouteMode::resolve(Some(RouteMode::Chain), &cfg),
            RouteMode::Chain
        );
        cfg.shard.forward_chain.originate = true;
        assert_eq!(RouteMode::resolve(None, &cfg), RouteMode::Chain);
        assert_eq!(
            RouteMode::resolve(Some(RouteMode::Star), &cfg),
            RouteMode::Star
        );
    }

    #[test]
    fn the_config_block_reads_and_stays_out_of_a_default_file() {
        let cfg: KwaaiNetConfig =
            serde_yaml::from_str("shard:\n  forward_chain:\n    originate: true\n").unwrap();
        assert!(cfg.shard.forward_chain.originate && cfg.shard.forward_chain.serve);
        let y = serde_yaml::to_string(&KwaaiNetConfig::default()).unwrap();
        assert!(!y.contains("forward_chain"), "{y}");

        let mut cfg = KwaaiNetConfig::default();
        cfg.set_key("shard.forward_chain.originate", "true")
            .unwrap();
        cfg.set_key("shard.forward_chain.serve", "false").unwrap();
        assert!(cfg.shard.forward_chain.originate && !cfg.shard.forward_chain.serve);
    }
}
