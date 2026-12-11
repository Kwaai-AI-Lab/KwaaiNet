//! Inter-node activation tensor protocol for distributed block sharding.
//!
//! Protocol ID: `/kwaai/inference/1.0.0`
//!
//! Message flow:
//! ```text
//! Coordinator                          Block Server
//!   │── InferenceRequest (msgpack) ──────────────▶│
//!   │   {session_id, seq_pos,                      │
//!   │    payload_type, shape, data}                 │
//!   │                                               │  runs local blocks
//!   │◀── InferenceResponse (msgpack) ──────────────│
//!   │   {session_id, response_type,                 │
//!   │    shape, data}                               │
//! ```
//!
//! Tensor data is serialised as raw little-endian bytes:
//! - Token IDs: `u32-LE` each
//! - Hidden states / logits: `f16-LE` each (native half precision)
//!
//! A request that carries [`SamplingParams`] asks the last node to sample the next
//! token itself and reply with [`ResponseType::TokenId`]: 4 bytes instead of the
//! full-vocabulary logits (256 KB for a 131k vocabulary), on every decode step.
//! Servers that predate the field ignore it and return logits, which the client
//! then samples as before — see [`next_token`].

use anyhow::{bail, Context, Result};
use candle_core::{DType, Device, Tensor};
use kwaai_inference::kv::{KvState, KvStep};
use kwaai_inference::TransformerShard;
use kwaai_p2p_daemon::P2PClient;
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

// ── Lazy-load cell ─────────────────────────────────────────────────────────────

/// Shared, lazily populated shard slot.
///
/// Starts as `None` (node is "warming up" — registered on map but not yet
/// serving inference).  The background load task writes `Some(shard)` when
/// model weights have been fully loaded.  Inference handlers read this cell
/// without blocking the load task.
pub type ShardCell = Arc<RwLock<Option<Arc<LoadedShard>>>>;

/// The engine behind one `shard serve`: candle everywhere, MLX when built for it.
/// MLX forwards take `&mut self`, hence the mutex — one request at a time per shard.
/// The block range is copied out at load so no async context ever waits on it.
// One per process, behind an Arc: variant size is irrelevant.
#[allow(clippy::large_enum_variant)]
pub enum LoadedShard {
    Candle(TransformerShard),
    #[cfg(mlx)]
    Mlx {
        blocks: (usize, usize),
        is_first: bool,
        is_last: bool,
        sessions: kwaai_inference::mlx_shard::MlxSessions,
        shard: std::sync::Mutex<kwaai_inference::mlx_shard::MlxTransformerShard>,
    },
    #[cfg(feature = "synthetic")]
    Synthetic(crate::synthetic::SyntheticShard),
}

/// Lock, recovering from poison: a forward that panicked leaves the weights
/// untouched and its session dropped, so the shard is still usable.
#[cfg_attr(not(mlx), allow(dead_code))]
fn lock_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl LoadedShard {
    #[cfg(mlx)]
    pub fn mlx(shard: kwaai_inference::mlx_shard::MlxTransformerShard) -> Self {
        Self::Mlx {
            blocks: (shard.start_block, shard.end_block),
            is_first: shard.is_first(),
            is_last: shard.is_last(),
            sessions: shard.sessions(),
            shard: std::sync::Mutex::new(shard),
        }
    }
    pub fn blocks(&self) -> (usize, usize) {
        match self {
            Self::Candle(s) => (s.start_block, s.end_block),
            #[cfg(mlx)]
            Self::Mlx { blocks, .. } => *blocks,
            #[cfg(feature = "synthetic")]
            Self::Synthetic(s) => s.blocks(),
        }
    }
    pub fn is_first(&self) -> bool {
        match self {
            Self::Candle(s) => s.is_first(),
            #[cfg(mlx)]
            Self::Mlx { is_first, .. } => *is_first,
            #[cfg(feature = "synthetic")]
            Self::Synthetic(s) => s.is_first(),
        }
    }
    pub fn is_last(&self) -> bool {
        match self {
            Self::Candle(s) => s.is_last(),
            #[cfg(mlx)]
            Self::Mlx { is_last, .. } => *is_last,
            #[cfg(feature = "synthetic")]
            Self::Synthetic(s) => s.is_last(),
        }
    }
    pub fn gc_sessions(&self) {
        match self {
            Self::Candle(s) => s.gc_sessions(),
            #[cfg(mlx)]
            Self::Mlx { sessions, .. } => sessions.gc(),
            #[cfg(feature = "synthetic")]
            Self::Synthetic(s) => s.gc_sessions(),
        }
    }
    /// `shard.kv_idle_secs` / `shard.kv_max_sessions` for this shard's sessions.
    pub fn set_kv_limits(&self, limits: kwaai_inference::kv::KvLimits) {
        match self {
            Self::Candle(s) => s.set_kv_limits(limits),
            #[cfg(mlx)]
            Self::Mlx { sessions, .. } => sessions.set_limits(limits),
            #[cfg(feature = "synthetic")]
            Self::Synthetic(s) => s.set_kv_limits(limits),
        }
    }
}

// ── Protocol constant ─────────────────────────────────────────────────────────

/// libp2p protocol string registered with the p2p daemon.
pub const INFERENCE_PROTO: &str = "/kwaai/inference/1.0.0";

