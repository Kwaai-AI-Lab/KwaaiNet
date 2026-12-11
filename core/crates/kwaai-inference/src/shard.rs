//! Distributed block sharding — Petals-style inter-node transformer inference.
//!
//! A [`TransformerShard`] holds a contiguous range of transformer blocks from a
//! SafeTensors transformer model.  Three forward modes cover the roles a node can play:
//!
//! * **First node** (`start_block == 0`): embeds token IDs, runs its blocks, returns
//!   hidden states `[1, seq_len, hidden_dim]`.
//! * **Middle node**: receives hidden states, runs its block slice, returns hidden states.
//! * **Last node** (`end_block == num_total_blocks`): receives hidden states, runs its
//!   blocks, applies the final RMSNorm + LM head, returns logits `[1, 1, vocab_size]`.
//!
//! KV-cache is managed per session (`session_id: u64`).  Sessions expire after
//! [`KvLimits::idle_secs`] of inactivity; call [`TransformerShard::gc_sessions`] periodically.

use crate::{
    error::{InferenceError, InferenceResult},
    kv::{plan_step, KvLedger, KvLimits, KvPlan, KvSession, KvState, KvStep, KvTable},
    tokenizer::BpeTokenizer,
};
use candle_core::{DType, Device, Tensor};
#[cfg(feature = "flash-attn")]
use candle_flash_attn;
use candle_nn::{Module, VarBuilder};
use std::{path::Path, sync::Mutex, time::Instant};
use tracing::{debug, info};

// ── Model hyperparameters ─────────────────────────────────────────────────────

/// Hyperparameters shared across all components of the shard.
#[derive(Debug, Clone)]
pub struct ShardConfig {
    pub num_total_blocks: usize,
    pub hidden_dim: usize,
    pub num_heads: usize,
    pub num_kv_heads: usize,
    /// Width of one attention head. `config.json`'s `head_dim` when it has one,
    /// else `hidden_dim / num_heads` — see [`config_head_dim`].
    pub head_dim: usize,
    pub intermediate_dim: usize,
    pub vocab_size: usize,
    pub rope_theta: f64,
    pub max_seq_len: usize,
    pub rms_norm_eps: f64,
    pub dtype: DType,
}

/// Width of one attention head, from a HuggingFace `config.json`.
///
/// Llama configs leave `head_dim` out, and it is `hidden_size /
/// num_attention_heads`. Mistral Nemo and Mistral Small 3 state it: 128, with
/// `hidden_size` 5120 and 32 heads, so the quotient (160) is wrong and `q_proj`
/// is `[4096, 5120]`, not square. An absent or null `head_dim` falls back to
/// the quotient.
pub fn config_head_dim(config_json: &str, hidden: usize, heads: usize) -> InferenceResult<usize> {
    #[derive(serde::Deserialize)]
    struct HeadDim {
        #[serde(default)]
        head_dim: Option<usize>,
    }
    // Read through hf_flat_config: on a Gemma `head_dim` lives in text_config,
    // so a top-level read saw nothing and fell back to hidden/heads — 192
    // where the weights were built for 256, and q_proj refused to load.
    let flat = crate::hf_flat_config(config_json)
        .map_err(|e| InferenceError::ModelLoadError(format!("Cannot parse config.json: {e}")))?;
    let parsed: HeadDim = serde_json::from_value(flat)
        .map_err(|e| InferenceError::ModelLoadError(format!("Cannot parse config.json: {e}")))?;
    Ok(parsed.head_dim.unwrap_or(hidden / heads))
}

/// Whether the LM head is tied to the embedding weights.
///
/// Gemma ties them and ships no `lm_head` tensor, so the last node in a chain
/// cannot look one up — it has to reuse the embedding. The flag may sit at the
/// top level or inside `text_config` (Gemma-4 nests), so both are checked.
pub fn ties_word_embeddings(config_json: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Tie {
        #[serde(default)]
        tie_word_embeddings: Option<bool>,
        #[serde(default)]
        text_config: Option<Box<Tie>>,
    }
    serde_json::from_str::<Tie>(config_json)
        .ok()
        .and_then(|t| {
            t.tie_word_embeddings
                .or_else(|| t.text_config.as_deref().and_then(|x| x.tie_word_embeddings))
        })
        .unwrap_or(false)
}

impl ShardConfig {
    /// Width of the concatenated query heads: `q_proj`'s output and `o_proj`'s
    /// input. Equal to `hidden_dim` only when `head_dim` is the quotient.
    pub fn q_dim(&self) -> usize {
        self.num_heads * self.head_dim
    }

    /// Number of query heads per KV head (GQA repeat factor).
    pub fn n_rep(&self) -> usize {
        self.num_heads / self.num_kv_heads
    }
}

// ── Precomputed RoPE tables ───────────────────────────────────────────────────

pub(crate) struct RopeCache {
    cos: Tensor, // [max_seq_len, head_dim/2]
    sin: Tensor, // [max_seq_len, head_dim/2]
}

impl RopeCache {
    fn new(cfg: &ShardConfig, device: &Device) -> InferenceResult<Self> {
        let half = cfg.head_dim / 2;
        let max = cfg.max_seq_len;
        let theta = cfg.rope_theta;

        let freqs: Vec<f64> = (0..half)
            .map(|i| 1.0 / theta.powf(2.0 * i as f64 / cfg.head_dim as f64))
            .collect();

        let mut cos_data = vec![0f32; max * half];
        let mut sin_data = vec![0f32; max * half];
        for pos in 0..max {
            for (i, &freq) in freqs.iter().enumerate() {
                let angle = pos as f64 * freq;
                cos_data[pos * half + i] = angle.cos() as f32;
                sin_data[pos * half + i] = angle.sin() as f32;
            }
        }

        let cos = Tensor::from_vec(cos_data, (max, half), device)
            .and_then(|t| t.to_dtype(cfg.dtype))
            .map_err(InferenceError::from)?;
        let sin = Tensor::from_vec(sin_data, (max, half), device)
            .and_then(|t| t.to_dtype(cfg.dtype))
            .map_err(InferenceError::from)?;

        Ok(Self { cos, sin })
    }

    /// Apply RoPE to query and key tensors.
    ///
    /// `q` / `k` shape: `[batch, n_heads, seq_len, head_dim]`
    fn apply(&self, q: &Tensor, k: &Tensor, seq_pos: usize) -> InferenceResult<(Tensor, Tensor)> {
        fn rotate(t: &Tensor, cos: &Tensor, sin: &Tensor) -> InferenceResult<Tensor> {
            let (_b, _h, _s, d) = t.dims4().map_err(InferenceError::from)?;
            let half = d / 2;
            let x1 = t.narrow(3, 0, half).map_err(InferenceError::from)?;
            let x2 = t.narrow(3, half, half).map_err(InferenceError::from)?;
            // cos/sin: [s, half] → broadcast [1, 1, s, half]
            // Use broadcast_mul so query (n_heads) and key (n_kv_heads) both work.
            let cos4 = cos
                .unsqueeze(0)
                .and_then(|t| t.unsqueeze(0))
                .map_err(InferenceError::from)?;
            let sin4 = sin
                .unsqueeze(0)
                .and_then(|t| t.unsqueeze(0))
                .map_err(InferenceError::from)?;
            let out1 = (x1
                .broadcast_mul(&cos4)
                .map_err(InferenceError::from)?
                .sub(&x2.broadcast_mul(&sin4).map_err(InferenceError::from)?))
            .map_err(InferenceError::from)?;
            let out2 = (x1
                .broadcast_mul(&sin4)
                .map_err(InferenceError::from)?
                .add(&x2.broadcast_mul(&cos4).map_err(InferenceError::from)?))
            .map_err(InferenceError::from)?;
            Tensor::cat(&[&out1, &out2], 3).map_err(InferenceError::from)
        }

        let s = q.dim(2).map_err(InferenceError::from)?;
        let cos_slice = self
            .cos
            .narrow(0, seq_pos, s)
            .map_err(InferenceError::from)?;
        let sin_slice = self
            .sin
            .narrow(0, seq_pos, s)
            .map_err(InferenceError::from)?;

        Ok((
            rotate(q, &cos_slice, &sin_slice)?,
            rotate(k, &cos_slice, &sin_slice)?,
        ))
    }
}

