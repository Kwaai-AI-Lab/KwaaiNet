Units: two-stage 18/18, compress 18/18 (BEIR, stage 100%).

## Energy kept in the first k coordinates (mean over units)

Uncentred: mean share of each document's squared length. Centred: share of corpus variance.

| frame | len k=8 | len k=16 | len k=32 | len k=64 | var k=8 | var k=16 | var k=32 | var k=64 |
|---|---|---|---|---|---|---|---|---|
| pca_self | 0.187 | 0.262 | 0.358 | 0.475 | 0.238 | 0.338 | 0.462 | 0.609 |
| pole_pca_self | 0.562 | 0.623 | 0.697 | 0.783 | 0.225 | 0.331 | 0.458 | 0.607 |
| pca_heldout | 0.095 | 0.157 | 0.244 | 0.379 | 0.078 | 0.140 | 0.242 | 0.406 |
| pole_pca_heldout | 0.410 | 0.462 | 0.537 | 0.644 | 0.074 | 0.136 | 0.240 | 0.404 |
| own | 0.025 | 0.041 | 0.070 | 0.131 | 0.016 | 0.031 | 0.062 | 0.124 |
| random | 0.016 | 0.031 | 0.059 | 0.116 | 0.014 | 0.028 | 0.055 | 0.111 |

Per unit, k=64 uncentred (pca_self → pole_pca_self): scifact/nomic 0.32→0.84; scifact/bge 0.33→0.82; scifact/minilm 0.67→0.71; nfcorpus/nomic 0.32→0.86; nfcorpus/bge 0.38→0.86; nfcorpus/minilm 0.73→0.77; arguana/nomic 0.33→0.85; arguana/bge 0.47→0.79; arguana/minilm 0.68→0.72; scidocs/nomic 0.31→0.81; scidocs/bge 0.39→0.82; scidocs/minilm 0.62→0.63; fiqa/nomic 0.39→0.82; fiqa/bge 0.47→0.81; fiqa/minilm 0.64→0.64; trec-covid/nomic 0.38→0.83; trec-covid/bge 0.42→0.81; trec-covid/minilm 0.70→0.71

## Two-stage search at matched work (same k, L; cost k/n + L/N is frame-independent)

Mean over units of nDCG@10 / full-vector nDCG@10, and share of the exact top 10 kept.

| k, L | pca_self nDCG | pole_pca_self nDCG | pca_heldout nDCG | pole_pca_heldout nDCG | pca_self top10 | pole_pca_self top10 | pca_heldout top10 | pole_pca_heldout top10 |
|---|---|---|---|---|---|---|---|---|
| 16, 200 | 0.8913 | 0.8835 | 0.7240 | 0.7155 | 0.761 | 0.745 | 0.488 | 0.477 |
| 32, 200 | 0.9650 | 0.9628 | 0.9039 | 0.9022 | 0.907 | 0.903 | 0.748 | 0.740 |
| 64, 100 | 0.9852 | 0.9851 | 0.9681 | 0.9666 | 0.955 | 0.954 | 0.876 | 0.875 |
| 64, 200 | 0.9945 | 0.9940 | 0.9839 | 0.9833 | 0.982 | 0.981 | 0.937 | 0.935 |
| 64, 500 | 0.9987 | 0.9988 | 0.9942 | 0.9946 | 0.995 | 0.995 | 0.978 | 0.978 |
| 128, 100 | 0.9988 | 0.9989 | 0.9973 | 0.9969 | 0.996 | 0.996 | 0.985 | 0.985 |

Head to head (units where pole is better / equal / worse on exact-top-10 kept):

- k=16, L=200, pole_pca_self vs pca_self: 2 better, 0 equal, 16 worse
- k=16, L=200, pole_pca_heldout vs pca_heldout: 2 better, 0 equal, 16 worse
- k=32, L=200, pole_pca_self vs pca_self: 4 better, 1 equal, 13 worse
- k=32, L=200, pole_pca_heldout vs pca_heldout: 3 better, 0 equal, 15 worse
- k=64, L=100, pole_pca_self vs pca_self: 5 better, 0 equal, 13 worse
- k=64, L=100, pole_pca_heldout vs pca_heldout: 9 better, 0 equal, 9 worse
- k=64, L=200, pole_pca_self vs pca_self: 4 better, 3 equal, 11 worse
- k=64, L=200, pole_pca_heldout vs pca_heldout: 6 better, 0 equal, 12 worse
- k=64, L=500, pole_pca_self vs pca_self: 6 better, 7 equal, 5 worse
- k=64, L=500, pole_pca_heldout vs pca_heldout: 10 better, 2 equal, 6 worse
- k=128, L=100, pole_pca_self vs pca_self: 7 better, 7 equal, 4 worse
- k=128, L=100, pole_pca_heldout vs pca_heldout: 8 better, 3 equal, 7 worse