// ── Wire types ────────────────────────────────────────────────────────────────

/// What kind of data the [`InferenceRequest`] payload carries.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PayloadType {
    /// Raw token IDs (first node only).  Each element is a `u32` LE.
    TokenIds,
    /// Floating-point hidden states.  Each element is an `f16` LE.
    HiddenStates,
}

/// What kind of data the [`InferenceResponse`] payload carries.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResponseType {
    /// Intermediate hidden states — pass to the next node.
    HiddenStates,
    /// Final logits from the last node — use for sampling.
    Logits,
    /// The next token, sampled by the last node because the request carried
    /// [`SamplingParams`]. `data` is one `u32-LE`, `shape` is `[1]`.
    TokenId,
}

/// How the last node should pick the next token. Same meaning as the client's own
/// sampling settings, so a token sampled on the last node is drawn from the same
/// distribution as one sampled on the client.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct SamplingParams {
    pub temperature: f32,
    pub top_k: u32,
    pub top_p: f32,
}

/// Sent by the coordinator to a block server.
#[derive(Debug, Serialize, Deserialize)]
pub struct InferenceRequest {
    /// Unique identifier for this inference session (links to KV-cache on each server).
    pub session_id: u64,
    /// Global sequence position of the first token in this call (0 for prefill).
    pub seq_pos: u32,
    /// Whether `data` contains token IDs or hidden states.
    pub payload_type: PayloadType,
    /// Tensor shape: `[seq_len]` for token IDs, `[1, seq_len, hidden_dim]` for hidden states.
    pub shape: Vec<u32>,
    /// Raw tensor bytes (u32-LE for token IDs, f16-LE for hidden states).
    pub data: Vec<u8>,
    /// Ask the last node to sample and return [`ResponseType::TokenId`] instead of
    /// logits. Ignored by every other node, and by servers that predate it: the
    /// request is named msgpack, and an unknown key is skipped on deserialise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<SamplingParams>,
    /// The state the client expects this session to hold; set only on the
    /// first step of a resumed turn. Absent, the bytes match older peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_kv: Option<kwaai_inference::kv::KvExpect>,
}

/// Sent by a block server back to the coordinator.
#[derive(Debug, Serialize, Deserialize)]
pub struct InferenceResponse {
    pub session_id: u64,
    /// Whether `data` contains hidden states or final logits.
    pub response_type: ResponseType,
    pub shape: Vec<u32>,
    /// Raw f16-LE tensor bytes.
    pub data: Vec<u8>,
    /// Set when the server encountered an error.
    pub error: Option<String>,
    /// The session's state after this step; older servers never send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv: Option<kwaai_inference::kv::KvState>,
}

// ── Tensor ↔ bytes helpers ────────────────────────────────────────────────────

/// Serialise a `Tensor` to raw `f16-LE` bytes.
pub fn tensor_to_f16_bytes(tensor: &Tensor) -> Result<(Vec<u32>, Vec<u8>)> {
    // Normalise to F16 on CPU for serialisation
    let t = tensor
        .to_dtype(DType::F16)
        .context("to_dtype F16")?
        .flatten_all()
        .context("flatten")?;

    let f16_vec: Vec<half::f16> = t.to_vec1().context("to_vec1 f16")?;
    let shape: Vec<u32> = tensor.dims().iter().map(|&d| d as u32).collect();

    // SAFETY: f16 is repr(transparent) over u16; we transmute to raw bytes
    let bytes: Vec<u8> = f16_vec.iter().flat_map(|v| v.to_le_bytes()).collect();

    Ok((shape, bytes))
}

/// Deserialise `f16-LE` bytes back to a `Tensor` on the given device.
pub fn f16_bytes_to_tensor(bytes: &[u8], shape: &[u32], device: &Device) -> Result<Tensor> {
    if !bytes.len().is_multiple_of(2) {
        bail!(
            "f16 byte buffer length {} is not a multiple of 2",
            bytes.len()
        );
    }
    let f16_vec: Vec<half::f16> = bytes
        .chunks_exact(2)
        .map(|c| half::f16::from_le_bytes([c[0], c[1]]))
        .collect();
    let shape_usize: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
    // `Tensor::from_vec` does not check this: a short buffer would back an oversized tensor.
    let n = shape_usize
        .iter()
        .try_fold(1usize, |n, &d| n.checked_mul(d))
        .with_context(|| format!("shape {shape:?} overflows usize"))?;
    if n != f16_vec.len() {
        bail!(
            "shape {shape:?} needs {n} f16 elements, got {}",
            f16_vec.len()
        );
    }
    Tensor::from_vec(f16_vec, shape_usize.as_slice(), device).context("Tensor::from_vec f16")
}

/// Same wire format as [`tensor_to_f16_bytes`], for an MLX array.
#[cfg(mlx)]
pub fn array_to_f16_bytes(a: &kwaai_inference::mlx_rs::Array) -> Result<(Vec<u32>, Vec<u8>)> {
    use kwaai_inference::mlx_rs::Dtype;
    let a = a
        .as_dtype(Dtype::Float16)
        .map_err(|e| anyhow::anyhow!("as_dtype F16: {e}"))?;
    a.eval().map_err(|e| anyhow::anyhow!("eval: {e}"))?;
    let shape: Vec<u32> = a.shape().iter().map(|&d| d as u32).collect();
    let bytes: Vec<u8> = a
        .as_slice::<half::f16>()
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    Ok((shape, bytes))
}