// ── Causal attention mask ─────────────────────────────────────────────────────

/// Build a causal mask of shape `[q_len, kv_len]`.
///
/// `mask[i][j] = 0.0` if key `j` is at or before query position `seq_pos + i`;
/// `mask[i][j] = -inf` otherwise (blocks future-token attention).
fn causal_mask(
    q_len: usize,
    kv_len: usize,
    seq_pos: usize,
    device: &Device,
    dtype: DType,
) -> InferenceResult<Tensor> {
    let mut data = vec![f32::NEG_INFINITY; q_len * kv_len];
    for i in 0..q_len {
        let limit = (seq_pos + i + 1).min(kv_len);
        for j in 0..limit {
            data[i * kv_len + j] = 0.0;
        }
    }
    Tensor::from_vec(data, (q_len, kv_len), device)
        .and_then(|t| t.to_dtype(dtype))
        .map_err(InferenceError::from)
}

// ── GQA key/value repeat ──────────────────────────────────────────────────────

fn repeat_kv(t: &Tensor, n_rep: usize) -> InferenceResult<Tensor> {
    if n_rep == 1 {
        return Ok(t.clone());
    }
    let (b, n_kv, s, hd) = t.dims4().map_err(InferenceError::from)?;
    t.unsqueeze(2)
        .and_then(|t| t.expand((b, n_kv, n_rep, s, hd)))
        .and_then(|t| t.reshape((b, n_kv * n_rep, s, hd)))
        .map_err(InferenceError::from)
}

// ── Single transformer block ──────────────────────────────────────────────────

pub(crate) struct ShardBlock {
    input_layernorm: candle_nn::RmsNorm,
    q_proj: candle_nn::Linear,
    k_proj: candle_nn::Linear,
    v_proj: candle_nn::Linear,
    o_proj: candle_nn::Linear,
    /// Per-head RMSNorm over `head_dim` applied to Q before RoPE — Qwen3's
    /// `self_attn.q_norm`. `None` for Llama-style checkpoints, which have no
    /// such tensor; loading it as mandatory would break those.
    q_norm: Option<candle_nn::RmsNorm>,
    /// Per-head RMSNorm over `head_dim` applied to K before RoPE — Qwen3's
    /// `self_attn.k_norm`. Same opt-in rule as [`Self::q_norm`].
    k_norm: Option<candle_nn::RmsNorm>,
    post_attn_layernorm: candle_nn::RmsNorm,
    gate_proj: candle_nn::Linear,
    up_proj: candle_nn::Linear,
    down_proj: candle_nn::Linear,
    cfg: ShardConfig,
}

/// Load `{prefix}.weight` as an RMSNorm over `size` when the checkpoint has
/// that tensor, `None` when it does not.
///
/// This is how Qwen3's per-head `q_norm`/`k_norm` reach the forward pass:
/// probed by name so Llama-style checkpoints — which have no such tensor —
/// keep loading exactly as before.
fn head_norm(
    vb: &VarBuilder,
    prefix: &str,
    size: usize,
    eps: f64,
) -> InferenceResult<Option<candle_nn::RmsNorm>> {
    if !vb.contains_tensor(&format!("{prefix}.weight")) {
        return Ok(None);
    }
    candle_nn::rms_norm(size, eps, vb.pp(prefix))
        .map(Some)
        .map_err(|e| InferenceError::ModelLoadError(format!("{prefix}: {e}")))
}

