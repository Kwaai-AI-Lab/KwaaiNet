//! MLX-based TransformerShard — Apple Silicon optimized inference.
//!
//! Uses Apple's MLX framework (via mlx-rs) for unified memory, lazy evaluation,
//! and automatic kernel fusion.
//!
//! Compiled only with `--features mlx` on Apple Silicon (`cfg(mlx)`).

use crate::error::{InferenceError, InferenceResult};
use crate::kv::{plan_step, KvLedger, KvLimits, KvPlan, KvSession, KvState, KvStep, KvTable};
use crate::tokenizer::BpeTokenizer;
use mlx_rs::module::Module;
use mlx_rs::ops::indexing::IndexOp;
use mlx_rs::{nn, Array};
use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{info, warn};

fn err(msg: impl std::fmt::Display) -> InferenceError {
    InferenceError::InferenceFailed(msg.to_string())
}
fn load_err(msg: impl std::fmt::Display) -> InferenceError {
    InferenceError::ModelLoadError(msg.to_string())
}

/// View little-endian bytes as `T`s in place; copies only if unaligned or big-endian.
fn le_elems<T: Copy, const N: usize>(bytes: &[u8], from_le: fn([u8; N]) -> T) -> Cow<'_, [T]> {
    if cfg!(target_endian = "little") && bytes.as_ptr().align_offset(std::mem::align_of::<T>()) == 0
    {
        // SAFETY: aligned, in bounds, and T is a plain numeric type with no invalid bit patterns.
        let n = bytes.len() / N;
        return Cow::Borrowed(unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast(), n) });
    }
    Cow::Owned(
        bytes
            .chunks_exact(N)
            .map(|c| from_le(c.try_into().unwrap()))
            .collect(),
    )
}