/// Same wire format as [`f16_bytes_to_tensor`], into an MLX array.
#[cfg(mlx)]
pub fn f16_bytes_to_array(bytes: &[u8], shape: &[u32]) -> Result<kwaai_inference::mlx_rs::Array> {
    if !bytes.len().is_multiple_of(2) {
        bail!(
            "f16 byte buffer length {} is not a multiple of 2",
            bytes.len()
        );
    }
    let f16_vec: Vec<half::f16> = bytes
        .chunks_exact(2)
        .map(|c| half::f16::from_le_bytes([c[0], c[1]]))
        .collect();
    // `Array::from_slice` asserts on a length/shape mismatch; fail like the candle twin instead.
    let shape: Vec<i32> = shape
        .iter()
        .map(|&d| i32::try_from(d).with_context(|| format!("dim {d} exceeds i32")))
        .collect::<Result<_>>()?;
    let n = shape
        .iter()
        .try_fold(1usize, |n, &d| n.checked_mul(d as usize))
        .with_context(|| format!("shape {shape:?} overflows usize"))?;
    if n != f16_vec.len() {
        bail!(
            "shape {shape:?} needs {n} f16 elements, got {}",
            f16_vec.len()
        );
    }
    Ok(kwaai_inference::mlx_rs::Array::from_slice(&f16_vec, &shape))
}

/// The last row of a logits payload (`[1, seq_len, vocab]`, `[1, 1, vocab]` or
/// `[vocab]`), as a CPU tensor ready for [`crate::shard_cmd::sample_token`].
pub fn last_logits_row(data: &[u8], shape: &[u32]) -> Result<Tensor> {
    use candle_core::IndexOp as _;
    let t = f16_bytes_to_tensor(data, shape, &Device::Cpu).context("decode logits")?;
    if shape.len() == 3 && shape[1] > 1 {
        Ok(t.i((0, shape[1] as usize - 1, ..))?)
    } else {
        Ok(t.flatten_all()?)
    }
}

/// The next token from the last hop's reply: the token the last node sampled, or,
/// when it returned logits (it predates [`SamplingParams`], or none were sent),
/// a token sampled here from them with the same settings.
pub fn next_token(resp: &InferenceResponse, params: SamplingParams) -> Result<u32> {
    match resp.response_type {
        ResponseType::TokenId => match bytes_to_token_ids(&resp.data)?.as_slice() {
            [id] => Ok(*id),
            ids => bail!("TokenId reply carries {} ids, expected 1", ids.len()),
        },
        ResponseType::Logits => {
            let row = last_logits_row(&resp.data, &resp.shape)?;
            Ok(crate::shard_cmd::sample_token(
                &row,
                params.temperature,
                params.top_k as usize,
                params.top_p,
            )? as u32)
        }
        ResponseType::HiddenStates => {
            bail!("the chain ended on hidden states, not logits — the last hop has no lm_head")
        }
    }
}

/// Serialise token IDs to raw `u32-LE` bytes.
pub fn token_ids_to_bytes(ids: &[u32]) -> (Vec<u32>, Vec<u8>) {
    let shape = vec![ids.len() as u32];
    let bytes = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
    (shape, bytes)
}