## Shortlist depth needed to hold the exact top 10 (median over units)

`all10_median`: per-query depth that holds all 10, median over queries; `pairs99`: depth holding 99% of (query, top-10 doc) pairs.

| k | pca_self median | pole_pca_self median | pca_heldout median | pole_pca_heldout median | pca_self pairs99 | pole_pca_self pairs99 | pca_heldout pairs99 | pole_pca_heldout pairs99 |
|---|---|---|---|---|---|---|---|---|
| 16 | 340 | 351 | 1536 | 1614 | 1852 | 1836 | 5298 | 5498 |
| 32 | 118 | 127 | 526 | 509 | 768 | 790 | 2311 | 2364 |
| 64 | 44 | 45 | 111 | 112 | 224 | 225 | 704 | 724 |
| 128 | 20 | 20 | 29 | 30 | 56 | 50 | 122 | 114 |

Geometric-mean ratio of depth (pole / plain), over units:

- k=16 pole_pca_self/pca_self: all10_median ×1.110, pairs99 ×0.996
- k=16 pole_pca_heldout/pca_heldout: all10_median ×1.086, pairs99 ×1.051
- k=32 pole_pca_self/pca_self: all10_median ×1.014, pairs99 ×1.039
- k=32 pole_pca_heldout/pca_heldout: all10_median ×1.018, pairs99 ×0.986
- k=64 pole_pca_self/pca_self: all10_median ×1.018, pairs99 ×0.981
- k=64 pole_pca_heldout/pca_heldout: all10_median ×1.020, pairs99 ×1.013
- k=128 pole_pca_self/pca_self: all10_median ×1.007, pairs99 ×0.991
- k=128 pole_pca_heldout/pca_heldout: all10_median ×1.004, pairs99 ×0.973

## Compression at matched bits (mean over units of nDCG@10 / full)

| method | bits | pca_self | pole_pca_self | pca_heldout | pole_pca_heldout |
|---|---|---|---|---|---|
| truncate | 128 | 0.0696 | 0.0382 | 0.0278 | 0.0204 |
| truncate | 256 | 0.1958 | 0.1741 | 0.0766 | 0.0641 |
| truncate | 512 | 0.3998 | 0.3877 | 0.2200 | 0.2140 |
| truncate | 1024 | 0.6126 | 0.6073 | 0.4785 | 0.4734 |
| truncate | 2048 | 0.8053 | 0.8041 | 0.7293 | 0.7274 |
| truncate | 4096 | 0.9272 | 0.9238 | 0.8993 | 0.8969 |
| waterfill | 96 | 0.7108 | 0.7104 | 0.5762 | 0.5718 |
| waterfill | 192 | 0.8605 | 0.8571 | 0.8008 | 0.7989 |
| waterfill | 384 | 0.9417 | 0.9415 | 0.9209 | 0.9167 |
| waterfill | 768 | 0.9825 | 0.9814 | 0.9739 | 0.9714 |
| waterfill | 1536 | 0.9972 | 0.9975 | 0.9955 | 0.9951 |
| waterfill | 3072 | 0.9985 | 1.0004 | 0.9999 | 0.9989 |
| waterfill_angles | 96 | 0.4197 | 0.1504 | — | — |
| waterfill_angles | 192 | 0.6087 | 0.3510 | — | — |
| waterfill_angles | 384 | 0.8157 | 0.6453 | — | — |
| waterfill_angles | 768 | 0.9298 | 0.9074 | — | — |
| waterfill_angles | 1536 | 0.9860 | 0.9758 | — | — |
| waterfill_angles | 3072 | 1.0005 | 0.9977 | — | — |