impl ShardBlock {
    /// Load one transformer block from the VarBuilder already scoped to
    /// `model.layers.{global_idx}`.
    pub(crate) fn load(vb: VarBuilder, cfg: &ShardConfig) -> InferenceResult<Self> {
        let h = cfg.hidden_dim;
        let q_dim = cfg.q_dim();
        let kv_dim = cfg.num_kv_heads * cfg.head_dim;
        let inter = cfg.intermediate_dim;
        let eps = cfg.rms_norm_eps;

        let input_layernorm = candle_nn::rms_norm(h, eps, vb.pp("input_layernorm"))
            .map_err(|e| InferenceError::ModelLoadError(format!("input_layernorm: {e}")))?;
        let post_attn_layernorm = candle_nn::rms_norm(h, eps, vb.pp("post_attention_layernorm"))
            .map_err(|e| InferenceError::ModelLoadError(format!("post_attn_layernorm: {e}")))?;

        let q_proj = candle_nn::linear_no_bias(h, q_dim, vb.pp("self_attn.q_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("q_proj: {e}")))?;
        let k_proj = candle_nn::linear_no_bias(h, kv_dim, vb.pp("self_attn.k_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("k_proj: {e}")))?;
        let v_proj = candle_nn::linear_no_bias(h, kv_dim, vb.pp("self_attn.v_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("v_proj: {e}")))?;
        let o_proj = candle_nn::linear_no_bias(q_dim, h, vb.pp("self_attn.o_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("o_proj: {e}")))?;

        // Per-head QK norms: present in Qwen3 (and Qwen2.5's descendants that
        // copy it), absent in Llama/Mistral. Probed by name rather than by
        // architecture string, so a checkpoint that adds them is picked up
        // without a list to keep in sync.
        let q_norm = head_norm(&vb, "self_attn.q_norm", cfg.head_dim, eps)?;
        let k_norm = head_norm(&vb, "self_attn.k_norm", cfg.head_dim, eps)?;

        let gate_proj = candle_nn::linear_no_bias(h, inter, vb.pp("mlp.gate_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("gate_proj: {e}")))?;
        let up_proj = candle_nn::linear_no_bias(h, inter, vb.pp("mlp.up_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("up_proj: {e}")))?;
        let down_proj = candle_nn::linear_no_bias(inter, h, vb.pp("mlp.down_proj"))
            .map_err(|e| InferenceError::ModelLoadError(format!("down_proj: {e}")))?;

        Ok(Self {
            input_layernorm,
            q_proj,
            k_proj,
            v_proj,
            o_proj,
            q_norm,
            k_norm,
            post_attn_layernorm,
            gate_proj,
            up_proj,
            down_proj,
            cfg: cfg.clone(),
        })
    }

    /// Forward pass through one transformer block.
    ///
    /// * `x`       — `[1, seq_len, hidden_dim]`
    /// * `seq_pos` — global sequence position of the first token in `x`
    /// * `kv`      — mutable per-block KV-cache (initialised to `None` for a new session)
    /// * `rope`    — shared precomputed RoPE tables
    pub(crate) fn forward(
        &self,
        x: &Tensor,
        seq_pos: usize,
        kv: &mut Option<(Tensor, Tensor)>,
        rope: &RopeCache,
    ) -> InferenceResult<Tensor> {
        let (b, s, _h) = x.dims3().map_err(InferenceError::from)?;
        let n_h = self.cfg.num_heads;
        let n_kv = self.cfg.num_kv_heads;
        let hd = self.cfg.head_dim;
        let device = x.device();

        // ── Self-attention ─────────────────────────────────────────────────────
        let t0 = Instant::now();
        let residual = x.clone();
        let normed = self
            .input_layernorm
            .forward(x)
            .map_err(InferenceError::from)?;

        // Project to Q, K, V
        let q = self.q_proj.forward(&normed).map_err(InferenceError::from)?; // [b, s, q_dim]
        let k = self.k_proj.forward(&normed).map_err(InferenceError::from)?; // [b, s, kv_dim]
        let v = self.v_proj.forward(&normed).map_err(InferenceError::from)?;

        // Reshape to multi-head: [b, n_heads, s, head_dim]
        let q = q
            .reshape((b, s, n_h, hd))
            .map_err(InferenceError::from)?
            .transpose(1, 2)
            .map_err(InferenceError::from)?;
        let k = k
            .reshape((b, s, n_kv, hd))
            .map_err(InferenceError::from)?
            .transpose(1, 2)
            .map_err(InferenceError::from)?;
        let v = v
            .reshape((b, s, n_kv, hd))
            .map_err(InferenceError::from)?
            .transpose(1, 2)
            .map_err(InferenceError::from)?;

        let t_qkv = t0.elapsed();

        // Per-head QK norm (Qwen3): RMSNorm over head_dim, applied to Q and K
        // before RoPE — the order HuggingFace's Qwen3Attention uses. Applying
        // it after RoPE, or not at all, gives degenerate attention: the
        // un-normalised Q·K products grow with head_dim and softmax collapses.
        let q = match self.q_norm.as_ref() {
            Some(n) => n.forward(&q).map_err(InferenceError::from)?,
            None => q,
        };
        let k = match self.k_norm.as_ref() {
            Some(n) => n.forward(&k).map_err(InferenceError::from)?,
            None => k,
        };

        // Apply rotary position embeddings
        let t1 = Instant::now();
        let (q, k) = rope.apply(&q, &k, seq_pos)?;
        let t_rope = t1.elapsed();

        // Append to KV-cache and update it
        let t2 = Instant::now();
        let (k, v) = if let Some((ck, cv)) = kv.take() {
            // contiguous() after cat avoids strided access on the growing KV cache
            let k = Tensor::cat(&[&ck, &k], 2)
                .and_then(|t| t.contiguous())
                .map_err(InferenceError::from)?;
            let v = Tensor::cat(&[&cv, &v], 2)
                .and_then(|t| t.contiguous())
                .map_err(InferenceError::from)?;
            (k, v)
        } else {
            (k, v)
        };
        *kv = Some((k.clone(), v.clone()));
        let t_kv = t2.elapsed();

        let kv_seq = k.dim(2).map_err(InferenceError::from)?; // total keys

        let t3 = Instant::now();

        // Flash attention: fused QK softmax V in a single CUDA kernel.
        // flash_attn expects [b, s, n_heads, hd]; handles GQA natively.
        #[cfg(feature = "flash-attn")]
        let attn_out = {
            let q_fa = q.transpose(1, 2).map_err(InferenceError::from)?; // [b, s, n_h, hd]
            let k_fa = k.transpose(1, 2).map_err(InferenceError::from)?; // [b, kv_seq, n_kv, hd]
            let v_fa = v.transpose(1, 2).map_err(InferenceError::from)?;
            let scale = (hd as f32).sqrt().recip();
            // flash_attn's causal mode masks query i to keys 0..=(kv_seq-s+i), handling
            // cached keys (seq_pos>0) correctly via the key-length offset — no special
            // casing for seq_pos needed. Single-token decode (s==1) is trivially causal.
            let is_causal = s > 1;
            let out = candle_flash_attn::flash_attn(&q_fa, &k_fa, &v_fa, scale, is_causal)
                .map_err(InferenceError::from)?; // [b, s, n_h, hd]
            out.transpose(1, 2).map_err(InferenceError::from)? // [b, n_h, s, hd]
        };

        // Standard scaled dot-product attention fallback (no flash-attn feature).
        #[cfg(not(feature = "flash-attn"))]
        let attn_out = {
            let k_full = repeat_kv(&k, self.cfg.n_rep())?;
            let v_full = repeat_kv(&v, self.cfg.n_rep())?;
            let scale = (hd as f64).sqrt().recip();
            let scores = q
                .matmul(&k_full.transpose(2, 3).map_err(InferenceError::from)?)
                .map_err(InferenceError::from)?;
            let scores = (scores * scale).map_err(InferenceError::from)?;
            let scores = if s > 1 {
                let mask = causal_mask(s, kv_seq, seq_pos, device, self.cfg.dtype)?;
                let mask = mask
                    .unsqueeze(0)
                    .and_then(|t| t.unsqueeze(0))
                    .map_err(InferenceError::from)?;
                scores.broadcast_add(&mask).map_err(InferenceError::from)?
            } else {
                scores
            };
            let attn_w = candle_nn::ops::softmax(&scores, candle_core::D::Minus1)
                .map_err(InferenceError::from)?;
            attn_w.matmul(&v_full).map_err(InferenceError::from)?
        };

        // Merge heads: [b, s, q_dim]; o_proj maps back to hidden_dim
        let attn_out = attn_out
            .transpose(1, 2)
            .map_err(InferenceError::from)?
            .reshape((b, s, n_h * hd))
            .map_err(InferenceError::from)?;
        let attn_out = self
            .o_proj
            .forward(&attn_out)
            .map_err(InferenceError::from)?;
        let x = (&residual + &attn_out).map_err(InferenceError::from)?;
        let t_attn = t3.elapsed();

        // ── SwiGLU MLP ────────────────────────────────────────────────────────
        let t4 = Instant::now();
        let residual = x.clone();
        let normed = self
            .post_attn_layernorm
            .forward(&x)
            .map_err(InferenceError::from)?;

        let gate = self
            .gate_proj
            .forward(&normed)
            .map_err(InferenceError::from)?;
        let up = self
            .up_proj
            .forward(&normed)
            .map_err(InferenceError::from)?;
        // SwiGLU: silu(gate) * up
        let gate = candle_nn::ops::silu(&gate).map_err(InferenceError::from)?;
        let ff = (gate * up).map_err(InferenceError::from)?;
        let ff = self.down_proj.forward(&ff).map_err(InferenceError::from)?;
        let result = (&residual + &ff).map_err(InferenceError::from)?;
        let t_mlp = t4.elapsed();

        debug!(
            seq_len = s,
            qkv_ms = format!("{:.1}", t_qkv.as_secs_f64() * 1000.0),
            rope_ms = format!("{:.1}", t_rope.as_secs_f64() * 1000.0),
            kv_ms = format!("{:.1}", t_kv.as_secs_f64() * 1000.0),
            attn_ms = format!("{:.1}", t_attn.as_secs_f64() * 1000.0),
            mlp_ms = format!("{:.1}", t_mlp.as_secs_f64() * 1000.0),
            total_ms = format!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0),
            "block forward"
        );

        Ok(result)
    }
}

// ── Session KV-cache ──────────────────────────────────────────────────────────

/// KV-cache for one inference session across all blocks in this shard.
struct Session {
    /// One `Option<(k_cache, v_cache)>` per block in the shard.
    kv: Vec<Option<(Tensor, Tensor)>>,
    ledger: KvLedger,
}

impl KvSession for Session {
    fn ledger(&self) -> &KvLedger {
        &self.ledger
    }
}

impl Session {
    fn new(num_blocks: usize, ledger: KvLedger) -> Self {
        Self {
            kv: vec![None; num_blocks],
            ledger,
        }
    }

    /// Cut every block's cache back to `len` positions (the sequence is axis 2).
    /// All-or-nothing: a failure leaves the session as it was.
    fn truncate(&mut self, len: usize) -> InferenceResult<()> {
        let kv = self
            .kv
            .iter()
            .map(|c| match c {
                Some((k, v)) if len > 0 => Ok(Some((k.narrow(2, 0, len)?, v.narrow(2, 0, len)?))),
                _ => Ok(None),
            })
            .collect::<Result<Vec<_>, candle_core::Error>>()
            .map_err(InferenceError::from)?;
        self.kv = kv;
        self.ledger.rewind(len as u32);
        Ok(())
    }
}

pub use crate::kv::STEP_ALREADY_IN_KV;

// ── TransformerShard ──────────────────────────────────────────────────────────

/// A partial transformer model that serves blocks `[start_block..end_block)`.
///
/// Load with [`TransformerShard::load`] then call the appropriate forward method
/// based on this node's position in the inference chain.
pub struct TransformerShard {
    embedding: Option<candle_nn::Embedding>, // first node only (start_block == 0)
    blocks: Vec<ShardBlock>,                 // blocks [start_block..end_block)
    norm: Option<candle_nn::RmsNorm>,        // last node only
    lm_head: Option<candle_nn::Linear>,      // last node only
    rope: RopeCache,
    /// Tokenizer — all nodes load it; only the coordinator uses it actively.
    pub tokenizer: BpeTokenizer,
    pub start_block: usize,
    pub end_block: usize,
    pub cfg: ShardConfig,
    sessions: Mutex<KvTable<Session>>,
}

impl TransformerShard {
    /// Load a shard from SafeTensors files.
    ///
    /// Components are loaded selectively:
    /// - Embedding for first node (`start_block == 0`)
    /// - Transformer blocks `[start_block..end_block)`
    /// - Final RMSNorm + LM head for last node (`end_block == num_total_blocks`)
    pub fn load(
        safetensors_paths: &[&Path],
        config_path: &Path,
        device: &Device,
        start_block: usize,
        end_block: usize,
    ) -> InferenceResult<Self> {
        use candle_transformers::models::llama::LlamaConfig;

        // Parse HuggingFace config.json
        let config_str = std::fs::read_to_string(config_path).map_err(|e| {
            InferenceError::ModelLoadError(format!("Cannot read {}: {e}", config_path.display()))
        })?;
        let hf_config: LlamaConfig = crate::hf_config_from_json(&config_str).map_err(|e| {
            InferenceError::ModelLoadError(format!("Cannot parse config.json: {e}"))
        })?;

        // Gemma nests its weights under `model.language_model.*` — the same
        // nesting hf_config_from_json flattens on the config side. Every
        // VarBuilder scope below is built from this.
        let tensor_prefix = crate::hf_tensor_prefix(&config_str);

        let num_total_blocks = hf_config.num_hidden_layers;
        if start_block >= end_block || end_block > num_total_blocks {
            return Err(InferenceError::ModelLoadError(format!(
                "Invalid shard range [{start_block}..{end_block}) for \
                 model with {num_total_blocks} layers"
            )));
        }

        let hidden_dim = hf_config.hidden_size;
        let num_heads = hf_config.num_attention_heads;
        let num_kv_heads = hf_config.num_key_value_heads();
        let head_dim = config_head_dim(&config_str, hidden_dim, num_heads)?;
        let intermediate_dim = hf_config.intermediate_size;
        let vocab_size = hf_config.vocab_size;
        let rope_theta = hf_config.rope_theta as f64;
        let max_seq_len = hf_config.max_position_embeddings;
        let rms_norm_eps = hf_config.rms_norm_eps;

        let cfg = ShardConfig {
            num_total_blocks,
            hidden_dim,
            num_heads,
            num_kv_heads,
            head_dim,
            intermediate_dim,
            vocab_size,
            rope_theta,
            max_seq_len,
            rms_norm_eps,
            dtype: DType::F16,
        };

        info!(
            "Loading shard [{start_block}..{end_block}) of {num_total_blocks}: \
             hidden={hidden_dim} heads={num_heads} ({num_kv_heads} kv)"
        );

        // Memory-map all safetensors shards (only accessed pages are read).
        // SAFETY: files must not be modified while the model is loaded.
        let vb = unsafe {
            VarBuilder::from_mmaped_safetensors(safetensors_paths, cfg.dtype, device)
                .map_err(|e| InferenceError::ModelLoadError(format!("mmap safetensors: {e}")))?
        };

        // Embedding: only for the first node in the chain
        let embedding = if start_block == 0 {
            info!("  Loading embedding (vocab={vocab_size}, dim={hidden_dim})");
            Some(
                candle_nn::embedding(
                    vocab_size,
                    hidden_dim,
                    vb.pp(format!("{tensor_prefix}embed_tokens")),
                )
                .map_err(|e| {
                    InferenceError::ModelLoadError(format!(
                        "embedding: {e} (looked under {tensor_prefix}embed_tokens)"
                    ))
                })?,
            )
        } else {
            None
        };

        // Transformer blocks
        let shard_size = end_block - start_block;
        let mut blocks = Vec::with_capacity(shard_size);
        for global_idx in start_block..end_block {
            info!("  Loading block {global_idx}");
            let block_vb = vb.pp(format!("{tensor_prefix}layers.{global_idx}"));
            blocks.push(ShardBlock::load(block_vb, &cfg)?);
        }

        // Final norm + LM head: only for the last node in the chain
        let (norm, lm_head) = if end_block == num_total_blocks {
            info!("  Loading norm + lm_head");
            let n = candle_nn::rms_norm(
                hidden_dim,
                rms_norm_eps,
                vb.pp(format!("{tensor_prefix}norm")),
            )
            .map_err(|e| InferenceError::ModelLoadError(format!("final norm: {e}")))?;
            // Gemma ties the LM head to the embedding and ships no `lm_head`
            // tensor at all, so a plain lookup would fail on the last node.
            // Tie it the way the weights say when the config says so.
            let lh = if ties_word_embeddings(&config_str) {
                let emb = match &embedding {
                    Some(e) => e,
                    None => {
                        return Err(InferenceError::ModelLoadError(
                            "tied word embeddings, but this shard carries no embedding".to_string(),
                        ));
                    }
                };
                candle_nn::Linear::new(emb.embeddings().clone(), None)
            } else {
                candle_nn::linear_no_bias(hidden_dim, vocab_size, vb.pp("lm_head"))
                    .map_err(|e| InferenceError::ModelLoadError(format!("lm_head: {e}")))?
            };
            (Some(n), Some(lh))
        } else {
            (None, None)
        };

        // Tokenizer
        let tokenizer_path = config_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("tokenizer.json");
        let tokenizer = BpeTokenizer::from_file(&tokenizer_path)?;

        // Precompute RoPE tables on the same device as the weights.
        let rope = RopeCache::new(&cfg, device)?;

        info!(
            "Shard [{start_block}..{end_block}) ready — \
             embedding={} final_head={}",
            embedding.is_some(),
            norm.is_some(),
        );

        Ok(Self {
            embedding,
            blocks,
            norm,
            lm_head,
            rope,
            tokenizer,
            start_block,
            end_block,
            cfg,
            sessions: Mutex::new(KvTable::default()),
        })
    }

    /// Returns `true` if this is the first node in the chain (holds the embedding).
    pub fn is_first(&self) -> bool {
        self.start_block == 0
    }

    /// Returns `true` if this is the last node in the chain (holds the LM head).
    pub fn is_last(&self) -> bool {
        self.end_block == self.cfg.num_total_blocks
    }

    // ── Session management ────────────────────────────────────────────────────

    fn new_session(&self, session_id: u64) -> Session {
        Session::new(
            self.blocks.len(),
            KvLedger::new(session_id, self.start_block as u32, self.end_block as u32),
        )
    }

    /// Open a new inference session (empty KV-cache for each block in this shard).
    pub fn open_session(&self, session_id: u64) {
        let s = self.new_session(session_id);
        self.sessions.lock().unwrap().insert(session_id, s);
        debug!("Opened session {session_id}");
    }

    /// Drop a session and free its KV-cache tensors.
    pub fn close_session(&self, session_id: u64) {
        self.sessions.lock().unwrap().remove(session_id);
        debug!("Closed session {session_id}");
    }

    /// Set the idle timeout and session cap.
    pub fn set_kv_limits(&self, limits: KvLimits) {
        self.sessions.lock().unwrap().set_limits(limits);
    }

    /// Evict sessions idle past the limit.
    /// Call this periodically (e.g., every 30 s) from a background task.
    pub fn gc_sessions(&self) {
        let mut sessions = self.sessions.lock().unwrap();
        let evicted = sessions.gc();
        if evicted > 0 {
            info!(
                "GC evicted {evicted} stale sessions ({} remaining)",
                sessions.len()
            );
        }
    }

    // ── Core block execution ──────────────────────────────────────────────────

    /// Run the hidden state through all blocks in this shard, updating the KV-cache.
    fn run_blocks(
        &self,
        mut x: Tensor,
        seq_pos: usize,
        session_id: u64,
        step: &KvStep,
    ) -> InferenceResult<(Tensor, KvState)> {
        let run_start = Instant::now();
        let seq_len = x.dim(1)?;
        let mut sessions = self.sessions.lock().unwrap();
        let plan = plan_step(
            sessions.get(session_id).map(|s| &s.ledger),
            seq_pos as u32,
            seq_len as u32,
            step.expect.as_ref(),
        )
        .map_err(|r| InferenceError::InferenceFailed(r.to_string()))?;
        match plan {
            KvPlan::Create => sessions.insert(session_id, self.new_session(session_id)),
            KvPlan::Rewind(len) => {
                if let Some(s) = sessions.get_mut(session_id) {
                    s.truncate(len as usize)?;
                }
            }
            KvPlan::Continue => {}
        }
        let limits = sessions.limits();
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| InferenceError::InferenceFailed("session vanished".into()))?;
        session
            .ledger
            .fold(seq_pos as u32, seq_len as u32, &step.input);
        let state = session.ledger.state(&limits);

        let mut failed = None;
        for (local_idx, block) in self.blocks.iter().enumerate() {
            match block.forward(&x, seq_pos, &mut session.kv[local_idx], &self.rope) {
                Ok(y) => x = y,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        // A half-appended cache cannot be resumed.
        if let Some(e) = failed {
            sessions.remove(session_id);
            return Err(e);
        }

        // Release the session map before logging: the per-forward debug line
        // below would otherwise serialise every concurrent session behind it.
        drop(sessions);

        let total = run_start.elapsed();
        if total.as_millis() > 500 {
            eprintln!(
                "[PERF] run_blocks: {} blocks in {:.0}ms ({:.0}ms/block)",
                self.blocks.len(),
                total.as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0 / self.blocks.len() as f64
            );
        }

        // One line per forward, keyed by the `session_id`/`seq_pos` the
        // coordinator also reports, so a hop can be matched across both logs.
        // Debug because it fires on every token; the [PERF] line above is the
        // always-on slow-path signal. Logged after the work to carry duration.
        debug!(
            session_id,
            seq_pos,
            start_block = self.start_block,
            end_block = self.end_block,
            duration_ms = total.as_secs_f64() * 1000.0,
            "forward"
        );

        Ok((x, state))
    }

    // ── Public forward entry points ───────────────────────────────────────────

    /// **First node**: embed token IDs, run blocks, return hidden states.
    ///
    /// * `session_id` — unique inference session (KV-cache key)
    /// * `token_ids`  — token IDs for the current step (full prompt on prefill, one token on decode)
    /// * `seq_pos`    — global sequence position of the first token (`0` for prefill)
    ///
    /// Returns `[1, seq_len, hidden_dim]`.
    pub fn forward_first(
        &self,
        session_id: u64,
        token_ids: &[u32],
        seq_pos: usize,
        step: &KvStep,
    ) -> InferenceResult<(Tensor, KvState)> {
        let emb = self.embedding.as_ref().ok_or_else(|| {
            InferenceError::InferenceFailed(
                "forward_first() called on a shard that does not hold the embedding \
                 (start_block != 0)"
                    .to_string(),
            )
        })?;

        // Build [1, seq_len] token tensor
        let tok = Tensor::new(token_ids, emb.embeddings().device())
            .and_then(|t| t.unsqueeze(0))
            .map_err(InferenceError::from)?;

        // Embed → [1, seq_len, hidden_dim]
        let hidden = emb.forward(&tok).map_err(InferenceError::from)?;

        self.run_blocks(hidden, seq_pos, session_id, step)
    }

    /// **Middle node**: receive hidden states, run blocks, return hidden states.
    ///
    /// * `hidden` — `[1, seq_len, hidden_dim]`
    ///
    /// Returns `[1, seq_len, hidden_dim]`.
    pub fn forward_middle(
        &self,
        session_id: u64,
        hidden: Tensor,
        seq_pos: usize,
        step: &KvStep,
    ) -> InferenceResult<(Tensor, KvState)> {
        self.run_blocks(hidden, seq_pos, session_id, step)
    }

    /// **Single-node** (first AND last): embed token IDs, run all blocks, return logits.
    ///
    /// Convenience method for when one node serves the entire model.
    /// Returns `[1, 1, vocab_size]`.
    pub fn forward_full(
        &self,
        session_id: u64,
        token_ids: &[u32],
        seq_pos: usize,
    ) -> InferenceResult<Tensor> {
        self.forward_full_kv(session_id, token_ids, seq_pos, &KvStep::default())
            .map(|(logits, _)| logits)
    }

    /// [`Self::forward_full`] with the step's KV expectation, returning the
    /// session's state after it.
    pub fn forward_full_kv(
        &self,
        session_id: u64,
        token_ids: &[u32],
        seq_pos: usize,
        step: &KvStep,
    ) -> InferenceResult<(Tensor, KvState)> {
        let emb = self.embedding.as_ref().ok_or_else(|| {
            InferenceError::InferenceFailed(
                "forward_full() called on a shard without embedding".to_string(),
            )
        })?;
        let norm = self.norm.as_ref().ok_or_else(|| {
            InferenceError::InferenceFailed(
                "forward_full() called on a shard without final norm".to_string(),
            )
        })?;
        let lm_head = self.lm_head.as_ref().ok_or_else(|| {
            InferenceError::InferenceFailed(
                "forward_full() called on a shard without lm_head".to_string(),
            )
        })?;

        let t_start = Instant::now();
        let tok = Tensor::new(token_ids, emb.embeddings().device())
            .and_then(|t| t.unsqueeze(0))
            .map_err(InferenceError::from)?;
        let hidden = emb.forward(&tok).map_err(InferenceError::from)?;
        let t_embed = t_start.elapsed();

        let t_blocks = Instant::now();
        let (x, state) = self.run_blocks(hidden, seq_pos, session_id, step)?;
        let t_blocks = t_blocks.elapsed();

        let t_head = Instant::now();
        let seq_len = x.dim(1).map_err(InferenceError::from)?;
        let x_last = x.narrow(1, seq_len - 1, 1).map_err(InferenceError::from)?;
        let x_last = norm.forward(&x_last).map_err(InferenceError::from)?;
        let logits = lm_head.forward(&x_last).map_err(InferenceError::from)?;
        let t_head = t_head.elapsed();

        let total = t_start.elapsed();
        if total.as_millis() > 500 {
            eprintln!(
                "[PERF] forward_full: {} tok, embed={:.1}ms blocks={:.0}ms head={:.1}ms total={:.0}ms",
                token_ids.len(),
                t_embed.as_secs_f64() * 1000.0,
                t_blocks.as_secs_f64() * 1000.0,
                t_head.as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0,
            );
        }

        Ok((logits, state))
    }

    /// **Last node**: receive hidden states, run blocks, apply norm + LM head, return logits.
    ///
    /// Returns `[1, 1, vocab_size]` (last-token logits, ready for sampling).
    pub fn forward_last(
        &self,
        session_id: u64,
        hidden: Tensor,
        seq_pos: usize,
        step: &KvStep,
    ) -> InferenceResult<(Tensor, KvState)> {
        let norm = self.norm.as_ref().ok_or_else(|| {
            InferenceError::InferenceFailed(
                "forward_last() called on a shard that is not the last node".to_string(),
            )
        })?;
        let lm_head = self.lm_head.as_ref().ok_or_else(|| {
            InferenceError::InferenceFailed(
                "forward_last() called but lm_head is missing".to_string(),
            )
        })?;

        let (x, state) = self.run_blocks(hidden, seq_pos, session_id, step)?; // [1, seq_len, h]
        let seq_len = x.dim(1).map_err(InferenceError::from)?;

        // Keep only the last-token hidden state for efficient logit computation
        let x_last = x.narrow(1, seq_len - 1, 1).map_err(InferenceError::from)?; // [1, 1, h]
        let x_last = norm.forward(&x_last).map_err(InferenceError::from)?;
        let logits = lm_head.forward(&x_last).map_err(InferenceError::from)?; // [1, 1, vocab]

        Ok((logits, state))
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rope_cache_shape() {
        let cfg = ShardConfig {
            num_total_blocks: 8,
            hidden_dim: 64,
            num_heads: 4,
            num_kv_heads: 4,
            head_dim: 16,
            intermediate_dim: 128,
            vocab_size: 256,
            rope_theta: 10000.0,
            max_seq_len: 64,
            rms_norm_eps: 1e-5,
            dtype: DType::F32,
        };
        let device = Device::Cpu;
        let rope = RopeCache::new(&cfg, &device).unwrap();
        assert_eq!(rope.cos.dims(), &[64, 8]); // [max_seq, head_dim/2]
        assert_eq!(rope.sin.dims(), &[64, 8]);
    }

    #[test]
    fn causal_mask_shape() {
        let mask = causal_mask(3, 5, 2, &Device::Cpu, DType::F32).unwrap();
        assert_eq!(mask.dims(), &[3, 5]);
        let data = mask.to_vec2::<f32>().unwrap();
        // Position 0 (global 2): can see keys 0,1,2  → j<=2
        assert_eq!(data[0][0], 0.0);
        assert_eq!(data[0][2], 0.0);
        assert!(data[0][3].is_infinite() && data[0][3] < 0.0);
    }

    #[test]
    fn repeat_kv_expands_correctly() {
        let device = Device::Cpu;
        // [1, 2, 3, 4] with n_rep=2 → [1, 4, 3, 4]
        let t = Tensor::zeros((1usize, 2usize, 3usize, 4usize), DType::F32, &device).unwrap();
        let out = repeat_kv(&t, 2).unwrap();
        assert_eq!(out.dims(), &[1, 4, 3, 4]);
    }

    #[test]
    fn repeat_kv_n_rep_one_is_identity() {
        let device = Device::Cpu;
        let t = Tensor::zeros((1usize, 4usize, 8usize, 16usize), DType::F32, &device).unwrap();
        let out = repeat_kv(&t, 1).unwrap();
        assert_eq!(out.dims(), t.dims());
    }

    #[test]
    fn shard_config_n_rep_gqa() {
        let cfg = ShardConfig {
            num_total_blocks: 32,
            hidden_dim: 4096,
            num_heads: 32,
            num_kv_heads: 8,
            head_dim: 128,
            intermediate_dim: 11008,
            vocab_size: 32000,
            rope_theta: 10000.0,
            max_seq_len: 4096,
            rms_norm_eps: 1e-5,
            dtype: DType::F32,
        };
        // n_rep = num_heads / num_kv_heads = 32 / 8 = 4
        assert_eq!(cfg.n_rep(), 4);
    }

    #[test]
    fn shard_config_n_rep_mha() {
        let cfg = ShardConfig {
            num_total_blocks: 8,
            hidden_dim: 512,
            num_heads: 8,
            num_kv_heads: 8,
            head_dim: 64,
            intermediate_dim: 2048,
            vocab_size: 1000,
            rope_theta: 10000.0,
            max_seq_len: 128,
            rms_norm_eps: 1e-5,
            dtype: DType::F32,
        };
        // Standard multi-head attention: n_rep = 1
        assert_eq!(cfg.n_rep(), 1);
    }

    #[test]
    #[allow(clippy::needless_range_loop)]
    fn causal_mask_all_positions_correct() {
        // seq_len=4, kv_len=4, seq_start=0 → square causal mask
        let mask = causal_mask(4, 4, 0, &Device::Cpu, DType::F32).unwrap();
        assert_eq!(mask.dims(), &[4, 4]);
        let data = mask.to_vec2::<f32>().unwrap();
        for q in 0..4usize {
            for k in 0..4usize {
                if k <= q {
                    assert_eq!(data[q][k], 0.0, "q={q} k={k} should be 0");
                } else {
                    assert!(
                        data[q][k].is_infinite() && data[q][k] < 0.0,
                        "q={q} k={k} should be -inf"
                    );
                }
            }
        }
    }

    #[test]
    fn rope_cache_different_theta() {
        let device = Device::Cpu;
        let make = |theta: f64| {
            let cfg = ShardConfig {
                num_total_blocks: 4,
                hidden_dim: 32,
                num_heads: 2,
                num_kv_heads: 2,
                head_dim: 16,
                intermediate_dim: 64,
                vocab_size: 128,
                rope_theta: theta,
                max_seq_len: 32,
                rms_norm_eps: 1e-5,
                dtype: DType::F32,
            };
            RopeCache::new(&cfg, &device).unwrap()
        };
        let r1 = make(10000.0);
        let r2 = make(500000.0);
        // Different theta → different cos/sin values
        let v1: Vec<f32> = r1.cos.flatten_all().unwrap().to_vec1().unwrap();
        let v2: Vec<f32> = r2.cos.flatten_all().unwrap().to_vec1().unwrap();
        assert!(
            v1.iter().zip(v2.iter()).any(|(a, b)| (a - b).abs() > 1e-4),
            "RoPE caches with different theta should differ"
        );
    }

    #[test]
    fn hf_config_flattens_gemma_nested_text_config() {
        // Gemma-2/3/4: everything lives under text_config. This is what made
        // the hivv.org-gemma4 shard fail with "missing field hidden_size".
        let gemma = r#"{
            "architectures": ["Gemma4ForCausalLM"],
            "model_type": "gemma4",
            "text_config": {
                "hidden_size": 1152,
                "num_hidden_layers": 26,
                "num_attention_heads": 4,
                "num_key_value_heads": 1,
                "intermediate_size": 6144,
                "vocab_size": 262144,
                "rope_theta": 10000.0,
                "rms_norm_eps": 1e-06,
                "head_dim": 256,
                "max_position_embeddings": 8192,
                "bos_token_id": 2,
                "eos_token_id": 1
            }
        }"#;
        let cfg = crate::hf_config_from_json(gemma).expect("nested text_config parses");
        assert_eq!(cfg.hidden_size, 1152);
        assert_eq!(cfg.num_hidden_layers, 26);
        assert_eq!(cfg.num_attention_heads, 4);
        assert_eq!(cfg.max_position_embeddings, 8192);

        // Gemma-style rope_parameters.theta must reach candle's rope_theta
        // (the default 10000 is wrong for Gemma's 1000000).
        let rope = r#"{"text_config": {"hidden_size": 1152, "num_hidden_layers": 2,
            "num_attention_heads": 4, "intermediate_size": 6144, "vocab_size": 262144,
            "rms_norm_eps": 1e-06, "max_position_embeddings": 8192,
            "rope_parameters": {"theta": 1000000.0, "factor": 1.0}}}"#;
        let cfg3 = crate::hf_config_from_json(rope).expect("rope_parameters map");
        assert_eq!(cfg3.rope_theta, 1000000.0);

        // Flat Llama-style configs keep working unchanged.
        let llama = r#"{"hidden_size":4096,"num_hidden_layers":32,"num_attention_heads":32,
                        "num_key_value_heads":8,"intermediate_size":11008,"vocab_size":32000,
                        "rms_norm_eps":1e-5,"max_position_embeddings":4096}"#;
        let cfg2 = crate::hf_config_from_json(llama).expect("flat config parses");
        assert_eq!(cfg2.hidden_size, 4096);
        assert_eq!(cfg2.num_hidden_layers, 32);
    }

    #[test]
    fn config_head_dim_reads_an_explicit_value_and_falls_back_to_the_quotient() {
        // Mistral Nemo / Mistral Small 3: 5120 / 32 = 160, but heads are 128 wide.
        let nemo = r#"{"hidden_size": 5120, "num_attention_heads": 32, "head_dim": 128}"#;
        assert_eq!(config_head_dim(nemo, 5120, 32).unwrap(), 128);
        // Llama: no head_dim key.
        let llama = r#"{"hidden_size": 4096, "num_attention_heads": 32}"#;
        assert_eq!(config_head_dim(llama, 4096, 32).unwrap(), 128);
        // Some exports write it as null.
        let null = r#"{"hidden_size": 4096, "num_attention_heads": 32, "head_dim": null}"#;
        assert_eq!(config_head_dim(null, 4096, 32).unwrap(), 128);
    }

    /// `head_dim` nested under `text_config` is read, not silently replaced by
    /// the quotient.
    ///
    /// Gemma-4 keeps `head_dim` inside `text_config` and has no top-level copy,
    /// so a top-level read found nothing and fell back to `hidden/heads` —
    /// 1536/8 = 192 where the weights were built for 256. `q_proj` is
    /// `[8 * 256, 1536]` = `[2048, 1536]` and the load died on shape:
    ///
    ///     q_proj: shape mismatch … expected: [1536, 1536], got: [2048, 1536]
    #[test]
    fn config_head_dim_reads_a_nested_text_config() {
        let gemma4 = r#"{"model_type":"gemma4",
            "text_config":{"hidden_size":1536,"num_attention_heads":8,"head_dim":256}}"#;
        assert_eq!(config_head_dim(gemma4, 1536, 8).unwrap(), 256);
    }

    /// Weights nested under `model.language_model.` are found; flat Llama
    /// weights are not disturbed by the detection.
    ///
    /// Without this a Gemma shard died at the very first lookup:
    ///
    ///     embedding: cannot find tensor model.embed_tokens.weight
    #[test]
    fn tensor_prefix_follows_the_config_nesting() {
        let gemma4 = r#"{"model_type":"gemma4","text_config":{"hidden_size":1536}}"#;
        assert_eq!(crate::hf_tensor_prefix(gemma4), "model.language_model.");

        let llama = r#"{"hidden_size":4096,"num_hidden_layers":32}"#;
        assert_eq!(crate::hf_tensor_prefix(llama), "model.");

        // Anything unparseable must fall back to the flat prefix — every
        // Llama-family model needs it, and a bad config should not turn a
        // working model into a load failure.
        assert_eq!(crate::hf_tensor_prefix("not json"), "model.");
    }

    /// Gemma ties the LM head to the embedding and ships no `lm_head` tensor,
    /// so the last node in a chain must reuse the embedding rather than look
    /// one up. The flag may sit at the top level or inside `text_config`.
    #[test]
    fn tie_detection_reads_both_levels() {
        let gemma4 = r#"{"model_type":"gemma4","text_config":{"tie_word_embeddings":true}}"#;
        assert!(ties_word_embeddings(gemma4));

        let llama = r#"{"hidden_size":4096,"tie_word_embeddings":false}"#;
        assert!(!ties_word_embeddings(llama));

        // Absent means not tied — the safe default, since a false tie would
        // silently reuse the wrong weights as the head.
        assert!(!ties_word_embeddings(r#"{"hidden_size":4096}"#));
    }

    /// A block whose heads are narrower than `hidden_dim / num_heads` loads and
    /// runs. Before `config_head_dim`, `q_proj` and `o_proj` were built square
    /// (`hidden_dim` x `hidden_dim`), so loading Mistral Nemo's `[4096, 5120]`
    /// `q_proj` failed on shape.
    ///
    /// Not built with `flash-attn`: that path needs CUDA and f16, and this
    /// test runs on CPU in f32 (#291).
    #[cfg(not(feature = "flash-attn"))]
    #[test]
    fn block_with_explicit_head_dim_loads_and_runs() {
        let device = Device::Cpu;
        let (cfg, block) = test_block(&device);
        let h = cfg.hidden_dim;
        let rope = RopeCache::new(&cfg, &device).unwrap();
        let x = Tensor::randn(0f32, 1.0, (1, 3, h), &device).unwrap();
        let mut kv_cache = None;
        let y = block.forward(&x, 0, &mut kv_cache, &rope).unwrap();
        assert_eq!(y.dims(), &[1, 3, h]);
        // Decode one more token against the cache.
        let x1 = Tensor::randn(0f32, 1.0, (1, 1, h), &device).unwrap();
        let y1 = block.forward(&x1, 3, &mut kv_cache, &rope).unwrap();
        assert_eq!(y1.dims(), &[1, 1, h]);
    }

    /// Qwen3 ships a per-head RMSNorm over `head_dim` on both Q and K
    /// (`self_attn.q_norm` / `self_attn.k_norm`); Llama-style checkpoints
    /// have no such tensors. Both shapes must load, and when present the
    /// norms must reach the forward pass — skipping them leaves Q·K
    /// un-normalised, softmax collapses, and generation comes out as
    /// garbage (observed on `Qwen/Qwen3-0.6B`: 56 such tensors, all
    /// silently unused).
    ///
    /// Both blocks are loaded from one weight map, so a differing output is
    /// attributable only to the norms. This pins *that* they are applied,
    /// not *where*: placement — after the head reshape, before RoPE, as
    /// HF's `Qwen3Attention` does — is not covered here.
    #[cfg(not(feature = "flash-attn"))]
    #[test]
    fn qwen3_head_norms_are_optional_and_are_applied() {
        let device = Device::Cpu;
        let (h, q, kv, inter, hd) = (40, 32, 16, 64, 8);
        let cfg = ShardConfig {
            num_total_blocks: 1,
            hidden_dim: h,
            num_heads: 4,
            num_kv_heads: 2,
            head_dim: hd,
            intermediate_dim: inter,
            vocab_size: 16,
            rope_theta: 10000.0,
            max_seq_len: 16,
            rms_norm_eps: 1e-5,
            dtype: DType::F32,
        };
        let w =
            |rows: usize, cols: usize| Tensor::randn(0f32, 0.02, (rows, cols), &device).unwrap();
        let base_weights = || {
            let mut t = std::collections::HashMap::new();
            t.insert(
                "input_layernorm.weight".to_string(),
                Tensor::ones(h, DType::F32, &device).unwrap(),
            );
            t.insert(
                "post_attention_layernorm.weight".to_string(),
                Tensor::ones(h, DType::F32, &device).unwrap(),
            );
            t.insert("self_attn.q_proj.weight".to_string(), w(q, h));
            t.insert("self_attn.k_proj.weight".to_string(), w(kv, h));
            t.insert("self_attn.v_proj.weight".to_string(), w(kv, h));
            t.insert("self_attn.o_proj.weight".to_string(), w(h, q));
            t.insert("mlp.gate_proj.weight".to_string(), w(inter, h));
            t.insert("mlp.up_proj.weight".to_string(), w(inter, h));
            t.insert("mlp.down_proj.weight".to_string(), w(h, inter));
            t
        };

        // One weight map, used for both blocks. `Tensor::randn` draws fresh
        // entropy each call, so loading twice would give the two blocks
        // different q_proj/k_proj/… and any output difference below would be
        // attributable to the weights rather than to the norms.
        let base = base_weights();

        // A Llama-style checkpoint: no head norms, nothing to apply.
        let plain = ShardBlock::load(
            VarBuilder::from_tensors(base.clone(), DType::F32, &device),
            &cfg,
        )
        .expect("a checkpoint without head norms must load");
        assert!(plain.q_norm.is_none(), "absent q_norm stays absent");
        assert!(plain.k_norm.is_none(), "absent k_norm stays absent");

        // A Qwen3-style checkpoint: the norms load, and change the output —
        // loading them without applying them would be the same silent
        // degradation as not loading them at all.
        let mut with_norms = base;
        with_norms.insert(
            "self_attn.q_norm.weight".to_string(),
            Tensor::ones(hd, DType::F32, &device).unwrap(),
        );
        with_norms.insert(
            "self_attn.k_norm.weight".to_string(),
            Tensor::ones(hd, DType::F32, &device).unwrap(),
        );
        let qwen3 = ShardBlock::load(
            VarBuilder::from_tensors(with_norms, DType::F32, &device),
            &cfg,
        )
        .expect("a checkpoint with head norms must load");
        assert!(qwen3.q_norm.is_some(), "q_norm is loaded when present");
        assert!(qwen3.k_norm.is_some(), "k_norm is loaded when present");

        let rope = RopeCache::new(&cfg, &device).unwrap();
        let x = Tensor::randn(0f32, 1.0, (1, 3, h), &device).unwrap();
        let y_plain = plain.forward(&x, 0, &mut None, &rope).unwrap();
        let y_qwen3 = qwen3.forward(&x, 0, &mut None, &rope).unwrap();
        let diff = (y_plain - y_qwen3)
            .unwrap()
            .abs()
            .unwrap()
            .max_all()
            .unwrap()
            .to_scalar::<f32>()
            .unwrap();
        assert!(diff > 0.0, "the head norms must reach the forward pass");
    }

    /// #301: a prompt sent as chunks gives the same output as one step. The
    /// second chunk is several tokens at `seq_pos` 2 against a cache of 5, so
    /// it needs the mask's `seq_pos` offset.
    #[cfg(not(feature = "flash-attn"))]
    #[test]
    fn chunked_prefill_matches_one_step() {
        let device = Device::Cpu;
        let (cfg, block) = test_block(&device);
        let rope = RopeCache::new(&cfg, &device).unwrap();
        let x = Tensor::randn(0f32, 1.0, (1, 5, cfg.hidden_dim), &device).unwrap();

        let mut kv = None;
        let whole = block.forward(&x, 0, &mut kv, &rope).unwrap();
        let mut kv = None;
        let a = block
            .forward(&x.narrow(1, 0, 2).unwrap(), 0, &mut kv, &rope)
            .unwrap();
        let b = block
            .forward(&x.narrow(1, 2, 3).unwrap(), 2, &mut kv, &rope)
            .unwrap();
        let chunked = Tensor::cat(&[&a, &b], 1).unwrap();

        let diff = (whole - chunked)
            .unwrap()
            .abs()
            .unwrap()
            .max_all()
            .unwrap()
            .to_scalar::<f32>()
            .unwrap();
        assert!(diff < 1e-4, "chunked prefill differs by {diff}");
    }

    /// A rewound session holds exactly the shorter cache, and the step
    /// replayed on it gives what it gave the first time.
    #[cfg(not(feature = "flash-attn"))]
    #[test]
    fn truncate_shortens_the_cache_and_resumes_exactly() {
        let device = Device::Cpu;
        let (cfg, block) = test_block(&device);
        let rope = RopeCache::new(&cfg, &device).unwrap();
        let x = Tensor::randn(0f32, 1.0, (1, 5, cfg.hidden_dim), &device).unwrap();
        let (a, b) = (x.narrow(1, 0, 3).unwrap(), x.narrow(1, 3, 2).unwrap());

        let mut s = Session::new(1, KvLedger::new(1, 0, 1));
        block.forward(&a, 0, &mut s.kv[0], &rope).unwrap();
        s.ledger.fold(0, 3, &[1; 32]);
        let at3 = s.ledger.digest();
        let first = block.forward(&b, 3, &mut s.kv[0], &rope).unwrap();
        s.ledger.fold(3, 2, &[2; 32]);
        assert_eq!(s.kv[0].as_ref().unwrap().0.dim(2).unwrap(), 5);

        s.truncate(3).unwrap();
        let (k, v) = s.kv[0].as_ref().unwrap();
        assert_eq!((k.dim(2).unwrap(), v.dim(2).unwrap()), (3, 3));
        assert_eq!((s.ledger.next_pos(), s.ledger.digest()), (3, at3));

        let again = block.forward(&b, 3, &mut s.kv[0], &rope).unwrap();
        let diff = (first - again)
            .unwrap()
            .abs()
            .unwrap()
            .max_all()
            .unwrap()
            .to_scalar::<f32>()
            .unwrap();
        assert!(diff < 1e-6, "replay after rewind differs by {diff}");

        s.truncate(0).unwrap();
        assert!(s.kv[0].is_none());
        assert_eq!(s.ledger.next_pos(), 0);
    }

    /// One block with hidden 40, 4 heads of 8 (not 10), 2 KV heads: q_dim 32,
    /// kv_dim 16.
    #[cfg(not(feature = "flash-attn"))]
    fn test_block(device: &Device) -> (ShardConfig, ShardBlock) {
        let device = device.clone();
        let cfg = ShardConfig {
            num_total_blocks: 1,
            hidden_dim: 40,
            num_heads: 4,
            num_kv_heads: 2,
            head_dim: 8,
            intermediate_dim: 64,
            vocab_size: 16,
            rope_theta: 10000.0,
            max_seq_len: 16,
            rms_norm_eps: 1e-5,
            dtype: DType::F32,
        };
        let (h, q, kv, inter) = (40, 32, 16, 64);
        let w =
            |rows: usize, cols: usize| Tensor::randn(0f32, 0.02, (rows, cols), &device).unwrap();
        let mut t = std::collections::HashMap::new();
        t.insert(
            "input_layernorm.weight".to_string(),
            Tensor::ones(h, DType::F32, &device).unwrap(),
        );
        t.insert(
            "post_attention_layernorm.weight".to_string(),
            Tensor::ones(h, DType::F32, &device).unwrap(),
        );
        t.insert("self_attn.q_proj.weight".to_string(), w(q, h));
        t.insert("self_attn.k_proj.weight".to_string(), w(kv, h));
        t.insert("self_attn.v_proj.weight".to_string(), w(kv, h));
        t.insert("self_attn.o_proj.weight".to_string(), w(h, q));
        t.insert("mlp.gate_proj.weight".to_string(), w(inter, h));
        t.insert("mlp.up_proj.weight".to_string(), w(inter, h));
        t.insert("mlp.down_proj.weight".to_string(), w(h, inter));
        let vb = VarBuilder::from_tensors(t, DType::F32, &device);

        let block = ShardBlock::load(vb, &cfg).expect("block with head_dim 8 must load");
        (cfg, block)
    }
}
