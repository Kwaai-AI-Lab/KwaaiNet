# kwaai-attitude crate

Semantic attitude for unit embeddings: angular coordinates, reference frames,
attitude cards and gazetteers. Pure-Rust linear algebra (`faer`): no BLAS,
LAPACK or OpenMP, so results are deterministic and memory-safe.

**Full project context:** `projects/kwaai-knowledge/` (this crate belongs to kwaai-knowledge).
**Research origin:** PX repository, `polar_nn/embeddings/` (Python prototype, research plan,
results). Ported here after native-library crashes and silent numeric corruption in the
Python stack.

## Key source files

| File | Description |
|------|-------------|
| `src/angles.rs` | n-sphere angles (atan2 + suffix norms), tail norms |
| `src/frames.rs` | `Frame`: raw, random, PCA, pole+PCA, concept-anchored (Gram-Schmidt + PCA fill) |
| `src/attitude.rs` | `AttitudeModel`: elevation, conditional latitudes, z/percentiles, shares, exact explanations, steering |
| `src/gazetteer.rs` | `Gazetteer`: place names scored as similarity above a general background |
| `src/linalg.rs` | faer helpers, deterministic RNG |
| `tests/invariants.rs` | Invariants and property tests (prefix bound, round trips, orthogonality, exact sums) |
| `tests/golden.rs` | Cross-check against the Python reference on a seeded fixture |

## Status

Stage 1: core math. Next: analysis (greedy axes, coverage, pruning, metrics) and a
benchmark runner with built-in validation, run in 1% → 10% → 100% stages.

## Do not

- Add a BLAS/LAPACK/OpenMP-backed dependency: determinism is the point of this crate.
- Orient pole-frame fill axes by the corpus mean (it is orthogonal to them; use skew).