/// Deserialise `u32-LE` bytes to a token ID slice.
pub fn bytes_to_token_ids(bytes: &[u8]) -> Result<Vec<u32>> {
    if !bytes.len().is_multiple_of(4) {
        bail!(
            "token_id byte buffer length {} is not a multiple of 4",
            bytes.len()
        );
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

// ── Client ────────────────────────────────────────────────────────────────────

/// Call a block server's inference handler and return the decoded response.
///
/// `peer_id_bytes` should be obtained via `peer.to_bytes()` from a `libp2p::PeerId`.
/// Transient stream errors ("stream reset", "early eof", "connection closed") are
/// retried up to 2 times with 200 ms / 400 ms back-off before returning failure.
pub async fn call_block_forward(
    client: &P2PClient,
    peer_id: &PeerId,
    request: &InferenceRequest,
) -> Result<InferenceResponse> {
    let peer_bytes = peer_id.to_bytes();
    let req_bytes = rmp_serde::to_vec_named(request).context("serialise InferenceRequest")?;

    debug!(
        session = request.session_id,
        seq_pos = request.seq_pos,
        "Calling inference on peer {}",
        peer_id
    );

    const MAX_RETRIES: usize = 2;
    let mut last_err = anyhow::anyhow!("no attempts made");

    for attempt in 0..=MAX_RETRIES {
        if attempt > 0 {
            let delay_ms = 200u64 * attempt as u64;
            debug!(
                "Retrying inference call to {} after {}ms (attempt {})",
                peer_id,
                delay_ms,
                attempt + 1
            );
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }

        let resp_bytes = match client
            .call_unary_handler(&peer_bytes, INFERENCE_PROTO, &req_bytes)
            .await
        {
            Ok(b) => b,
            Err(e) => {
                let e_str = format!("{e:#}");
                let is_transient = e_str.contains("stream reset")
                    || e_str.contains("early eof")
                    || e_str.contains("connection closed")
                    || e_str.contains("Response channel closed");
                last_err = anyhow::anyhow!("{e:#}").context("call_unary_handler");
                if is_transient && attempt < MAX_RETRIES {
                    warn!(
                        "Transient error calling peer {} (will retry): {}",
                        peer_id, e_str
                    );
                    continue;
                }
                return Err(last_err);
            }
        };

        let response: InferenceResponse =
            rmp_serde::from_slice(&resp_bytes).context("deserialise InferenceResponse")?;

        if let Some(ref err) = response.error {
            bail!("Remote inference error: {err}");
        }

        return Ok(response);
    }

    Err(last_err)
}

// ── Server handler factory ────────────────────────────────────────────────────

/// Build a unary handler function suitable for
/// [`P2PClient::add_unary_handler`] that dispatches incoming activation
/// tensors through the local shard.
///
/// Accepts a [`ShardCell`] instead of a bare `Arc<TransformerShard>`.
/// When the cell is `None` (model still loading) the handler immediately
/// returns a "node warming up" error response — the coordinator can retry
/// after a short back-off.
///
/// The returned closure is `'static + Send + Sync` so it can be registered
/// with the p2p daemon.
#[allow(clippy::type_complexity)]
pub fn make_block_rpc_handler(
    shard: ShardCell,
    device: Device,
) -> impl Fn(
    Vec<u8>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = kwaai_p2p_daemon::error::Result<Vec<u8>>> + Send>,
> + Send
       + Sync
       + 'static {
    move |data: Vec<u8>| {
        let shard = shard.clone();
        let device = device.clone();
        Box::pin(async move {
            // Read the shard cell and clone the Arc (drops the read lock immediately).
            let shard_arc: Option<Arc<LoadedShard>> = {
                let guard = shard.read().await;
                guard.as_ref().cloned()
            };

            match shard_arc {
                None => {
                    // Model not yet loaded — return a structured error so the coordinator
                    // can back-off and retry rather than treating this as a fatal failure.
                    let resp = InferenceResponse {
                        session_id: 0,
                        response_type: ResponseType::HiddenStates,
                        shape: vec![],
                        data: vec![],
                        error: Some("node warming up — model loading in background".to_string()),
                        kv: None,
                    };
                    rmp_serde::to_vec_named(&resp).map_err(|e| {
                        kwaai_p2p_daemon::error::Error::Protocol(format!(
                            "Failed to serialise warming-up response: {e}"
                        ))
                    })
                }
                Some(s) => match handle_inference_request(s, device, data).await {
                    Ok(resp) => rmp_serde::to_vec_named(&resp).map_err(|e| {
                        kwaai_p2p_daemon::error::Error::Protocol(format!(
                            "Failed to serialise response: {e}"
                        ))
                    }),
                    Err(e) => {
                        error!("Inference request failed: {e:#}");
                        let resp = InferenceResponse {
                            session_id: 0,
                            response_type: ResponseType::HiddenStates,
                            shape: vec![],
                            data: vec![],
                            error: Some(e.to_string()),
                            kv: None,
                        };
                        rmp_serde::to_vec_named(&resp).map_err(|e| {
                            kwaai_p2p_daemon::error::Error::Protocol(format!(
                                "Failed to serialise error response: {e}"
                            ))
                        })
                    }
                },
            }
        })
    }
}

/// Process one incoming inference request against the local shard.
///
/// The synchronous forward pass is moved to [`tokio::task::spawn_blocking`] so the
/// tokio worker thread is not blocked for the duration of compute — this lets other
/// async tasks (announcements, spinner updates, etc.) make progress while the GPU/CPU
/// is crunching.
pub async fn handle_inference_request(
    shard: Arc<LoadedShard>,
    device: Device,
    raw: Vec<u8>,
) -> Result<InferenceResponse> {
    let req: InferenceRequest =
        rmp_serde::from_slice(&raw).context("deserialise InferenceRequest")?;
    run_inference_request(shard, device, req).await
}

/// [`handle_inference_request`] for a request already decoded.
pub async fn run_inference_request(
    shard: Arc<LoadedShard>,
    device: Device,
    req: InferenceRequest,
) -> Result<InferenceResponse> {
    let session_id = req.session_id;
    let sample = req.sample;
    let seq_pos = req.seq_pos as usize;
    let is_first = shard.is_first();
    let is_last = shard.is_last();
    let (start_blk, end_blk) = shard.blocks();

    debug!(
        session = session_id,
        seq_pos, is_first, is_last, "Handling inference request"
    );

    // Run the synchronous forward pass on the blocking thread pool so the
    // tokio runtime stays responsive to other tasks during compute.
    let (shape, data, response_type, kv) = tokio::task::spawn_blocking(
        move || -> Result<(Vec<u32>, Vec<u8>, ResponseType, KvState)> {
            let fwd_start = std::time::Instant::now();
            if req.payload_type == PayloadType::TokenIds && !is_first {
                bail!(
                    "Received TokenIds payload but this shard starts at block {} (not 0)",
                    start_blk
                );
            }
            let result = match &*shard {
                LoadedShard::Candle(s) => {
                    let step = KvStep::new(req.expect_kv, &req.data);
                    let ((out, kv), is_logits) = match req.payload_type {
                        PayloadType::TokenIds => {
                            let ids = bytes_to_token_ids(&req.data).context("decode token IDs")?;
                            if is_last {
                                (s.forward_full_kv(session_id, &ids, seq_pos, &step)?, true)
                            } else {
                                (s.forward_first(session_id, &ids, seq_pos, &step)?, false)
                            }
                        }
                        PayloadType::HiddenStates => {
                            let hidden = f16_bytes_to_tensor(&req.data, &req.shape, &device)
                                .context("decode hidden states")?;
                            if is_last {
                                (s.forward_last(session_id, hidden, seq_pos, &step)?, true)
                            } else {
                                (s.forward_middle(session_id, hidden, seq_pos, &step)?, false)
                            }
                        }
                    };
                    let (shape, data) =
                        tensor_to_f16_bytes(&out).context("serialise output tensor")?;
                    (shape, data, is_logits, kv)
                }
                #[cfg(mlx)]
                LoadedShard::Mlx { shard: m, .. } => {
                    let step = KvStep::new(req.expect_kv, &req.data);
                    let mut m = lock_recover(m);
                    let ((out, kv), is_logits) = match req.payload_type {
                        PayloadType::TokenIds => {
                            let ids = bytes_to_token_ids(&req.data).context("decode token IDs")?;
                            if is_last {
                                (m.forward_full(session_id, &ids, seq_pos, &step)?, true)
                            } else {
                                (m.forward_first(session_id, &ids, seq_pos, &step)?, false)
                            }
                        }
                        PayloadType::HiddenStates => {
                            let hidden = f16_bytes_to_array(&req.data, &req.shape)
                                .context("decode hidden states")?;
                            if is_last {
                                (m.forward_last(session_id, hidden, seq_pos, &step)?, true)
                            } else {
                                (m.forward_middle(session_id, hidden, seq_pos, &step)?, false)
                            }
                        }
                    };
                    let (shape, data) =
                        array_to_f16_bytes(&out).context("serialise output array")?;
                    (shape, data, is_logits, kv)
                }
                #[cfg(feature = "synthetic")]
                LoadedShard::Synthetic(s) => s.forward(&req)?,
            };
            let (shape, data, is_logits, kv) = result;
            // A synthetic final payload is a packet for the originator to verify, not logits.
            #[cfg(feature = "synthetic")]
            let sample = sample.filter(|_| !matches!(&*shard, LoadedShard::Synthetic(_)));
            let (shape, data, response_type) = finish_reply(shape, data, is_logits, sample)?;
            let fwd_ms = fwd_start.elapsed().as_secs_f64() * 1000.0;
            info!(
                fwd_ms = format!("{fwd_ms:.1}"),
                payload = format!("{:?}", req.payload_type),
                blocks = format!("[{start_blk}..{end_blk})"),
                reply = format!("{response_type:?}"),
                "hop timing"
            );
            Ok((shape, data, response_type, kv))
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("forward pass panicked: {e}"))??;

    Ok(InferenceResponse {
        session_id,
        response_type,
        shape,
        data,
        error: None,
        kv: Some(kv),
    })
}

/// Turn a forward pass's output into the reply payload. Hidden states pass
/// through. Logits are sampled here when the request asked for it, so the reply is
/// one token rather than the whole vocabulary; decoding the f16 bytes back is a
/// local copy of a few hundred KB, far cheaper than sending them.
fn finish_reply(
    shape: Vec<u32>,
    data: Vec<u8>,
    is_logits: bool,
    sample: Option<SamplingParams>,
) -> Result<(Vec<u32>, Vec<u8>, ResponseType)> {
    match (is_logits, sample) {
        (false, _) => Ok((shape, data, ResponseType::HiddenStates)),
        (true, None) => Ok((shape, data, ResponseType::Logits)),
        (true, Some(p)) => {
            let row = last_logits_row(&data, &shape)?;
            let id = crate::shard_cmd::sample_token(&row, p.temperature, p.top_k as usize, p.top_p)?
                as u32;
            let (shape, data) = token_ids_to_bytes(&[id]);
            Ok((shape, data, ResponseType::TokenId))
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_ids_round_trip() {
        let ids = vec![1u32, 42, 999, 32000];
        let (shape, bytes) = token_ids_to_bytes(&ids);
        assert_eq!(shape, vec![4]);
        let decoded = bytes_to_token_ids(&bytes).unwrap();
        assert_eq!(decoded, ids);
    }

    #[test]
    fn f16_bytes_round_trip() {
        use candle_core::{DType, Device, Tensor};
        let device = Device::Cpu;
        let data = vec![1.0f32, 2.0, 3.0, 4.0];
        let tensor = Tensor::from_vec(data.clone(), (1usize, 1usize, 4usize), &device)
            .unwrap()
            .to_dtype(DType::F16)
            .unwrap();
        let (shape, bytes) = tensor_to_f16_bytes(&tensor).unwrap();
        let recovered = f16_bytes_to_tensor(&bytes, &shape, &device).unwrap();
        assert_eq!(recovered.dims(), tensor.dims());
        // Check values approximately (f16 has limited precision)
        let vals: Vec<half::f16> = recovered.flatten_all().unwrap().to_vec1().unwrap();
        for (orig, got) in data.iter().zip(vals.iter()) {
            assert!((orig - got.to_f32()).abs() < 0.01);
        }
    }

    #[test]
    fn inference_request_msgpack_round_trip() {
        let req = InferenceRequest {
            session_id: 12345,
            seq_pos: 7,
            payload_type: PayloadType::HiddenStates,
            shape: vec![1, 1, 4096],
            data: vec![0u8; 8192],
            sample: None,
            expect_kv: None,
        };
        let bytes = rmp_serde::to_vec_named(&req).unwrap();
        let decoded: InferenceRequest = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(decoded.session_id, req.session_id);
        assert_eq!(decoded.seq_pos, req.seq_pos);
        assert_eq!(decoded.shape, req.shape);
        assert_eq!(decoded.payload_type, req.payload_type);
    }

    #[test]
    fn inference_response_msgpack_round_trip() {
        let resp = InferenceResponse {
            session_id: 99,
            response_type: ResponseType::Logits,
            shape: vec![1, 32000],
            data: vec![0u8; 64000],
            error: None,
            kv: None,
        };
        let bytes = rmp_serde::to_vec_named(&resp).unwrap();
        let decoded: InferenceResponse = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(decoded.session_id, resp.session_id);
        assert_eq!(decoded.response_type, resp.response_type);
        assert_eq!(decoded.shape, resp.shape);
        assert_eq!(decoded.data.len(), resp.data.len());
        assert!(decoded.error.is_none());
    }

    #[test]
    fn inference_response_error_field_survives_roundtrip() {
        let resp = InferenceResponse {
            session_id: 1,
            response_type: ResponseType::HiddenStates,
            shape: vec![],
            data: vec![],
            error: Some("session expired".to_string()),
            kv: None,
        };
        let bytes = rmp_serde::to_vec_named(&resp).unwrap();
        let decoded: InferenceResponse = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(decoded.error.as_deref(), Some("session expired"));
    }

    #[test]
    fn token_ids_round_trip_empty() {
        let ids: Vec<u32> = vec![];
        let (shape, bytes) = token_ids_to_bytes(&ids);
        assert_eq!(shape, vec![0]);
        let decoded = bytes_to_token_ids(&bytes).unwrap();
        assert!(decoded.is_empty());
    }

    #[test]
    fn token_ids_round_trip_single() {
        let ids = vec![0u32];
        let (shape, bytes) = token_ids_to_bytes(&ids);
        assert_eq!(shape, vec![1]);
        let decoded = bytes_to_token_ids(&bytes).unwrap();
        assert_eq!(decoded, ids);
    }

    #[test]
    fn payload_type_serialization() {
        let variants = [PayloadType::TokenIds, PayloadType::HiddenStates];
        for v in &variants {
            let bytes = rmp_serde::to_vec_named(v).unwrap();
            let decoded: PayloadType = rmp_serde::from_slice(&bytes).unwrap();
            assert_eq!(&decoded, v);
        }
    }

    #[test]
    fn response_type_serialization() {
        let variants = [
            ResponseType::HiddenStates,
            ResponseType::Logits,
            ResponseType::TokenId,
        ];
        for v in &variants {
            let bytes = rmp_serde::to_vec_named(v).unwrap();
            let decoded: ResponseType = rmp_serde::from_slice(&bytes).unwrap();
            assert_eq!(&decoded, v);
        }
    }

    #[test]
    fn f16_bytes_shape_mismatch_errs() {
        let bytes = vec![0u8; 8]; // four f16
        assert!(f16_bytes_to_tensor(&bytes, &[1, 5], &Device::Cpu).is_err());
        assert!(f16_bytes_to_tensor(&bytes, &[2, 2], &Device::Cpu).is_ok());
        // 2^64 elements: an unchecked product wraps to 0 and matches no bytes.
        assert!(f16_bytes_to_tensor(&[], &[1 << 16; 4], &Device::Cpu).is_err());
    }

    #[cfg(mlx)]
    #[test]
    fn f16_bytes_to_array_shape_mismatch_errs() {
        let bytes = vec![0u8; 8]; // four f16
        assert!(f16_bytes_to_array(&bytes, &[1, 5]).is_err());
        assert!(f16_bytes_to_array(&bytes, &[u32::MAX]).is_err());
        assert!(f16_bytes_to_array(&bytes, &[7]).is_err());
        assert!(f16_bytes_to_array(&[], &[1 << 16; 4]).is_err());
        assert_eq!(
            f16_bytes_to_array(&bytes, &[2, 2]).unwrap().shape(),
            &[2, 2]
        );
    }

    #[test]
    fn lock_recover_survives_poison() {
        let m = std::sync::Arc::new(std::sync::Mutex::new(1u32));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(m.is_poisoned());
        *lock_recover(&m) += 1;
        assert_eq!(*lock_recover(&m), 2);
    }

    /// `InferenceRequest` as it was before `sample` existed: what a node that
    /// has not been upgraded deserialises into.
    #[derive(Debug, Serialize, Deserialize)]
    struct RequestBeforeSample {
        session_id: u64,
        seq_pos: u32,
        payload_type: PayloadType,
        shape: Vec<u32>,
        data: Vec<u8>,
    }

    const GREEDY: SamplingParams = SamplingParams {
        temperature: 1.0,
        top_k: 0,
        top_p: 1.0,
    };

    /// f16 logits `[1, rows, vocab]` whose last row peaks at `peak`, and every
    /// earlier row at 0 — so reading the wrong row gives the wrong token.
    fn logits_bytes(rows: usize, vocab: usize, peak: usize) -> (Vec<u32>, Vec<u8>) {
        let mut v = vec![0f32; rows * vocab];
        for r in 0..rows {
            v[r * vocab] = 5.0;
        }
        v[(rows - 1) * vocab] = 0.0;
        v[(rows - 1) * vocab + peak] = 9.0;
        let t = Tensor::from_vec(v, (1, rows, vocab), &Device::Cpu).unwrap();
        tensor_to_f16_bytes(&t).unwrap()
    }

    #[test]
    fn a_node_without_sample_still_reads_a_request_that_carries_it() {
        let req = InferenceRequest {
            session_id: 7,
            seq_pos: 3,
            payload_type: PayloadType::HiddenStates,
            shape: vec![1, 1, 2],
            data: vec![0u8; 4],
            sample: Some(GREEDY),
            expect_kv: None,
        };
        let bytes = rmp_serde::to_vec_named(&req).unwrap();
        let old: RequestBeforeSample = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!((old.session_id, old.seq_pos), (7, 3));
        assert_eq!(old.data.len(), 4);
    }

    #[test]
    fn a_request_without_sample_is_byte_identical_to_the_old_format() {
        let req = InferenceRequest {
            session_id: 7,
            seq_pos: 3,
            payload_type: PayloadType::TokenIds,
            shape: vec![1],
            data: vec![1, 0, 0, 0],
            sample: None,
            expect_kv: None,
        };
        let old = RequestBeforeSample {
            session_id: 7,
            seq_pos: 3,
            payload_type: PayloadType::TokenIds,
            shape: vec![1],
            data: vec![1, 0, 0, 0],
        };
        let new_bytes = rmp_serde::to_vec_named(&req).unwrap();
        assert_eq!(new_bytes, rmp_serde::to_vec_named(&old).unwrap());
        // And the old format reads back as "no sampling requested".
        let back: InferenceRequest = rmp_serde::from_slice(&new_bytes).unwrap();
        assert!(back.sample.is_none());
    }

    #[test]
    fn sample_params_survive_the_wire() {
        let p = SamplingParams {
            temperature: 0.7,
            top_k: 40,
            top_p: 0.9,
        };
        let req = InferenceRequest {
            session_id: 1,
            seq_pos: 0,
            payload_type: PayloadType::TokenIds,
            shape: vec![1],
            data: vec![0; 4],
            sample: Some(p),
            expect_kv: None,
        };
        let back: InferenceRequest =
            rmp_serde::from_slice(&rmp_serde::to_vec_named(&req).unwrap()).unwrap();
        assert_eq!(back.sample, Some(p));
    }

    #[test]
    fn finish_reply_samples_the_last_row_when_asked() {
        // Prefill reply with several rows: the token must come from the last.
        let (shape, data) = logits_bytes(3, 16, 11);
        let (s, d, ty) = finish_reply(shape, data, true, Some(GREEDY)).unwrap();
        assert_eq!(ty, ResponseType::TokenId);
        assert_eq!(s, vec![1]);
        assert_eq!(bytes_to_token_ids(&d).unwrap(), vec![11]);
    }

    #[test]
    fn finish_reply_returns_logits_when_not_asked() {
        let (shape, data) = logits_bytes(1, 16, 4);
        let n = data.len();
        let (s, d, ty) = finish_reply(shape.clone(), data, true, None).unwrap();
        assert_eq!((ty, s, d.len()), (ResponseType::Logits, shape, n));
    }

    #[test]
    fn finish_reply_passes_hidden_states_through_even_when_asked_to_sample() {
        // A middle node sees the same `sample` field; it must not touch its output.
        let (shape, data) = logits_bytes(1, 16, 4);
        let (s, d, ty) = finish_reply(shape.clone(), data.clone(), false, Some(GREEDY)).unwrap();
        assert_eq!((ty, s, d), (ResponseType::HiddenStates, shape, data));
    }

    fn reply(response_type: ResponseType, shape: Vec<u32>, data: Vec<u8>) -> InferenceResponse {
        InferenceResponse {
            session_id: 1,
            response_type,
            shape,
            data,
            error: None,
            kv: None,
        }
    }

    #[test]
    fn next_token_reads_a_sampled_token() {
        let (shape, data) = token_ids_to_bytes(&[42]);
        let r = reply(ResponseType::TokenId, shape, data);
        assert_eq!(next_token(&r, GREEDY).unwrap(), 42);
    }

    #[test]
    fn next_token_samples_logits_from_an_older_last_node() {
        let (shape, data) = logits_bytes(2, 16, 9);
        let r = reply(ResponseType::Logits, shape, data);
        assert_eq!(next_token(&r, GREEDY).unwrap(), 9);
    }

    #[test]
    fn last_node_and_client_sampling_agree() {
        // The same greedy settings give the same token wherever they run.
        let (shape, data) = logits_bytes(1, 32, 17);
        let local = next_token(
            &reply(ResponseType::Logits, shape.clone(), data.clone()),
            GREEDY,
        )
        .unwrap();
        let (s, d, ty) = finish_reply(shape, data, true, Some(GREEDY)).unwrap();
        assert_eq!(next_token(&reply(ty, s, d), GREEDY).unwrap(), local);
    }

    #[test]
    fn next_token_rejects_a_malformed_or_unfinished_reply() {
        let (shape, data) = token_ids_to_bytes(&[1, 2]);
        assert!(next_token(&reply(ResponseType::TokenId, shape, data), GREEDY).is_err());
        assert!(next_token(&reply(ResponseType::TokenId, vec![0], vec![]), GREEDY).is_err());
        let (shape, data) = logits_bytes(1, 16, 4);
        assert!(next_token(&reply(ResponseType::HiddenStates, shape, data), GREEDY).is_err());
    }

    #[cfg(feature = "synthetic")]
    #[tokio::test]
    async fn a_synthetic_last_node_returns_its_packet_even_when_asked_to_sample() {
        use crate::synthetic::{Packet, SyntheticConfig, SyntheticShard};
        let whole = SyntheticShard::new(vec![0; 4], 0, 32, SyntheticConfig::default());
        let (shape, data) = token_ids_to_bytes(&[1, 2, 3]);
        let req = InferenceRequest {
            session_id: 7,
            seq_pos: 0,
            payload_type: PayloadType::TokenIds,
            shape,
            data,
            sample: Some(GREEDY),
            expect_kv: None,
        };
        let raw = rmp_serde::to_vec_named(&req).unwrap();
        let shard = Arc::new(LoadedShard::Synthetic(whole));
        let resp = handle_inference_request(shard, Device::Cpu, raw)
            .await
            .unwrap();
        assert_eq!(resp.response_type, ResponseType::Logits);
        Packet::decode(&resp.data).unwrap();
    }

    #[cfg(feature = "synthetic")]
    #[tokio::test]
    async fn a_reply_carries_the_session_state_and_a_refusal_names_its_kind() {
        use crate::synthetic::{SyntheticConfig, SyntheticShard};
        use kwaai_inference::kv::{KvExpect, KV_MISMATCH, KV_MISS};
        let shard = Arc::new(LoadedShard::Synthetic(SyntheticShard::new(
            vec![0; 4],
            0,
            32,
            SyntheticConfig::default(),
        )));
        let req = |seq_pos, expect_kv| {
            let (shape, data) = token_ids_to_bytes(&[1, 2, 3]);
            InferenceRequest {
                session_id: 7,
                seq_pos,
                payload_type: PayloadType::TokenIds,
                shape,
                data,
                sample: None,
                expect_kv,
            }
        };
        let run = |r| run_inference_request(shard.clone(), Device::Cpu, r);
        // What the handler puts in `InferenceResponse.error`.
        let refusal = |e: anyhow::Error| e.to_string();

        let kv = run(req(0, None)).await.unwrap().kv.unwrap();
        assert_eq!((kv.len, kv.expires_in_s), (3, 600));
        let held = KvExpect {
            len: 3,
            digest: kv.digest,
        };
        let mut wrong = held;
        wrong.digest[0] ^= 1;
        let err = refusal(run(req(3, Some(wrong))).await.unwrap_err());
        assert!(err.contains(KV_MISMATCH), "{err}");
        let next = run(req(3, Some(held))).await.unwrap().kv.unwrap();
        assert_eq!(next.len, 6);

        let mut other = req(5, None);
        other.session_id = 8;
        let err = refusal(run(other).await.unwrap_err());
        assert!(err.contains(KV_MISS), "{err}");
    }

    #[test]
    fn a_response_without_kv_is_byte_identical_to_the_old_format() {
        #[derive(Serialize)]
        struct ResponseBeforeKv {
            session_id: u64,
            response_type: ResponseType,
            shape: Vec<u32>,
            data: Vec<u8>,
            error: Option<String>,
        }
        let new = reply(ResponseType::TokenId, vec![1], vec![4, 0, 0, 0]);
        let old = ResponseBeforeKv {
            session_id: new.session_id,
            response_type: new.response_type,
            shape: new.shape.clone(),
            data: new.data.clone(),
            error: None,
        };
        assert_eq!(
            rmp_serde::to_vec_named(&new).unwrap(),
            rmp_serde::to_vec_named(&old).unwrap()
        );
        let mut with = new;
        with.kv = Some(kwaai_inference::kv::KvState {
            len: 9,
            digest: [3; 32],
            expires_in_s: 600,
        });
        let back: InferenceResponse =
            rmp_serde::from_slice(&rmp_serde::to_vec_named(&with).unwrap()).unwrap();
        assert_eq!(back.kv, with.kv);
    }

    #[test]
    fn f16_bytes_large_tensor() {
        use candle_core::{DType, Device, Tensor};
        let device = Device::Cpu;
        // Simulate a hidden state: [1, 1, 4096]
        let data: Vec<f32> = (0..4096).map(|i| (i as f32) * 0.001).collect();
        let tensor = Tensor::from_vec(data.clone(), (1usize, 1usize, 4096usize), &device)
            .unwrap()
            .to_dtype(DType::F16)
            .unwrap();
        let (shape, bytes) = tensor_to_f16_bytes(&tensor).unwrap();
        assert_eq!(shape, vec![1, 1, 4096]);
        assert_eq!(bytes.len(), 4096 * 2); // 2 bytes per f16
        let recovered = f16_bytes_to_tensor(&bytes, &shape, &device).unwrap();
        assert_eq!(recovered.dims(), &[1, 1, 4096]);
    }
}