/// One safetensors view into a fresh, contiguous MLX f16 array.
///
/// The file is mmapped, so the only CPU copy is the one MLX makes from the
/// element slice — no whole-file read and no f32 detour.
fn load_tensor(shards: &[safetensors::SafeTensors<'_>], name: &str) -> InferenceResult<Array> {
    let view = shards
        .iter()
        .find_map(|st| st.tensor(name).ok())
        .ok_or_else(|| load_err(format!("tensor '{name}' not found")))?;
    let shape: Vec<i32> = view
        .shape()
        .iter()
        .map(|&d| i32::try_from(d).map_err(|_| load_err(format!("{name}: dim {d} exceeds i32"))))
        .collect::<InferenceResult<_>>()?;
    let bytes = view.data();
    let to_f16 = |a: Array| {
        a.as_dtype(mlx_rs::Dtype::Float16)
            .map_err(|e| load_err(format!("{name} to f16: {e}")))
    };
    let arr = match view.dtype() {
        safetensors::Dtype::F16 => {
            Array::from_slice(&le_elems(bytes, half::f16::from_le_bytes), &shape)
        }
        safetensors::Dtype::BF16 => to_f16(Array::from_slice(
            &le_elems(bytes, half::bf16::from_le_bytes),
            &shape,
        ))?,
        safetensors::Dtype::F32 => to_f16(Array::from_slice(
            &le_elems(bytes, f32::from_le_bytes),
            &shape,
        ))?,
        other => return Err(load_err(format!("{name}: unsupported dtype {other:?}"))),
    };
    arr.eval()
        .map_err(|e| load_err(format!("{name} eval: {e}")))?;
    Ok(arr)
}
fn set_linear(
    l: &mut nn::Linear,
    s: &[safetensors::SafeTensors<'_>],
    p: &str,
) -> InferenceResult<()> {
    *l.weight = load_tensor(s, &format!("{p}.weight"))?; // eval'd + F16 by load_tensor
    Ok(())
}
fn set_rms(
    n: &mut nn::RmsNorm,
    s: &[safetensors::SafeTensors<'_>],
    p: &str,
) -> InferenceResult<()> {
    *n.weight = load_tensor(s, &format!("{p}.weight"))?;
    Ok(())
}

#[derive(Clone)]
pub struct MlxShardConfig {
    pub num_total_blocks: usize,
    pub hidden_dim: usize,
    pub num_heads: usize,
    pub num_kv_heads: usize,
    pub head_dim: usize,
    pub intermediate_dim: usize,
    pub vocab_size: usize,
    pub rope_theta: f64,
    pub rms_norm_eps: f64,
}

struct MlxAttention {
    q_proj: nn::Linear,
    k_proj: nn::Linear,
    v_proj: nn::Linear,
    o_proj: nn::Linear,
    // Pre-transposed weight matrices — avoids lazy .t() per forward call
    q_wt: Array,
    k_wt: Array,
    v_wt: Array,
    o_wt: Array,
    rope: nn::Rope,
    n_heads: i32,
    n_kv_heads: i32,
    head_dim: i32,
}
impl MlxAttention {
    fn new(c: &MlxShardConfig) -> InferenceResult<Self> {
        let h = c.hidden_dim as i32;
        let q = (c.num_heads * c.head_dim) as i32;
        let kv = (c.num_kv_heads * c.head_dim) as i32;
        Ok(Self {
            q_proj: nn::Linear::new(h, q).map_err(load_err)?,
            k_proj: nn::Linear::new(h, kv).map_err(load_err)?,
            v_proj: nn::Linear::new(h, kv).map_err(load_err)?,
            o_proj: nn::Linear::new(q, h).map_err(load_err)?,
            rope: {
                let mut r = nn::Rope::new(c.head_dim as i32);
                r.base = c.rope_theta as f32;
                r
            },
            q_wt: Array::from_slice::<f32>(&[0.0], &[1]),
            k_wt: Array::from_slice::<f32>(&[0.0], &[1]),
            v_wt: Array::from_slice::<f32>(&[0.0], &[1]),
            o_wt: Array::from_slice::<f32>(&[0.0], &[1]),
            n_heads: c.num_heads as i32,
            n_kv_heads: c.num_kv_heads as i32,
            head_dim: c.head_dim as i32,
        })
    }
    fn load_w(&mut self, s: &[safetensors::SafeTensors<'_>], p: &str) -> InferenceResult<()> {
        set_linear(&mut self.q_proj, s, &format!("{p}.q_proj"))?;
        set_linear(&mut self.k_proj, s, &format!("{p}.k_proj"))?;
        set_linear(&mut self.v_proj, s, &format!("{p}.v_proj"))?;
        set_linear(&mut self.o_proj, s, &format!("{p}.o_proj"))?;
        self.pretranspose()
    }
    /// Pre-transpose and materialize — eliminates lazy .t() per forward call.
    fn pretranspose(&mut self) -> InferenceResult<()> {
        self.q_wt = self.q_proj.weight.as_ref().t();
        self.q_wt.eval().map_err(load_err)?;
        self.k_wt = self.k_proj.weight.as_ref().t();
        self.k_wt.eval().map_err(load_err)?;
        self.v_wt = self.v_proj.weight.as_ref().t();
        self.v_wt.eval().map_err(load_err)?;
        self.o_wt = self.o_proj.weight.as_ref().t();
        self.o_wt.eval().map_err(load_err)?;
        Ok(())
    }
    fn forward(
        &mut self,
        x: &Array,
        kv: &mut Option<KvCache>,
        sp: usize,
    ) -> InferenceResult<Array> {
        let (b, s) = (x.shape()[0], x.shape()[1]);

        // QKV projections using pre-transposed weights
        let q = x.matmul(&self.q_wt).map_err(err)?;
        let k = x.matmul(&self.k_wt).map_err(err)?;
        let v = x.matmul(&self.v_wt).map_err(err)?;

        // Reshape to [b, seq, n_heads, head_dim]
        let q = q
            .reshape(&[b, s, self.n_heads, self.head_dim])
            .map_err(err)?;
        let k = k
            .reshape(&[b, s, self.n_kv_heads, self.head_dim])
            .map_err(err)?;
        let v = v
            .reshape(&[b, s, self.n_kv_heads, self.head_dim])
            .map_err(err)?;

        // Attention runs on [b, heads, seq, head_dim] — and so must RoPE.
        // `fast::rope` takes the *second-to-last* axis as the sequence position
        // (see `test_rope_position_axis`), so rotating the [b, seq, heads, dim]
        // layout encodes every token by its head index instead of its position:
        // plausible-looking logits, wrong answer. Transpose first, then rotate.
        let q = q.transpose_axes(&[0, 2, 1, 3]).map_err(err)?;
        let k = k.transpose_axes(&[0, 2, 1, 3]).map_err(err)?;
        let v = v.transpose_axes(&[0, 2, 1, 3]).map_err(err)?;

        // fast::rope — optimized Metal kernel
        let q = mlx_rs::fast::rope(
            &q,
            self.head_dim,
            false,
            Some(self.rope.base),
            1.0,
            sp as i32,
            None,
        )
        .map_err(err)?;
        let k = mlx_rs::fast::rope(
            &k,
            self.head_dim,
            false,
            Some(self.rope.base),
            1.0,
            sp as i32,
            None,
        )
        .map_err(err)?;

        let (k, v) = KvCache::append(kv, &k, &v)?;

        // fast::scaled_dot_product_attention — fused Metal kernel
        // Handles GQA (different Q vs KV head counts) internally
        let scale = (self.head_dim as f32).sqrt().recip();
        let mask = if s > 1 {
            Some(mlx_rs::fast::ScaledDotProductAttentionMask::Causal)
        } else {
            None
        };
        let ao = mlx_rs::fast::scaled_dot_product_attention(&q, &k, &v, scale, mask, None)
            .map_err(err)?;

        // Merge heads → [b, seq, hidden]
        let ao = ao
            .transpose_axes(&[0, 2, 1, 3])
            .map_err(err)?
            .reshape(&[b, s, self.n_heads * self.head_dim])
            .map_err(err)?;

        // Output projection
        ao.matmul(&self.o_wt).map_err(err)
    }
}

struct MlxBlock {
    in_n: nn::RmsNorm,
    attn: MlxAttention,
    post_n: nn::RmsNorm,
    gate: nn::Linear,
    up: nn::Linear,
    down: nn::Linear,
    gate_wt: Array,
    up_wt: Array,
    down_wt: Array,
}
impl MlxBlock {
    fn new(c: &MlxShardConfig) -> InferenceResult<Self> {
        let (h, i) = (c.hidden_dim as i32, c.intermediate_dim as i32);
        Ok(Self {
            in_n: {
                let mut n = nn::RmsNorm::new(h).map_err(load_err)?;
                n.eps = c.rms_norm_eps as f32;
                n
            },
            attn: MlxAttention::new(c)?,
            post_n: {
                let mut n = nn::RmsNorm::new(h).map_err(load_err)?;
                n.eps = c.rms_norm_eps as f32;
                n
            },
            gate: nn::Linear::new(h, i).map_err(load_err)?,
            up: nn::Linear::new(h, i).map_err(load_err)?,
            down: nn::Linear::new(i, h).map_err(load_err)?,
            gate_wt: Array::from_slice::<f32>(&[0.0], &[1]),
            up_wt: Array::from_slice::<f32>(&[0.0], &[1]),
            down_wt: Array::from_slice::<f32>(&[0.0], &[1]),
        })
    }
    fn load_w(&mut self, s: &[safetensors::SafeTensors<'_>], i: usize) -> InferenceResult<()> {
        let p = format!("model.layers.{i}");
        set_rms(&mut self.in_n, s, &format!("{p}.input_layernorm"))?;
        self.attn.load_w(s, &format!("{p}.self_attn"))?;
        set_rms(
            &mut self.post_n,
            s,
            &format!("{p}.post_attention_layernorm"),
        )?;
        set_linear(&mut self.gate, s, &format!("{p}.mlp.gate_proj"))?;
        set_linear(&mut self.up, s, &format!("{p}.mlp.up_proj"))?;
        set_linear(&mut self.down, s, &format!("{p}.mlp.down_proj"))?;
        self.gate_wt = self.gate.weight.as_ref().t();
        self.gate_wt.eval().map_err(load_err)?;
        self.up_wt = self.up.weight.as_ref().t();
        self.up_wt.eval().map_err(load_err)?;
        self.down_wt = self.down.weight.as_ref().t();
        self.down_wt.eval().map_err(load_err)?;
        Ok(())
    }
    fn forward(
        &mut self,
        x: &Array,
        kv: &mut Option<KvCache>,
        sp: usize,
    ) -> InferenceResult<Array> {
        // fast::rms_norm — optimized Metal kernel
        let n = mlx_rs::fast::rms_norm(x, Some(self.in_n.weight.as_ref()), self.in_n.eps)
            .map_err(err)?;
        let a = self.attn.forward(&n, kv, sp)?;
        let x = x.add(&a).map_err(err)?;
        let n = mlx_rs::fast::rms_norm(&x, Some(self.post_n.weight.as_ref()), self.post_n.eps)
            .map_err(err)?;
        // SwiGLU MLP with pre-transposed weights
        let g = nn::silu(&n.matmul(&self.gate_wt).map_err(err)?).map_err(err)?;
        let f = g
            .multiply(&n.matmul(&self.up_wt).map_err(err)?)
            .map_err(err)?;
        let f = f.matmul(&self.down_wt).map_err(err)?;
        x.add(&f).map_err(err)
    }
}

// ── Compiled block forward (pure function for transforms::compile) ───────────

/// Global config for compiled block forward (set once at model load).
/// Using statics because compile() requires Copy + 'static function.
static BLOCK_CFG: std::sync::OnceLock<(i32, i32, i32, f32, f32)> = std::sync::OnceLock::new();

/// Pure function for one transformer block. All state passed as arrays.
/// Config (n_heads, n_kv_heads, head_dim, rope_base, eps) read from global.
///
/// inputs[0]  = x, [1] = kv_k, [2] = kv_v,
/// [3] = in_norm_w, [4] = post_norm_w,
/// [5..8] = q/k/v/o_wt, [9..11] = gate/up/down_wt,
/// [12] = seq_pos_arr (single i32 value)
fn compiled_block_forward(inputs: &[Array]) -> Result<Vec<Array>, mlx_rs::error::Exception> {
    let &(n_heads, n_kv_heads, head_dim, rope_base, eps) = BLOCK_CFG.get().unwrap();
    let x = &inputs[0];
    let kv_k = &inputs[1];
    let kv_v = &inputs[2];

    let (b, s) = (x.shape()[0], x.shape()[1]);

    // Attention
    let n = mlx_rs::fast::rms_norm(x, Some(&inputs[3]), eps)?;
    let q = n.matmul(&inputs[5])?.reshape(&[b, s, n_heads, head_dim])?;
    let k = n
        .matmul(&inputs[6])?
        .reshape(&[b, s, n_kv_heads, head_dim])?;
    let v = n
        .matmul(&inputs[7])?
        .reshape(&[b, s, n_kv_heads, head_dim])?;

    // RoPE — seq_pos extracted from input array (can't use .item() in compiled fn)
    // For compiled functions, offset must be passed as a constant or via the array itself.
    // Workaround: don't use fast::rope inside compiled fn; use the nn::Rope module approach
    // which handles offset internally. For now, pass offset=0 and rely on KV-cache position.
    let q = mlx_rs::fast::rope(&q, head_dim, false, Some(rope_base), 1.0, 0, None)?;
    let k = mlx_rs::fast::rope(&k, head_dim, false, Some(rope_base), 1.0, 0, None)?;

    // KV-cache concat
    let has_cache = kv_k.ndim() == 4;
    let (k, v) = if has_cache {
        (
            mlx_rs::ops::concatenate(&[kv_k, &k], 1)?,
            mlx_rs::ops::concatenate(&[kv_v, &v], 1)?,
        )
    } else {
        (k, v)
    };

    // SDPA
    let q = q.transpose_axes(&[0, 2, 1, 3])?;
    let kt = k.transpose_axes(&[0, 2, 1, 3])?;
    let vt = v.transpose_axes(&[0, 2, 1, 3])?;
    let scale = (head_dim as f32).sqrt().recip();
    let ao = mlx_rs::fast::scaled_dot_product_attention(
        &q,
        &kt,
        &vt,
        scale,
        if s > 1 {
            Some(mlx_rs::fast::ScaledDotProductAttentionMask::Causal)
        } else {
            None
        },
        None,
    )?;
    let ao = ao
        .transpose_axes(&[0, 2, 1, 3])?
        .reshape(&[b, s, n_heads * head_dim])?;
    let x = x.add(&ao.matmul(&inputs[8])?)?;

    // MLP
    let n = mlx_rs::fast::rms_norm(&x, Some(&inputs[4]), eps)?;
    let g = mlx_rs::nn::silu(&n.matmul(&inputs[9])?)?;
    let x_out = x.add(&g.multiply(&n.matmul(&inputs[10])?)?.matmul(&inputs[11])?)?;

    Ok(vec![x_out, k, v])
}

/// KV buffers grow by this many positions, as mlx-lm's `KVCache` does.
const KV_STEP: i32 = 256;

/// One block's KV cache: buffers with spare capacity, filled to `len`.
/// Appending writes in place, so a decode step costs O(1) in context length
/// instead of re-concatenating the whole cache (#355).
#[derive(Clone)]
struct KvCache {
    k: Array,
    v: Array,
    len: i32,
}
impl KvCache {
    /// Append `[b, heads, s, dim]` K/V and return views of the filled cache.
    fn append(slot: &mut Option<KvCache>, k: &Array, v: &Array) -> InferenceResult<(Array, Array)> {
        use mlx_rs::ops::indexing::TryIndexMutOp;
        let s = k.shape()[2];
        let mut c = match slot.take() {
            Some(c) if c.len + s <= c.k.shape()[2] => c,
            old => {
                let len = old.as_ref().map_or(0, |c| c.len);
                let cap = (len + s + KV_STEP - 1) / KV_STEP * KV_STEP;
                let grow = |cur: Option<&Array>, new: &Array| -> InferenceResult<Array> {
                    let sh = new.shape();
                    let z =
                        mlx_rs::ops::zeros_dtype(&[sh[0], sh[1], cap - len, sh[3]], new.dtype())
                            .map_err(err)?;
                    match cur {
                        Some(a) => {
                            let a = a.index((.., .., ..len, ..));
                            mlx_rs::ops::concatenate(&[&a, &z], 2).map_err(err)
                        }
                        None => Ok(z),
                    }
                };
                KvCache {
                    k: grow(old.as_ref().map(|c| &c.k), k)?,
                    v: grow(old.as_ref().map(|c| &c.v), v)?,
                    len,
                }
            }
        };
        let end = c.len + s;
        c.k.try_index_mut((.., .., c.len..end, ..), k)
            .map_err(err)?;
        c.v.try_index_mut((.., .., c.len..end, ..), v)
            .map_err(err)?;
        c.len = end;
        let views = (
            c.k.index((.., .., ..end, ..)),
            c.v.index((.., .., ..end, ..)),
        );
        *slot = Some(c);
        Ok(views)
    }
}

struct MlxSession {
    kv: Vec<Option<KvCache>>,
    ledger: KvLedger,
}
impl KvSession for MlxSession {
    fn ledger(&self) -> &KvLedger {
        &self.ledger
    }
}
impl MlxSession {
    fn new(n: usize, ledger: KvLedger) -> Self {
        Self {
            kv: vec![None; n],
            ledger,
        }
    }
    /// Cut every block's cache back to `len` positions. The uncompiled path
    /// keeps its buffers unless that leaves over `KV_STEP` of slack; the
    /// compiled one caches exact-size `[b, seq, heads, dim]` arrays.
    fn truncate(&mut self, len: usize, compiled: bool) {
        let n = len as i32;
        for c in &mut self.kv {
            *c = match c.take() {
                Some(c) if n > 0 && compiled => Some(KvCache {
                    k: c.k.index((.., ..n, .., ..)),
                    v: c.v.index((.., ..n, .., ..)),
                    len: n,
                }),
                // Over a step of slack, cut to size: the next append then
                // regrows into a fresh buffer and the large one is freed.
                Some(c) if n > 0 && c.k.shape()[2] - n > KV_STEP => Some(KvCache {
                    k: c.k.index((.., .., ..n, ..)),
                    v: c.v.index((.., .., ..n, ..)),
                    len: n,
                }),
                Some(c) if n > 0 => Some(KvCache {
                    len: n.min(c.len),
                    ..c
                }),
                _ => None,
            };
        }
        self.ledger.rewind(len as u32);
    }
}

/// How much freed memory MLX may keep for reuse, by default.
///
/// MLX's own default is about 0.95 × RAM, so a shard's footprint only ever
/// grew (#341). A step's temporaries are reused from the cache; what is over
/// the limit goes back to the OS. `KWAAINET_MLX_CACHE_MB` overrides it.
pub const DEFAULT_MLX_CACHE_MB: usize = 512;

fn mlx_cache_limit_mb() -> usize {
    let Ok(v) = std::env::var("KWAAINET_MLX_CACHE_MB") else {
        return DEFAULT_MLX_CACHE_MB;
    };
    v.trim().parse().unwrap_or_else(|_| {
        warn!("KWAAINET_MLX_CACHE_MB={v:?} is not a number of MB; using {DEFAULT_MLX_CACHE_MB}");
        DEFAULT_MLX_CACHE_MB
    })
}

/// MLX's active and cached memory, for the log.
fn memory_report() -> String {
    let mb = |r: mlx_rs::error::Result<usize>| r.map_or(-1, |b| (b >> 20) as i64);
    format!(
        "active {} MB, cached {} MB",
        mb(mlx_rs::memory::active_memory()),
        mb(mlx_rs::memory::cache_memory())
    )
}

/// `KWAAINET_MLX_COMPILE=1` opts into the compiled block forward.
fn compiled_forward() -> bool {
    std::env::var("KWAAINET_MLX_COMPILE").as_deref() == Ok("1")
}

pub struct MlxTransformerShard {
    embedding: Option<nn::Embedding>,
    blocks: Vec<MlxBlock>,
    norm: Option<nn::RmsNorm>,
    lm_head_wt: Option<Array>,
    pub tokenizer: BpeTokenizer,
    pub start_block: usize,
    pub end_block: usize,
    pub cfg: MlxShardConfig,
    sessions: Arc<Mutex<KvTable<MlxSession>>>,
}

/// Handle on a shard's session table that outlives any lock on the shard itself.
#[derive(Clone)]
pub struct MlxSessions(Arc<Mutex<KvTable<MlxSession>>>);
impl MlxSessions {
    fn lock(&self) -> std::sync::MutexGuard<'_, KvTable<MlxSession>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
    /// Evict idle sessions. Never contends with a forward:
    /// `run_blocks` takes its session out of the table while it runs.
    ///
    /// An evicted session's KV goes back to MLX's buffer cache (up to the
    /// cache limit), not to the OS, so the cache is cleared here: otherwise
    /// the footprint stays up after a long conversation ends (#341).
    pub fn gc(&self) {
        let gone = self.lock().gc();
        if gone > 0 {
            if let Err(e) = mlx_rs::memory::clear_cache() {
                warn!("MLX GC: clear_cache failed: {e}");
            }
            info!("MLX GC: {gone} — {}", memory_report());
        }
    }
    /// Set the idle timeout and session cap.
    pub fn set_limits(&self, limits: KvLimits) {
        self.lock().set_limits(limits);
    }
}

impl MlxTransformerShard {
    pub fn load(
        st_paths: &[&Path],
        cfg_path: &Path,
        start: usize,
        end: usize,
    ) -> InferenceResult<Self> {
        ensure_metallib()?;
        // Process-wide, and set before the weights load so their temporaries
        // are held to it too; a shard process holds one shard.
        let cache_mb = mlx_cache_limit_mb();
        mlx_rs::memory::set_cache_limit(cache_mb << 20).map_err(load_err)?;
        #[derive(serde::Deserialize)]
        struct Hf {
            num_hidden_layers: usize,
            hidden_size: usize,
            num_attention_heads: usize,
            num_key_value_heads: Option<usize>,
            intermediate_size: usize,
            vocab_size: usize,
            #[serde(default = "dtheta")]
            rope_theta: f64,
            rms_norm_eps: f64,
        }
        fn dtheta() -> f64 {
            10000.0
        }
        let cfg_json = std::fs::read_to_string(cfg_path).map_err(load_err)?;
        // Flatten first: a Gemma-4 (and any other nested-config model) keeps
        // every one of these fields under `text_config`, so deserialising the
        // raw file failed outright with "missing field num_hidden_layers" —
        // the MLX backend could not load any model the candle backend can.
        let flat = crate::hf_flat_config(&cfg_json).map_err(load_err)?;
        let hf: Hf = serde_json::from_value(flat).map_err(load_err)?;
        let c = MlxShardConfig {
            num_total_blocks: hf.num_hidden_layers,
            hidden_dim: hf.hidden_size,
            num_heads: hf.num_attention_heads,
            num_kv_heads: hf.num_key_value_heads.unwrap_or(hf.num_attention_heads),
            head_dim: crate::shard::config_head_dim(
                &cfg_json,
                hf.hidden_size,
                hf.num_attention_heads,
            )?,
            intermediate_dim: hf.intermediate_size,
            vocab_size: hf.vocab_size,
            rope_theta: hf.rope_theta,
            rms_norm_eps: hf.rms_norm_eps,
        };
        info!(
            "MLX: Loading [{start}..{end}) of {}: h={} heads={}({} kv)",
            c.num_total_blocks, c.hidden_dim, c.num_heads, c.num_kv_heads
        );
        // mmap, as candle does: a 16-block shard must not page in every file.
        let maps: Vec<memmap2::Mmap> = st_paths
            .iter()
            .map(|p| {
                let f = std::fs::File::open(p)
                    .map_err(|e| load_err(format!("{}: {e}", p.display())))?;
                // SAFETY: the snapshot is read-only for the life of the mapping.
                unsafe { memmap2::Mmap::map(&f) }
                    .map_err(|e| load_err(format!("{}: {e}", p.display())))
            })
            .collect::<InferenceResult<_>>()?;
        let shards: Vec<safetensors::SafeTensors<'_>> = maps
            .iter()
            .map(|d| safetensors::SafeTensors::deserialize(d).map_err(load_err))
            .collect::<InferenceResult<_>>()?;
        let (is_f, is_l) = (start == 0, end == c.num_total_blocks);
        let embedding = if is_f {
            info!("  MLX: embedding");
            let mut e =
                nn::Embedding::new(c.vocab_size as i32, c.hidden_dim as i32).map_err(load_err)?;
            *e.weight = load_tensor(&shards, "model.embed_tokens.weight")?;
            Some(e)
        } else {
            None
        };
        let mut blocks = Vec::with_capacity(end - start);
        for i in start..end {
            info!("  MLX: block {i}");
            let mut b = MlxBlock::new(&c)?;
            b.load_w(&shards, i)?;
            blocks.push(b);
        }
        let (norm, lm_head_wt) = if is_l {
            info!("  MLX: norm+lm_head");
            let mut n = {
                let mut x = nn::RmsNorm::new(c.hidden_dim as i32).map_err(load_err)?;
                x.eps = c.rms_norm_eps as f32;
                x
            };
            set_rms(&mut n, &shards, "model.norm")?;
            let mut l =
                nn::Linear::new(c.hidden_dim as i32, c.vocab_size as i32).map_err(load_err)?;
            set_linear(&mut l, &shards, "lm_head")?;
            let lwt = l.weight.as_ref().t();
            lwt.eval().map_err(load_err)?;
            (Some(n), Some(lwt))
        } else {
            (None, None)
        };
        let tok = BpeTokenizer::from_file(
            &cfg_path
                .parent()
                .unwrap_or(Path::new("."))
                .join("tokenizer.json"),
        )?;
        // Diagnostic: check dtype and do a test matmul to verify GPU works
        if is_f {
            let emb_dtype = embedding.as_ref().unwrap().weight.dtype();
            info!("MLX: embedding dtype={:?}", emb_dtype);
        }
        if !blocks.is_empty() {
            let w_dtype = blocks[0].gate.weight.dtype();
            info!(
                "MLX: gate_proj weight dtype={:?} shape={:?}",
                w_dtype,
                blocks[0].gate.weight.shape()
            );
            // Quick matmul test
            let test_data = vec![1.0f32; c.hidden_dim];
            let test_in = Array::from_slice::<f32>(&test_data, &[1, c.hidden_dim as i32])
                .as_dtype(mlx_rs::Dtype::Float16)
                .map_err(load_err)?;
            let t = Instant::now();
            let _ = blocks[0].gate.forward(&test_in).map_err(load_err)?;
            let _ = test_in.eval();
            info!(
                "MLX: test matmul [{},{}] took {:.1}ms",
                c.hidden_dim,
                c.intermediate_dim,
                t.elapsed().as_secs_f64() * 1e3
            );
        }
        // Test actual model weight matmul speed (weights already eval'd by load_tensor)
        if !blocks.is_empty() {
            let w = &blocks[0].gate.weight;
            eprintln!(
                "[DIAG] gate weight dtype={:?} shape={:?}",
                w.dtype(),
                w.shape()
            );
            let test_data = vec![1.0f32; c.hidden_dim];
            let x = Array::from_slice::<f32>(&test_data, &[1, c.hidden_dim as i32])
                .as_dtype(mlx_rs::Dtype::Float16)
                .map_err(load_err)?;
            // Warm up
            let wt = w.as_ref().transpose_axes(&[1, 0]).map_err(load_err)?;
            let _ = x.matmul(&wt).map_err(load_err)?.eval();
            // Timed
            let t = Instant::now();
            let y = x.matmul(&wt).map_err(load_err)?;
            y.eval().map_err(load_err)?;
            eprintln!(
                "[DIAG] model weight matmul: {:.1}ms",
                t.elapsed().as_secs_f64() * 1e3
            );
        }
        // Enable MLX global compilation — caches compiled graphs automatically
        mlx_rs::transforms::compile::enable_compile();
        let compiled = std::env::var("KWAAINET_MLX_COMPILE").as_deref() == Ok("1");
        info!(
            "MLX: Shard [{start}..{end}) ready — emb={is_f} head={is_l} compiled={compiled} \
             cache_limit={cache_mb} MB, {}",
            memory_report()
        );
        Ok(Self {
            embedding,
            blocks,
            norm,
            lm_head_wt,
            tokenizer: tok,
            start_block: start,
            end_block: end,
            cfg: c,
            sessions: Arc::new(Mutex::new(KvTable::default())),
        })
    }
    pub fn is_first(&self) -> bool {
        self.start_block == 0
    }
    pub fn is_last(&self) -> bool {
        self.end_block == self.cfg.num_total_blocks
    }
    pub fn sessions(&self) -> MlxSessions {
        MlxSessions(self.sessions.clone())
    }
    pub fn gc_sessions(&self) {
        self.sessions().gc()
    }
    /// Take the session out of the table for a step of `len` tokens at `sp`,
    /// refusing one that does not fit it (the session stays as it was). A
    /// forward that fails drops it: its KV cache is half-appended.
    fn take_session(
        &self,
        sid: u64,
        sp: usize,
        len: usize,
        step: &KvStep,
        compiled: bool,
    ) -> InferenceResult<MlxSession> {
        let sessions = self.sessions();
        let mut table = sessions.lock();
        let plan = plan_step(
            table.get(sid).map(|s| &s.ledger),
            sp as u32,
            len as u32,
            step.expect.as_ref(),
        )
        .map_err(err)?;
        let mut sess = match table.remove(sid) {
            Some(s) => s,
            None => MlxSession::new(
                self.blocks.len(),
                KvLedger::new(sid, self.start_block as u32, self.end_block as u32),
            ),
        };
        if let KvPlan::Rewind(to) = plan {
            sess.truncate(to as usize, compiled);
        }
        sess.ledger.fold(sp as u32, len as u32, &step.input);
        Ok(sess)
    }
    fn put_session(&self, sid: u64, sess: MlxSession) -> KvState {
        let sessions = self.sessions();
        let mut table = sessions.lock();
        let state = sess.ledger.state(&table.limits());
        table.insert(sid, sess);
        state
    }
    fn run_blocks(
        &mut self,
        mut x: Array,
        sp: usize,
        sid: u64,
        step: &KvStep,
    ) -> InferenceResult<(Array, KvState)> {
        // `compiled_block_forward` cannot read a traced scalar, so it ropes every
        // decode step at offset 0. The uncompiled path is the default;
        // KWAAINET_MLX_COMPILE=1 opts back in for A/B timing.
        let compiled = compiled_forward();
        if !compiled {
            let mut sess = self.take_session(sid, sp, x.shape()[1] as usize, step, false)?;
            for (i, b) in self.blocks.iter_mut().enumerate() {
                x = b.forward(&x, &mut sess.kv[i], sp)?;
            }
            x.eval().map_err(err)?;
            let state = self.put_session(sid, sess);
            return Ok((x, state));
        }

        // Set global config (once) for the compiled function
        BLOCK_CFG.get_or_init(|| {
            let b = &self.blocks[0];
            (
                b.attn.n_heads,
                b.attn.n_kv_heads,
                b.attn.head_dim,
                b.attn.rope.base,
                b.in_n.eps,
            )
        });

        // Compiled forward, cached per thread: mlx-rs's compiled closure is !Send.
        type CompiledFn = Box<dyn FnMut(&[Array]) -> Result<Vec<Array>, mlx_rs::error::Exception>>;
        thread_local! {
            // shapeless=true: don't recompile when input shapes change (KV-cache grows each token)
            static COMPILED_FN: std::cell::RefCell<CompiledFn> = std::cell::RefCell::new(Box::new(
                mlx_rs::transforms::compile::compile(compiled_block_forward, Some(true)),
            ));
        }

        let mut s = self.take_session(sid, sp, x.shape()[1] as usize, step, true)?;

        let empty_kv = Array::from_slice::<f32>(&[0.0], &[1]);

        for (i, b) in self.blocks.iter().enumerate() {
            let (kv_k, kv_v) = s.kv[i]
                .take()
                .map(|c| (c.k, c.v))
                .unwrap_or_else(|| (empty_kv.clone(), empty_kv.clone()));

            let inputs: Vec<Array> = vec![
                x.clone(),
                kv_k,
                kv_v,
                b.in_n.weight.as_ref().clone(),
                b.post_n.weight.as_ref().clone(),
                b.attn.q_wt.clone(),
                b.attn.k_wt.clone(),
                b.attn.v_wt.clone(),
                b.attn.o_wt.clone(),
                b.gate_wt.clone(),
                b.up_wt.clone(),
                b.down_wt.clone(),
            ];

            let out = COMPILED_FN.with_borrow_mut(|f| f(&inputs)).map_err(err)?;

            x = out[0].clone();
            s.kv[i] = Some(KvCache {
                k: out[1].clone(),
                v: out[2].clone(),
                len: out[1].shape()[1],
            });
        }

        x.eval().map_err(err)?;
        let state = self.put_session(sid, s);
        Ok((x, state))
    }
    /// **First node**: embed token IDs, run this shard's blocks, return hidden
    /// states `[1, seq_len, hidden_dim]`.
    ///
    /// Mirrors [`crate::TransformerShard::forward_first`] so a shard chain can
    /// mix Candle and MLX nodes.
    pub fn forward_first(
        &mut self,
        sid: u64,
        tids: &[u32],
        sp: usize,
        step: &KvStep,
    ) -> InferenceResult<(Array, KvState)> {
        let emb = self.embedding.as_mut().ok_or_else(|| {
            err("forward_first() called on a shard that does not hold the embedding (start_block != 0)")
        })?;
        let ids: Vec<i32> = tids.iter().map(|&i| i as i32).collect();
        let tok = Array::from_slice::<i32>(&ids, &[1, ids.len() as i32]);
        let h = emb.forward(&tok).map_err(err)?;
        self.run_blocks(h, sp, sid, step)
    }

    /// **Middle node**: hidden states in, this shard's blocks, hidden states out.
    pub fn forward_middle(
        &mut self,
        sid: u64,
        hidden: Array,
        sp: usize,
        step: &KvStep,
    ) -> InferenceResult<(Array, KvState)> {
        self.run_blocks(hidden, sp, sid, step)
    }

    /// **Last node**: hidden states in, run blocks, final RMSNorm + LM head,
    /// logits `[1, 1, vocab_size]` out.
    pub fn forward_last(
        &mut self,
        sid: u64,
        hidden: Array,
        sp: usize,
        step: &KvStep,
    ) -> InferenceResult<(Array, KvState)> {
        let (x, state) = self.run_blocks(hidden, sp, sid, step)?;
        let norm = self
            .norm
            .as_ref()
            .ok_or_else(|| err("forward_last() called on a shard that is not the last node"))?;
        let lm_wt = self
            .lm_head_wt
            .as_ref()
            .ok_or_else(|| err("no lm_head_wt"))?;
        let s = x.shape()[1];
        let xl = if s > 1 {
            x.index((.., (s - 1).., ..))
        } else {
            x
        };
        let xl = mlx_rs::fast::rms_norm(&xl, Some(norm.weight.as_ref()), norm.eps).map_err(err)?;
        let logits = xl.matmul(lm_wt).map_err(err)?;
        logits.eval().map_err(err)?;
        Ok((logits, state))
    }

    pub fn forward_full(
        &mut self,
        sid: u64,
        tids: &[u32],
        sp: usize,
        step: &KvStep,
    ) -> InferenceResult<(Array, KvState)> {
        let emb = self.embedding.as_mut().ok_or_else(|| err("no emb"))?;
        let t0 = Instant::now();
        let ids: Vec<i32> = tids.iter().map(|&i| i as i32).collect();
        let tok = Array::from_slice::<i32>(&ids, &[1, ids.len() as i32]);
        let h = emb.forward(&tok).map_err(err)?;
        let te = t0.elapsed();
        let t1 = Instant::now();
        let (x, state) = self.run_blocks(h, sp, sid, step)?;
        let tb = t1.elapsed();
        let norm = self.norm.as_ref().ok_or_else(|| err("no norm"))?;
        let lm_wt = self
            .lm_head_wt
            .as_ref()
            .ok_or_else(|| err("no lm_head_wt"))?;
        let t2 = Instant::now();
        let s = x.shape()[1];
        let xl = if s > 1 {
            x.index((.., (s - 1).., ..))
        } else {
            x
        };
        let xl = mlx_rs::fast::rms_norm(&xl, Some(norm.weight.as_ref()), norm.eps).map_err(err)?;
        let logits = xl.matmul(lm_wt).map_err(err)?;
        logits.eval().map_err(err)?;
        let th = t2.elapsed();
        eprintln!("[PERF-MLX] forward_full: {} tok, embed={:.1}ms blocks={:.0}ms head={:.1}ms total={:.0}ms",
            tids.len(), te.as_secs_f64()*1e3, tb.as_secs_f64()*1e3, th.as_secs_f64()*1e3, t0.elapsed().as_secs_f64()*1e3);
        Ok((logits, state))
    }
}

pub fn mlx_available() -> bool {
    if let Err(e) = ensure_metallib() {
        tracing::warn!("MLX unavailable: {e}");
        return false;
    }
    let a = Array::from_slice::<f32>(&[1.0, 2.0, 3.0], &[3]);
    let sum = a.sum(None).map_err(|e| e.to_string());
    match sum.and_then(|s| s.try_item_exact::<f32>().map_err(|e| e.to_string())) {
        Ok(s) => (s - 6.0).abs() < 0.01,
        Err(e) => {
            tracing::warn!("MLX unavailable: {e}");
            false
        }
    }
}

/// MLX is built for macOS 14 and weak-linked, so the binary also starts on 11–13;
/// there no MLX code may run.
pub fn os_supported() -> Result<(), String> {
    let mut buf = [0u8; 32];
    let mut len = buf.len();
    // SAFETY: buf/len describe a valid writable buffer; no new value is set.
    let rc = unsafe {
        sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let version = (rc == 0)
        .then(|| {
            String::from_utf8_lossy(&buf[..len])
                .trim_end_matches('\0')
                .to_owned()
        })
        .ok_or("cannot read the macOS version")?;
    supports_macos(&version)
}

fn supports_macos(version: &str) -> Result<(), String> {
    match version
        .split('.')
        .next()
        .and_then(|m| m.parse::<u32>().ok())
    {
        Some(major) if major >= 14 => Ok(()),
        _ => Err(format!(
            "MLX needs macOS 14 or later; this Mac runs {version}"
        )),
    }
}

extern "C" {
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        oldp: *mut std::ffi::c_void,
        oldlenp: *mut usize,
        newp: *mut std::ffi::c_void,
        newlen: usize,
    ) -> std::ffi::c_int;
}

/// Point MLX at the kernels embedded in this binary, unpacked once to
/// `$KWAAINET_HOME/mlx/`. Must run before the first MLX op; later calls are free.
pub fn ensure_metallib() -> InferenceResult<()> {
    os_supported().map_err(load_err)?;
    #[cfg(mlx_embedded_metallib)]
    {
        static INSTALLED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        INSTALLED
            .get_or_init(install_metallib)
            .clone()
            .map_err(load_err)
    }
    #[cfg(not(mlx_embedded_metallib))]
    Ok(())
}

#[cfg(mlx_embedded_metallib)]
fn install_metallib() -> Result<(), String> {
    static METALLIB: &[u8] = include_bytes!(env!("KWAAI_MLX_METALLIB"));
    const ID: &str = env!("KWAAI_MLX_METALLIB_ID");

    let home = std::env::var_os("KWAAINET_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".kwaainet")))
        .ok_or("neither KWAAINET_HOME nor HOME is set")?;
    let dir = home.join("mlx");
    let name = format!("mlx-{ID}.metallib");
    let path = dir.join(&name);
    let current = std::fs::metadata(&path).is_ok_and(|m| m.len() == METALLIB.len() as u64);
    if !current {
        let fail = |e: std::io::Error| format!("unpacking {}: {e}", path.display());
        std::fs::create_dir_all(&dir).map_err(fail)?;
        let tmp = dir.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&tmp, METALLIB).map_err(fail)?;
        std::fs::rename(&tmp, &path).map_err(fail)?;
        info!("MLX kernels unpacked to {}", path.display());
    }
    // ~140 MB each: drop other releases' kernels and unpacks abandoned mid-write.
    for old in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = old.file_name();
        let n = n.to_string_lossy();
        let stale_tmp = n.starts_with(".mlx-")
            && old
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 600));
        if stale_tmp || (n.starts_with("mlx-") && n.ends_with(".metallib") && n != name.as_str()) {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let path = path.to_str().ok_or("KWAAINET_HOME is not UTF-8")?;
    mlx_rs::metal::set_metallib_path(path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use crate::kv::KvLedger;
    use mlx_rs::module::Module;
    use mlx_rs::ops::indexing::IndexOp;
    use mlx_rs::Array;
    use std::time::Instant;

    #[test]
    fn mlx_runs_on_embedded_kernels() {
        assert!(super::mlx_available());
    }

    #[test]
    fn mlx_refuses_macos_before_14() {
        for v in ["11.7.10", "12.7", "13.6.1", "", "garbage"] {
            let e = super::supports_macos(v).unwrap_err();
            assert!(e.contains("macOS 14"), "{v}: {e}");
        }
        for v in ["14.0", "15.5", "27.2"] {
            assert!(super::supports_macos(v).is_ok(), "{v}");
        }
        assert!(super::os_supported().is_ok(), "this Mac runs 14+");
    }

    #[test]
    fn test_mlx_raw_matmul_speed() {
        // Raw matmul at Llama scale — should be ~1ms on Metal if GPU is working
        let h = 4096i32;
        let inter = 11008i32;
        let xd = vec![1.0f32; h as usize];
        let wd = vec![0.01f32; (h as usize) * (inter as usize)];
        let x = Array::from_slice::<f32>(&xd, &[1, h])
            .as_dtype(mlx_rs::Dtype::Float16)
            .unwrap();
        let w = Array::from_slice::<f32>(&wd, &[inter, h])
            .as_dtype(mlx_rs::Dtype::Float16)
            .unwrap();
        let wt = w.transpose_axes(&[1, 0]).unwrap();
        // Warm up
        let _ = x.matmul(&wt).unwrap().eval();
        // Timed
        let t = Instant::now();
        let y = x.matmul(&wt).unwrap();
        y.eval().unwrap();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[OK] raw_matmul [1,{h}]x[{inter},{h}]^T = {ms:.1}ms (expect <5ms on Metal)");
    }

    /// Half-split RoPE (HF Llama / candle `RopeCache` convention) on one head vector.
    fn rope_ref(x: &[f32], pos: usize, base: f32) -> Vec<f32> {
        let (d, half) = (x.len(), x.len() / 2);
        let mut out = vec![0.0; d];
        for i in 0..half {
            let freq = base.powf(-(2.0 * i as f32) / d as f32);
            let (sin, cos) = (pos as f32 * freq).sin_cos();
            out[i] = x[i] * cos - x[i + half] * sin;
            out[i + half] = x[i] * sin + x[i + half] * cos;
        }
        out
    }

    /// `y = x · Wᵀ` with `w` in mlx `nn::Linear` layout `[n_out, n_in]`.
    fn linear_ref(x: &[f32], w: &[f32], n_in: usize, n_out: usize) -> Vec<f32> {
        let rows = x.len() / n_in;
        let mut y = vec![0.0; rows * n_out];
        for r in 0..rows {
            for o in 0..n_out {
                y[r * n_out + o] = (0..n_in).map(|i| x[r * n_in + i] * w[o * n_in + i]).sum();
            }
        }
        y
    }

    fn find_model_dir() -> Option<std::path::PathBuf> {
        if let Ok(d) = std::env::var("KWAAI_TEST_MODEL") {
            return Some(d.into());
        }
        let home = dirs::home_dir()?;
        [
            ".cache/huggingface/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
            ".cache/huggingface/hub/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
        ]
        .iter()
        .map(|b| home.join(b))
        .filter(|d| d.exists())
        .find_map(|d| {
            std::fs::read_dir(&d)
                .ok()?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.join("config.json").exists())
        })
    }

    /// Bisect MLX against candle on identical weights and inputs.
    ///
    /// Both load blocks [0, 1) from the same SafeTensors file and run the same
    /// token IDs through `forward_first`, so any divergence is MLX's block math
    /// — not the tokenizer, the sampler, the head, or the shard chain. A RoPE
    /// axis fault shows as cosine falling off with position; f16 rounding does
    /// not. Skips when the model is not on disk.
    #[test]
    fn test_mlx_vs_candle_block0() {
        let Some(dir) = find_model_dir() else {
            eprintln!("[SKIP] test_mlx_vs_candle_block0 — no model");
            return;
        };
        let f1 = dir.join("model-00001-of-00004.safetensors");
        let cfgp = dir.join("config.json");
        let ids: Vec<u32> = vec![128000, 3923, 374, 279, 6864];

        // ── raw weight load: does BF16 -> F16 survive? ───────────────────────
        let map = unsafe { memmap2::Mmap::map(&std::fs::File::open(&f1).unwrap()).unwrap() };
        let st = safetensors::SafeTensors::deserialize(&map).unwrap();
        let mlx_w = super::load_tensor(&[st], "model.layers.0.self_attn.q_proj.weight").unwrap();
        let mlx_w32 = mlx_w.as_dtype(mlx_rs::Dtype::Float32).unwrap();
        mlx_w32.eval().unwrap();
        let mw: Vec<f32> = mlx_w32.as_slice::<f32>()[..8].to_vec();

        let dev = candle_core::Device::Cpu;
        let vb = unsafe {
            candle_nn::VarBuilder::from_mmaped_safetensors(
                std::slice::from_ref(&f1),
                candle_core::DType::F32,
                &dev,
            )
            .unwrap()
        };
        let cw = vb
            .get((4096, 4096), "model.layers.0.self_attn.q_proj.weight")
            .unwrap();
        let cwv: Vec<f32> = cw.flatten_all().unwrap().to_vec1().unwrap()[..8].to_vec();
        println!("q_proj[0..8] mlx    = {:?}", mw);
        println!("q_proj[0..8] candle = {:?}", cwv);
        for (a, b) in mw.iter().zip(&cwv) {
            assert!(
                (a - b).abs() <= 1e-3 * a.abs().max(1.0),
                "weight load: {a} vs {b}"
            );
        }

        // ── one block through both engines ──────────────────────────────────
        let cshard = crate::TransformerShard::load(&[f1.as_path()], &cfgp, &dev, 0, 1).unwrap();
        let mut mshard = super::MlxTransformerShard::load(&[f1.as_path()], &cfgp, 0, 1).unwrap();

        let (ch, _) = cshard
            .forward_first(1, &ids, 0, &Default::default())
            .unwrap();
        let cv: Vec<f32> = ch
            .to_dtype(candle_core::DType::F32)
            .unwrap()
            .flatten_all()
            .unwrap()
            .to_vec1()
            .unwrap();

        let (mh, _) = mshard
            .forward_first(1, &ids, 0, &Default::default())
            .unwrap();
        let mh32 = mh.as_dtype(mlx_rs::Dtype::Float32).unwrap();
        mh32.eval().unwrap();
        let mv: Vec<f32> = mh32.as_slice::<f32>().to_vec();

        println!(
            "candle hidden shape {:?}  mlx shape {:?}",
            ch.dims(),
            mh.shape()
        );
        assert_eq!(cv.len(), mv.len(), "hidden state length mismatch");
        assert_eq!(cv.len(), ids.len() * 4096);

        let cosine = |a: &[f32], b: &[f32]| -> f32 {
            let d: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
            let na: f32 = a.iter().map(|v| v * v).sum::<f32>().sqrt();
            let nb: f32 = b.iter().map(|v| v * v).sum::<f32>().sqrt();
            d / (na * nb)
        };
        for t in 0..ids.len() {
            let (a, b) = (&cv[t * 4096..(t + 1) * 4096], &mv[t * 4096..(t + 1) * 4096]);
            let c = cosine(a, b);
            let m = a
                .iter()
                .zip(b)
                .map(|(p, q)| (p - q).abs())
                .fold(0.0f32, f32::max);
            println!("  pos {t}: cosine = {c:.6}  max_abs = {m:.5}");
            assert!(c > 0.999, "pos {t}: candle/MLX cosine {c}");
        }
    }

    /// `fast::rope` takes axis -2 as the sequence position — the fact the
    /// attention layout in `MlxAttention::forward` rests on.
    ///
    /// Every [a, c, :] row must equal the reference rotation at position c.
    /// If the position were axis 1 the row would be rotated by a instead,
    /// which differs wherever a != c.
    #[test]
    fn test_rope_position_axis() {
        let xs: Vec<f32> = (0..24).map(|i| 0.5 + 0.1 * i as f32).collect();
        let x = Array::from_slice::<f32>(&xs, &[1, 2, 3, 4]);
        let r = mlx_rs::fast::rope(&x, 4, false, Some(10000.0), 1.0, 0, None).unwrap();
        r.eval().unwrap();
        let v = r.as_slice::<f32>();
        let mut differs = 0;
        for a in 0..2 {
            for c in 0..3 {
                let base = (a * 3 + c) * 4;
                let got = &v[base..base + 4];
                let want = rope_ref(&xs[base..base + 4], c, 10000.0);
                let wrong = rope_ref(&xs[base..base + 4], a, 10000.0);
                for i in 0..4 {
                    assert!(
                        (got[i] - want[i]).abs() < 1e-4,
                        "a={a} c={c}: {got:?} vs {want:?}"
                    );
                }
                if got.iter().zip(&wrong).any(|(g, w)| (g - w).abs() > 1e-3) {
                    differs += 1;
                }
            }
        }
        assert!(differs >= 4, "rows rotated by axis 1 would look the same");
    }

    /// One attention layer against a scalar reference: q/k/v projections,
    /// half-split RoPE at the *token* position, causal softmax, GQA, o_proj.
    /// Rotating before the [0,2,1,3] transpose (the pre-fix layout) ropes each
    /// token by its head index and fails here at every position past 0.
    #[test]
    fn test_attention_matches_reference() {
        attention_matches_reference(8, 2, 1, 4);
    }

    /// Heads narrower than `hidden / heads`, as in Mistral Nemo (`head_dim`
    /// 128, hidden 5120, 32 heads): `q_proj` is `[q_dim, hidden]` and `o_proj`
    /// `[hidden, q_dim]` with `q_dim` 8 < hidden 10. A merge reshaped to
    /// `hidden_dim` instead of `n_heads * head_dim` fails here.
    #[test]
    fn test_attention_matches_reference_explicit_head_dim() {
        attention_matches_reference(10, 2, 1, 4);
    }

    fn attention_matches_reference(hid: usize, nh: usize, nkv: usize, hd: usize) {
        let seq = 3usize;
        let qd = nh * hd;
        let cfg = super::MlxShardConfig {
            num_total_blocks: 1,
            hidden_dim: hid,
            num_heads: nh,
            num_kv_heads: nkv,
            head_dim: hd,
            intermediate_dim: 16,
            vocab_size: 16,
            rope_theta: 10000.0,
            rms_norm_eps: 1e-5,
        };
        let w = |n_out: usize, n_in: usize, seed: usize| -> Vec<f32> {
            (0..n_out * n_in)
                .map(|i| ((i * 7 + seed * 3) % 11) as f32 / 11.0 - 0.5)
                .collect()
        };
        let (wq, wk, wv, wo) = (
            w(qd, hid, 1),
            w(nkv * hd, hid, 2),
            w(nkv * hd, hid, 3),
            w(hid, qd, 4),
        );
        let xs: Vec<f32> = (0..seq * hid)
            .map(|i| ((i * 5) % 7) as f32 / 7.0 - 0.3)
            .collect();

        let mut attn = super::MlxAttention::new(&cfg).unwrap();
        *attn.q_proj.weight = Array::from_slice(&wq, &[qd as i32, hid as i32]);
        *attn.k_proj.weight = Array::from_slice(&wk, &[(nkv * hd) as i32, hid as i32]);
        *attn.v_proj.weight = Array::from_slice(&wv, &[(nkv * hd) as i32, hid as i32]);
        *attn.o_proj.weight = Array::from_slice(&wo, &[hid as i32, qd as i32]);
        attn.pretranspose().unwrap();
        let x = Array::from_slice(&xs, &[1, seq as i32, hid as i32]);
        let mut kv = None;
        let y = attn.forward(&x, &mut kv, 0).unwrap();
        y.eval().unwrap();
        let got = y.as_slice::<f32>();

        // reference
        let q = linear_ref(&xs, &wq, hid, qd);
        let k = linear_ref(&xs, &wk, hid, nkv * hd);
        let v = linear_ref(&xs, &wv, hid, nkv * hd);
        let scale = (hd as f32).sqrt().recip();
        let mut ao = vec![0.0f32; seq * qd];
        for t in 0..seq {
            for h in 0..nh {
                let g = h / (nh / nkv);
                let qr = rope_ref(&q[t * qd + h * hd..t * qd + (h + 1) * hd], t, 10000.0);
                let kr: Vec<Vec<f32>> = (0..=t)
                    .map(|j| {
                        rope_ref(
                            &k[j * nkv * hd + g * hd..j * nkv * hd + (g + 1) * hd],
                            j,
                            10000.0,
                        )
                    })
                    .collect();
                let sc: Vec<f32> = kr
                    .iter()
                    .map(|kj| qr.iter().zip(kj).map(|(a, b)| a * b).sum::<f32>() * scale)
                    .collect();
                let mx = sc.iter().cloned().fold(f32::MIN, f32::max);
                let ex: Vec<f32> = sc.iter().map(|s| (s - mx).exp()).collect();
                let z: f32 = ex.iter().sum();
                for (j, e) in ex.iter().enumerate() {
                    for d in 0..hd {
                        ao[t * qd + h * hd + d] += e / z * v[j * nkv * hd + g * hd + d];
                    }
                }
            }
        }
        let want = linear_ref(&ao, &wo, qd, hid);
        assert_eq!(got.len(), want.len());
        for t in 0..seq {
            let (g, w) = (&got[t * hid..(t + 1) * hid], &want[t * hid..(t + 1) * hid]);
            for i in 0..hid {
                assert!((g[i] - w[i]).abs() < 1e-3, "pos {t}: {g:?} vs {w:?}");
            }
        }
    }

    /// #301: a prompt sent as chunks gives the same output as one step. The
    /// second chunk is several tokens against a longer cache (q_len 3 <
    /// kv_len 5), so the causal mask must line up with the bottom-right of
    /// the score matrix; aligned top-left, token 2 would see only key 0.
    #[test]
    fn test_chunked_prefill_matches_one_step() {
        let (hid, nh, nkv, hd, seq, split) = (8usize, 2usize, 1usize, 4usize, 5usize, 2usize);
        let qd = nh * hd;
        let cfg = super::MlxShardConfig {
            num_total_blocks: 1,
            hidden_dim: hid,
            num_heads: nh,
            num_kv_heads: nkv,
            head_dim: hd,
            intermediate_dim: 16,
            vocab_size: 16,
            rope_theta: 10000.0,
            rms_norm_eps: 1e-5,
        };
        let w = |n_out: usize, n_in: usize, seed: usize| -> Vec<f32> {
            (0..n_out * n_in)
                .map(|i| ((i * 7 + seed * 3) % 11) as f32 / 11.0 - 0.5)
                .collect()
        };
        let mut attn = super::MlxAttention::new(&cfg).unwrap();
        *attn.q_proj.weight = Array::from_slice(&w(qd, hid, 1), &[qd as i32, hid as i32]);
        *attn.k_proj.weight =
            Array::from_slice(&w(nkv * hd, hid, 2), &[(nkv * hd) as i32, hid as i32]);
        *attn.v_proj.weight =
            Array::from_slice(&w(nkv * hd, hid, 3), &[(nkv * hd) as i32, hid as i32]);
        *attn.o_proj.weight = Array::from_slice(&w(hid, qd, 4), &[hid as i32, qd as i32]);
        attn.pretranspose().unwrap();
        let xs: Vec<f32> = (0..seq * hid)
            .map(|i| ((i * 5) % 7) as f32 / 7.0 - 0.3)
            .collect();
        let run = |attn: &mut super::MlxAttention,
                   kv: &mut Option<super::KvCache>,
                   from: usize,
                   to: usize| {
            let x = Array::from_slice(
                &xs[from * hid..to * hid],
                &[1, (to - from) as i32, hid as i32],
            );
            let y = attn.forward(&x, kv, from).unwrap();
            y.eval().unwrap();
            y.as_slice::<f32>().to_vec()
        };

        let mut kv = None;
        let whole = run(&mut attn, &mut kv, 0, seq);
        let mut kv = None;
        let mut chunked = run(&mut attn, &mut kv, 0, split);
        chunked.extend(run(&mut attn, &mut kv, split, seq));

        for t in 0..seq {
            let (a, b) = (
                &whole[t * hid..(t + 1) * hid],
                &chunked[t * hid..(t + 1) * hid],
            );
            for i in 0..hid {
                assert!((a[i] - b[i]).abs() < 1e-4, "pos {t}: {a:?} vs {b:?}");
            }
        }

        // Rewound to `split`, the session replays the second chunk exactly.
        let mut sess = super::MlxSession::new(1, KvLedger::new(1, 0, 1));
        sess.kv[0] = kv;
        sess.truncate(split, false);
        assert_eq!(sess.kv[0].as_ref().unwrap().len, split as i32);
        let again = run(&mut attn, &mut sess.kv[0], split, seq);
        assert_eq!(again, chunked[split * hid..].to_vec());
    }

    /// #341: GC hands an evicted session's KV back to the OS instead of
    /// leaving it in MLX's buffer cache. MLX's memory counters are
    /// process-wide, so any MLX test running beside it skews them: run it
    /// alone with `cargo test --release --features mlx -- --ignored
    /// --test-threads=1 test_gc_returns`.
    #[test]
    #[ignore = "reads process-wide MLX counters; run alone with --test-threads=1"]
    fn test_gc_returns_evicted_kv_to_the_os() {
        use crate::kv::{KvLimits, KvTable};
        use mlx_rs::memory;
        let table = super::MlxSessions(std::sync::Arc::new(std::sync::Mutex::new(
            KvTable::default(),
        )));
        table.set_limits(KvLimits {
            idle_secs: 0,
            max_sessions: 4,
        });
        let mut sess = super::MlxSession::new(1, KvLedger::new(1, 0, 1));
        // One block: 1,000 positions of distinct K and V, [1, 8, _, 128] f32,
        // in buffers of 1,024 (4 MiB each), as a prefill leaves them.
        let k_in = Array::ones::<f32>(&[1, 8, 1000, 128]).unwrap();
        let v_in = Array::zeros::<f32>(&[1, 8, 1000, 128]).unwrap();
        let (k, v) = super::KvCache::append(&mut sess.kv[0], &k_in, &v_in).unwrap();
        k.eval().unwrap();
        v.eval().unwrap();
        let c = sess.kv[0].as_ref().unwrap();
        c.k.eval().unwrap();
        c.v.eval().unwrap();
        drop((k, v, k_in, v_in));
        table.lock().insert(1, sess);
        // A finished command buffer releases its arrays from a completion
        // handler, so wait for the GPU before the baseline: after this only
        // the session holds its KV.
        // SAFETY: no arguments; it blocks until the default stream is idle.
        assert_eq!(unsafe { mlx_sys::mlx_synchronize_default() }, 0);
        memory::clear_cache().unwrap();
        let active = memory::active_memory().unwrap();

        table.gc();

        assert!(table.lock().get(1).is_none(), "an idle session is evicted");
        let freed = active.saturating_sub(memory::active_memory().unwrap());
        assert!(freed >= 6 << 20, "its KV is freed ({freed} bytes)");
        assert_eq!(
            memory::cache_memory().unwrap(),
            0,
            "and not kept in MLX's buffer cache"
        );
    }

    /// #355: one-token decode steps that cross a `KV_STEP` boundary give the
    /// same output as one step, and a rewind past the boundary replays exactly.
    #[test]
    fn test_decode_across_kv_step_matches_one_step() {
        let (hid, nh, nkv, hd) = (8usize, 2usize, 1usize, 4usize);
        let seq = super::KV_STEP as usize + 20;
        let qd = nh * hd;
        let cfg = super::MlxShardConfig {
            num_total_blocks: 1,
            hidden_dim: hid,
            num_heads: nh,
            num_kv_heads: nkv,
            head_dim: hd,
            intermediate_dim: 16,
            vocab_size: 16,
            rope_theta: 10000.0,
            rms_norm_eps: 1e-5,
        };
        let w = |n_out: usize, n_in: usize, seed: usize| -> Vec<f32> {
            (0..n_out * n_in)
                .map(|i| ((i * 7 + seed * 3) % 11) as f32 / 11.0 - 0.5)
                .collect()
        };
        let mut attn = super::MlxAttention::new(&cfg).unwrap();
        *attn.q_proj.weight = Array::from_slice(&w(qd, hid, 1), &[qd as i32, hid as i32]);
        *attn.k_proj.weight =
            Array::from_slice(&w(nkv * hd, hid, 2), &[(nkv * hd) as i32, hid as i32]);
        *attn.v_proj.weight =
            Array::from_slice(&w(nkv * hd, hid, 3), &[(nkv * hd) as i32, hid as i32]);
        *attn.o_proj.weight = Array::from_slice(&w(hid, qd, 4), &[hid as i32, qd as i32]);
        attn.pretranspose().unwrap();
        let xs: Vec<f32> = (0..seq * hid)
            .map(|i| ((i * 5) % 13) as f32 / 13.0 - 0.4)
            .collect();
        let run = |attn: &mut super::MlxAttention,
                   kv: &mut Option<super::KvCache>,
                   from: usize,
                   to: usize| {
            let x = Array::from_slice(
                &xs[from * hid..to * hid],
                &[1, (to - from) as i32, hid as i32],
            );
            let y = attn.forward(&x, kv, from).unwrap();
            y.eval().unwrap();
            y.as_slice::<f32>().to_vec()
        };

        let mut kv = None;
        let whole = run(&mut attn, &mut kv, 0, seq);
        let mut kv = None;
        let mut stepped = run(&mut attn, &mut kv, 0, 3);
        for t in 3..seq {
            stepped.extend(run(&mut attn, &mut kv, t, t + 1));
        }
        let c = kv.as_ref().unwrap();
        assert_eq!(c.len, seq as i32);
        assert_eq!(c.k.shape()[2], 2 * super::KV_STEP, "grew by one step");
        for (i, (a, b)) in whole.iter().zip(&stepped).enumerate() {
            assert!((a - b).abs() < 1e-4, "pos {}: {a} vs {b}", i / hid);
        }

        let close = |a: &[f32], b: &[f32], what: &str| {
            assert_eq!(a.len(), b.len(), "{what}");
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                assert!((x - y).abs() < 1e-4, "{what} pos {}: {x} vs {y}", i / hid);
            }
        };
        let cap = |s: &super::MlxSession| s.kv[0].as_ref().unwrap().k.shape()[2];
        let mut sess = super::MlxSession::new(1, KvLedger::new(1, 0, 1));
        sess.kv[0] = kv;

        // A short rewind keeps the buffer and refills it in place.
        let near = seq - 5;
        sess.truncate(near, false);
        assert_eq!(cap(&sess), 2 * super::KV_STEP);
        let mut again = Vec::new();
        for t in near..seq {
            again.extend(run(&mut attn, &mut sess.kv[0], t, t + 1));
        }
        assert_eq!(cap(&sess), 2 * super::KV_STEP);
        assert_eq!(again, stepped[near * hid..].to_vec());

        // A rewind leaving over a step of slack cuts the buffer to size, and
        // a multi-token chunk past the next step boundary regrows it.
        let back = 10;
        sess.truncate(back, false);
        assert_eq!(cap(&sess), back as i32);
        let chunk = run(&mut attn, &mut sess.kv[0], back, seq);
        assert_eq!(cap(&sess), 2 * super::KV_STEP);
        close(&chunk, &whole[back * hid..], "chunk after cut");

        // A prefill that fills the buffer exactly: the first decode step grows it.
        let full = super::KV_STEP as usize;
        let mut kv = None;
        let mut exact = run(&mut attn, &mut kv, 0, full);
        assert_eq!(kv.as_ref().unwrap().k.shape()[2], super::KV_STEP);
        for t in full..seq {
            exact.extend(run(&mut attn, &mut kv, t, t + 1));
        }
        close(&exact, &whole, "exact-fill prefill then decode");
    }

    #[test]
    fn test_mlx_array_basic() {
        let a = Array::from_slice::<f32>(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &[2, 3]);
        assert_eq!(a.shape(), &[2, 3]);
        assert_eq!(a.reshape(&[3, 2]).unwrap().shape(), &[3, 2]);
        eprintln!("[OK] array_basic");
    }
    #[test]
    fn test_mlx_matmul() {
        let c = Array::from_slice::<f32>(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &[2, 3])
            .matmul(Array::from_slice::<f32>(
                &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
                &[3, 2],
            ))
            .unwrap();
        c.eval().unwrap();
        let v: f32 = c.reshape(&[4]).unwrap().index(0).item_cast();
        assert!((v - 22.0).abs() < 0.01);
        eprintln!("[OK] matmul {v}");
    }
    #[test]
    fn test_mlx_nn_linear() {
        let y = mlx_rs::nn::Linear::new(4, 8)
            .unwrap()
            .forward(&Array::from_slice::<f32>(&[1.0; 4], &[1, 4]))
            .unwrap();
        assert_eq!(y.shape(), &[1, 8]);
        eprintln!("[OK] linear");
    }
    #[test]
    fn test_mlx_nn_embedding() {
        let y = mlx_rs::nn::Embedding::new(100, 16)
            .unwrap()
            .forward(&Array::from_slice::<i32>(&[0, 5, 10], &[1, 3]))
            .unwrap();
        assert_eq!(y.shape(), &[1, 3, 16]);
        eprintln!("[OK] embedding");
    }
    #[test]
    fn test_mlx_nn_rms_norm() {
        let y = mlx_rs::nn::RmsNorm::new(8)
            .unwrap()
            .forward(&Array::from_slice::<f32>(&[1.0; 8], &[1, 1, 8]))
            .unwrap();
        assert_eq!(y.shape(), &[1, 1, 8]);
        eprintln!("[OK] rms_norm");
    }
    #[test]
    fn test_mlx_softmax() {
        let s: f32 = mlx_rs::ops::softmax_axis(
            Array::from_slice::<f32>(&[1.0, 2.0, 3.0, 4.0], &[1, 4]),
            -1,
            None,
        )
        .unwrap()
        .sum(None)
        .unwrap()
        .item_cast();
        assert!((s - 1.0).abs() < 0.01);
        eprintln!("[OK] softmax {s:.4}");
    }
    #[test]
    fn test_mlx_silu() {
        assert_eq!(
            mlx_rs::nn::silu(Array::from_slice::<f32>(&[-1.0, 0.0, 1.0, 2.0], &[4]))
                .unwrap()
                .shape(),
            &[4]
        );
        eprintln!("[OK] silu");
    }
    #[test]
    fn test_mlx_concat() {
        let c = mlx_rs::ops::concatenate(
            &[
                &Array::from_slice::<f32>(&[1.0; 8], &[1, 2, 4]),
                &Array::from_slice::<f32>(&[2.0; 4], &[1, 1, 4]),
            ],
            1,
        )
        .unwrap();
        assert_eq!(c.shape(), &[1, 3, 4]);
        eprintln!("[OK] concat");
    }
    #[test]
    fn test_mlx_eval_lazy() {
        let c = Array::from_slice::<f32>(&[1.0, 2.0], &[2])
            .add(Array::from_slice::<f32>(&[3.0, 4.0], &[2]))
            .unwrap();
        c.eval().unwrap();
        let v: f32 = c.index(0).item_cast();
        assert!((v - 4.0).abs() < 0.01);
        eprintln!("[OK] eval {v}");
    }
    #[test]
    fn test_mlx_transpose() {
        assert_eq!(
            Array::from_slice::<f32>(&[0.0; 24], &[2, 3, 4])
                .transpose_axes(&[0, 2, 1])
                .unwrap()
                .shape(),
            &[2, 4, 3]
        );
        eprintln!("[OK] transpose");
    }
    #[test]
    fn test_mlx_transformer_block() {
        let (h, nh, hd, i) = (32i32, 4i32, 8i32, 64i32);
        let (mut n1, mut q, mut k, mut v, mut o, mut n2, mut g, mut u, mut d) = (
            mlx_rs::nn::RmsNorm::new(h).unwrap(),
            mlx_rs::nn::Linear::new(h, h).unwrap(),
            mlx_rs::nn::Linear::new(h, h).unwrap(),
            mlx_rs::nn::Linear::new(h, h).unwrap(),
            mlx_rs::nn::Linear::new(h, h).unwrap(),
            mlx_rs::nn::RmsNorm::new(h).unwrap(),
            mlx_rs::nn::Linear::new(h, i).unwrap(),
            mlx_rs::nn::Linear::new(h, i).unwrap(),
            mlx_rs::nn::Linear::new(i, h).unwrap(),
        );
        let x = Array::from_slice::<f32>(&[0.5; 64], &[1, 2, h]);
        let nm = n1.forward(&x).unwrap();
        let qr = q
            .forward(&nm)
            .unwrap()
            .reshape(&[1, 2, nh, hd])
            .unwrap()
            .transpose_axes(&[0, 2, 1, 3])
            .unwrap();
        let kr = k
            .forward(&nm)
            .unwrap()
            .reshape(&[1, 2, nh, hd])
            .unwrap()
            .transpose_axes(&[0, 2, 1, 3])
            .unwrap();
        let vr = v
            .forward(&nm)
            .unwrap()
            .reshape(&[1, 2, nh, hd])
            .unwrap()
            .transpose_axes(&[0, 2, 1, 3])
            .unwrap();
        let sc = qr
            .matmul(kr.transpose_axes(&[0, 1, 3, 2]).unwrap())
            .unwrap()
            .multiply(Array::from_slice::<f32>(
                &[(hd as f32).sqrt().recip()],
                &[1],
            ))
            .unwrap();
        let ao = mlx_rs::ops::softmax_axis(&sc, -1, None)
            .unwrap()
            .matmul(&vr)
            .unwrap()
            .transpose_axes(&[0, 2, 1, 3])
            .unwrap()
            .reshape(&[1, 2, h])
            .unwrap();
        let x = x.add(o.forward(&ao).unwrap()).unwrap();
        let nm = n2.forward(&x).unwrap();
        let f = d
            .forward(
                &mlx_rs::nn::silu(g.forward(&nm).unwrap())
                    .unwrap()
                    .multiply(u.forward(&nm).unwrap())
                    .unwrap(),
            )
            .unwrap();
        let out = x.add(&f).unwrap();
        out.eval().unwrap();
        assert_eq!(out.shape(), &[1, 2, h]);
        eprintln!("[OK] transformer_block");
    }
    #[test]
    fn test_mlx_safetensors_load() {
        use safetensors::SafeTensors;
        let home = dirs::home_dir().expect("home");
        for b in &[
            ".cache/huggingface/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
            ".cache/huggingface/hub/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
        ] {
            let d = home.join(b);
            if !d.exists() {
                continue;
            }
            let Some(sd) = std::fs::read_dir(&d)
                .ok()
                .and_then(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).next())
            else {
                continue;
            };
            let Some(sp) = std::fs::read_dir(&sd).ok().and_then(|r| {
                r.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .find(|p| p.extension().and_then(|e| e.to_str()) == Some("safetensors"))
            }) else {
                continue;
            };
            let data = std::fs::read(&sp).unwrap();
            let t = SafeTensors::deserialize(&data).unwrap();
            let n: Vec<_> = t.names().into_iter().collect();
            let a = mlx_rs::Array::try_from(t.tensor(n[0]).unwrap()).unwrap();
            eprintln!("[OK] safetensors '{}' {:?}", n[0], a.shape());
            return;
        }
        eprintln!("[SKIP] safetensors — not cached");
    }
    #[test]
    fn test_mlx_forward_full() {
        let home = dirs::home_dir().expect("home");
        let mut md = None;
        for b in &[
            ".cache/huggingface/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
            ".cache/huggingface/hub/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
        ] {
            let d = home.join(b);
            if !d.exists() {
                continue;
            }
            if let Some(s) = std::fs::read_dir(&d)
                .ok()
                .and_then(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).next())
            {
                md = Some(s);
                break;
            }
        }
        let Some(md) = md else {
            eprintln!("[SKIP] forward_full");
            return;
        };
        let cp = md.join("config.json");
        if !cp.exists() {
            eprintln!("[SKIP] no config");
            return;
        }
        let mut ps: Vec<std::path::PathBuf> = std::fs::read_dir(&md)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("safetensors"))
            .collect();
        ps.sort();
        let refs: Vec<&std::path::Path> = ps.iter().map(|p| p.as_path()).collect();
        eprintln!("  Loading Llama 8B via MLX...");
        let t0 = Instant::now();
        let mut shard = super::MlxTransformerShard::load(&refs, &cp, 0, 32).expect("load");
        eprintln!("  Loaded in {:.1}s", t0.elapsed().as_secs_f64());
        use crate::tokenizer::Tokenizer as _;
        let mut ids: Vec<u32> = shard.tokenizer.encode("The capital of France is").unwrap();
        if let Some(bos) = shard.tokenizer.bos_token_id() {
            ids.insert(0, bos);
        }
        eprintln!("  forward_full ({} tokens)...", ids.len());
        let (logits, _) = shard
            .forward_full(1, &ids, 0, &Default::default())
            .expect("forward");
        let flat = logits.reshape(&[-1]).unwrap();
        let next: i32 = mlx_rs::ops::indexing::argmax(&flat, None)
            .unwrap()
            .item_cast();
        let decoded = shard.tokenizer.decode(&[next as u32]).unwrap_or("?".into());
        eprintln!("[OK] forward_full — next='{decoded}' (id={next})");
    }

    /// Benchmark: warm-up + prefill + 5 decode steps. Measures steady-state tok/s.
    #[test]
    fn test_mlx_benchmark() {
        let home = dirs::home_dir().expect("home");
        let mut md = None;
        for b in &[
            ".cache/huggingface/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
            ".cache/huggingface/hub/models--unsloth--Llama-3.1-8B-Instruct/snapshots",
        ] {
            let d = home.join(b);
            if !d.exists() {
                continue;
            }
            if let Some(s) = std::fs::read_dir(&d)
                .ok()
                .and_then(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).next())
            {
                md = Some(s);
                break;
            }
        }
        let Some(md) = md else {
            eprintln!("[SKIP] benchmark");
            return;
        };
        let cp = md.join("config.json");
        if !cp.exists() {
            eprintln!("[SKIP] no config");
            return;
        }
        let mut ps: Vec<std::path::PathBuf> = std::fs::read_dir(&md)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("safetensors"))
            .collect();
        ps.sort();
        let refs: Vec<&std::path::Path> = ps.iter().map(|p| p.as_path()).collect();

        eprintln!("  Loading Llama 8B via MLX...");
        let t0 = Instant::now();
        let mut shard = super::MlxTransformerShard::load(&refs, &cp, 0, 32).expect("load");
        eprintln!("  Loaded in {:.1}s", t0.elapsed().as_secs_f64());

        use crate::tokenizer::Tokenizer as _;
        let prompt = "The capital of France is";
        let mut ids: Vec<u32> = shard.tokenizer.encode(prompt).unwrap();
        if let Some(bos) = shard.tokenizer.bos_token_id() {
            ids.insert(0, bos);
        }

        // ── Warm-up (2 forward passes, separate session) ─────────────────
        eprintln!("  Warm-up (2 steps)...");
        let _ = shard.forward_full(0xAAAA_u64, &ids, 0, &Default::default());
        let logits = shard
            .forward_full(0xAAAA_u64, &[1u32], ids.len(), &Default::default())
            .expect("warm-up 2")
            .0;
        logits.eval().ok();
        eprintln!("  Warm-up done.");

        // ── Prefill (timed) ──────────────────────────────────────────────
        let session = 0xBBBB_u64;
        let t_pre = Instant::now();
        let (logits, _) = shard
            .forward_full(session, &ids, 0, &Default::default())
            .expect("prefill");
        let prefill_ms = t_pre.elapsed().as_secs_f64() * 1000.0;

        // Sample first token
        let flat = logits.reshape(&[-1]).unwrap();
        let mut next: i32 = mlx_rs::ops::indexing::argmax(&flat, None)
            .unwrap()
            .item_cast();
        let first_tok = shard.tokenizer.decode(&[next as u32]).unwrap_or("?".into());

        // ── Decode (5 steps, timed) ──────────────────────────────────────
        let n_decode = 5;
        eprintln!("  Decode ({n_decode} steps)...");
        let mut sp = ids.len();
        let t_dec = Instant::now();
        for _ in 0..n_decode {
            let logits = shard
                .forward_full(session, &[next as u32], sp, &Default::default())
                .expect("decode")
                .0;
            let flat = logits.reshape(&[-1]).unwrap();
            next = mlx_rs::ops::indexing::argmax(&flat, None)
                .unwrap()
                .item_cast();
            sp += 1;
        }
        let decode_ms = t_dec.elapsed().as_secs_f64() * 1000.0;

        let prefill_tps = ids.len() as f64 / (prefill_ms / 1000.0);
        let decode_tps = n_decode as f64 / (decode_ms / 1000.0);

        eprintln!();
        eprintln!("  ── MLX Benchmark Results ──────────────────────────────");
        eprintln!(
            "  Prefill:  {prefill_tps:>7.1} tok/s  ({} tokens in {prefill_ms:.0}ms)",
            ids.len()
        );
        eprintln!("  Decode:   {decode_tps:>7.1} tok/s  ({n_decode} tokens in {decode_ms:.0}ms)");
        eprintln!("  First:    '{first_tok}'");
        eprintln!("  ───────────────────────────────────────────────────────");
        eprintln!("[OK] test_mlx_benchmark");
    }
}
