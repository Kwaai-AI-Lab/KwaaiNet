# Pole + PCA vs plain PCA prefixes (BEIR, stage 100%)

Question: plain `Frame::pca` centres, so on cone-shaped embeddings the corpus mean
direction ends up on late axes and a 64-d prefix keeps under half of each vector's
length. Does putting the pole first (`Frame::pole_pca`) help the consumers of
`Frame::pca`: two-stage search (kwaai-storage, `retrieval-bench`) and compression
(`compress-bench`)?

## Verdict

No. Pole + PCA does put far more length in the prefix (first 64 coordinates,
self-fitted, mean of 18 units: 0.475 → 0.783 of squared length; SciFact/nomic
0.32 → 0.84), but the share of corpus *variance* in the prefix is the same or
slightly lower (0.609 → 0.607), and variance is what ranking and coding use.

* Two-stage search: same within 0.002 nDCG ratio / top-10 kept at k ≥ 64; slightly
  worse at k = 16–32 (top-10 kept 0.761 → 0.745 at k=16, L=200; worse on 16/18 units).
  Store wall clock unchanged (SciFact and FiQA, nomic).
* Compression: water-filling equal within 0.005; truncation worse at small budgets
  (128 bits: 0.070 → 0.038 of full nDCG); angle coding much worse at low rate
  (96 bits: 0.42 → 0.15).
* Default stays `PrefixFrame::Pca`. Pole + PCA stays the frame for reading single
  vectors (attitude cards, elevation).

## Why centring does not matter here

* Two-stage (store and retrieval-bench) projects **uncentred** vectors and ranks by
  prefix cosine. For one query, q·x = q·μ + q·(x − μ); q·μ is the same for every
  document, so the mean cannot change the order. The pole axis only carries the
  small variation along μ, so it costs one of the k slots; in exchange prefix norms
  are steadier. Net: neutral at k ≥ 64, slightly negative at small k.
* compress-bench reconstructs forgotten coordinates at their corpus mean, so plain
  PCA already keeps μ; its leading axes are the variance-optimal use of the bits.

## Files

* `two_stage_<ds>__<model>__s100pct.json`, `compress_<ds>__<model>__s100pct.json`:
  bench output. Every key/point of the earlier runs (PX `results/beir/`) is
  reproduced byte-identically (28 files checked); new frames
  `pole_pca_self`, `pole_pca_heldout`, new keys `energy_in_first_k`,
  `variance_in_first_k`, per-k `depth`, `pole_pca_subspace_overlap64`, k = 16.
* `summary.md`, `summary.json`: tables (means over units).
* `store_<ds>__nomic.txt`: `two_stage_bench ... frame=both` output.

## Commands (same as the earlier BEIR runs)

```
RAYON_NUM_THREADS=4 OMP_NUM_THREADS=4 target/release/retrieval-bench \
  --cache ~/Source/PX/polar_nn/embeddings/.cache --kb <DS> --model <M> --stage 100 \
  --fit-from <the other five corpora, as in the earlier JSON> --out two_stage_<DS>__<M>__s100pct.json
# compress-bench: same flags, --out compress_<DS>__<M>__s100pct.json
cargo run --release -p kwaai-storage --features two-stage --example two_stage_bench -- \
  <cache>/beir/<DS>__nomic__chunks_clean.npy <cache>/beir/<DS>__nomic__questions_s100pct.npy \
  16,200 32,200 64,100 64,200 frame=both
```
DS ∈ scifact nfcorpus arguana scidocs fiqa trec-covid; M ∈ nomic bge minilm.
