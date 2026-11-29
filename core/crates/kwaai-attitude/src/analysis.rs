//! Corpus-level analysis: geometry, axis selection, coverage, exact progressive
//! pruning and retrieval metrics. Ports of the research prototype's
//! `geometry.py`, `ontology_axes.py` and `hierarchical_frame.py`.

use faer::{Mat, MatRef};
use serde::Serialize;

use crate::angles::tail_norms;
use crate::linalg::{dot, eigh_desc, mean_row, norm, normalize_rows, row, Rng};

/// Error from an analysis step that found a broken invariant.
#[derive(Debug, Clone)]
pub struct InvariantError(pub String);

impl std::fmt::Display for InvariantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invariant violated: {}", self.0)
    }
}

impl std::error::Error for InvariantError {}

/// Linear-interpolated percentile of a sorted slice (NumPy's default method).
pub fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let pos = q / 100.0 * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

fn sorted(mut v: Vec<f64>) -> Vec<f64> {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v
}

#[derive(Clone, Debug, Serialize)]
pub struct Anisotropy {
    pub mean_pairwise_cos: f64,
    pub mean_vector_norm: f64,
    pub pole_angle_mean_deg: f64,
    pub pole_angle_p10_deg: f64,
    pub pole_angle_p90_deg: f64,
}

/// Mean pairwise cosine (exact), mean-vector norm and the pole-angle distribution.
pub fn anisotropy(x: MatRef<'_, f64>) -> Anisotropy {
    let x = normalize_rows(x);
    let n = x.nrows() as f64;
    let mu = mean_row(x.as_ref());
    let s: Vec<f64> = mu.iter().map(|v| v * n).collect();
    let mean_pairwise_cos = (dot(&s, &s) - n) / (n * (n - 1.0));
    let nm = norm(&mu);
    let pole: Vec<f64> = mu.iter().map(|v| v / nm).collect();
    let ang: Vec<f64> = (0..x.nrows())
        .map(|i| {
            dot(&row(x.as_ref(), i), &pole)
                .clamp(-1.0, 1.0)
                .acos()
                .to_degrees()
        })
        .collect();
    let mean = ang.iter().sum::<f64>() / n;
    let s = sorted(ang);
    Anisotropy {
        mean_pairwise_cos,
        mean_vector_norm: nm,
        pole_angle_mean_deg: mean,
        pole_angle_p10_deg: percentile_sorted(&s, 10.0),
        pole_angle_p90_deg: percentile_sorted(&s, 90.0),
    }
}

/// Effective dimensionality `(Σλ)² / Σλ²` of the centered covariance.
pub fn participation_ratio(x: MatRef<'_, f64>) -> f64 {
    let mu = mean_row(x);
    let (m, d) = (x.nrows(), x.ncols());
    let z = Mat::from_fn(m, d, |i, j| x[(i, j)] - mu[j]);
    let mut c = z.transpose() * &z;
    let denom = (m - 1).max(1) as f64;
    for i in 0..d {
        for j in 0..d {
            c[(i, j)] /= denom;
        }
    }
    let (ev, _) = eigh_desc(c.as_ref());
    let ev: Vec<f64> = ev.into_iter().map(|v| v.max(0.0)).collect();
    let s: f64 = ev.iter().sum();
    let s2: f64 = ev.iter().map(|v| v * v).sum();
    s * s / s2
}

/// Stages `k` for tail-decay and pruning curves: powers of two below `n`,
/// plus `3n/8`, `3n/4` and `n` (as in the prototype).
pub fn default_ks(n: usize) -> Vec<usize> {
    let mut ks = vec![];
    let mut k = 1;
    while k < n {
        ks.push(k);
        k *= 2;
    }
    ks.push((n as f64 * 0.375) as usize);
    ks.push((n as f64 * 0.75) as usize);
    ks.push(n);
    ks.sort_unstable();
    ks.dedup();
    ks
}

fn median(v: Vec<f64>) -> f64 {
    let s = sorted(v);
    let m = s.len();
    if m % 2 == 1 {
        s[m / 2]
    } else {
        0.5 * (s[m / 2 - 1] + s[m / 2])
    }
}

/// Smallest `k` with median tail norm `s_k ≤ target` (`n` if never).
pub fn k_for_tail(y: MatRef<'_, f64>, target: f64) -> usize {
    let t = tail_norms(y);
    for k in 0..=y.ncols() {
        if median((0..t.nrows()).map(|i| t[(i, k)]).collect()) <= target {
            return k;
        }
    }
    y.ncols()
}

/// Pole (unit corpus mean), off-pole second moment `M = YᵀY/N` (Y = rows with
/// the pole component removed) and its trace.
pub fn off_pole_moment(d: MatRef<'_, f64>) -> (Vec<f64>, Mat<f64>, f64) {
    let mu = mean_row(d);
    let nm = norm(&mu);
    let pole: Vec<f64> = mu.iter().map(|v| v / nm).collect();
    let (m, n) = (d.nrows(), d.ncols());
    let proj: Vec<f64> = (0..m).map(|i| dot(&row(d, i), &pole)).collect();
    let y = Mat::from_fn(m, n, |i, j| d[(i, j)] - proj[i] * pole[j]);
    let mut mm = y.transpose() * &y;
    for i in 0..n {
        for j in 0..n {
            mm[(i, j)] /= m as f64;
        }
    }
    let total = (0..n).map(|i| mm[(i, i)]).sum();
    (pole, mm, total)
}

/// Top-`k` eigenvectors of `m` as unit rows.
pub fn pca_axes(m: MatRef<'_, f64>, k: usize) -> Mat<f64> {
    let (_, v) = eigh_desc(m);
    Mat::from_fn(k.min(v.ncols()), v.nrows(), |a, j| v[(j, a)])
}

/// Candidate concept directions prepared for selection: centered on their own
/// mean (removes the vocabulary's shared "definition style") and with the pole removed.
pub fn prepare_candidates(e: MatRef<'_, f64>, pole: &[f64]) -> Mat<f64> {
    let mu = mean_row(e);
    let centered = e.nrows() > 1;
    let (m, n) = (e.nrows(), e.ncols());
    let mut a = Mat::from_fn(m, n, |i, j| e[(i, j)] - if centered { mu[j] } else { 0.0 });
    for i in 0..m {
        let p = dot(&row(a.as_ref(), i), pole);
        for j in 0..n {
            a[(i, j)] -= p * pole[j];
        }
    }
    a
}

/// Result of greedy axis selection.
#[derive(Clone, Debug)]
pub struct Greedy {
    pub picked: Vec<usize>,
    /// Selected axes as unit rows, in pick order (orthonormal).
    pub axes: Mat<f64>,
    /// For each pick: share of the concept's direction its axis keeps.
    pub retained: Vec<f64>,
}

/// Greedy forward selection of `k` candidate rows maximizing the energy
/// `qᵀMq` each adds after Gram-Schmidt against earlier picks (and `init`, if
/// given). `allowed` restricts the pool; `floor` rejects candidates that keep
/// less than that share of their own direction. Rank-1 updates: `O(n·d)` per step.
pub fn greedy_axes(
    cand: MatRef<'_, f64>,
    m: MatRef<'_, f64>,
    k: usize,
    allowed: Option<&[bool]>,
    floor: f64,
    init: Option<MatRef<'_, f64>>,
) -> Greedy {
    let (nc, d) = (cand.nrows(), cand.ncols());
    let orig: Vec<f64> = (0..nc).map(|i| norm(&row(cand, i)) + 1e-12).collect();
    let mut a = cand.to_owned();
    if let Some(q0) = init {
        let coef = &a * q0.transpose(); // nc x k0
        a -= &coef * q0;
    }
    let am = &a * m;
    let mut norms2: Vec<f64> = (0..nc)
        .map(|i| (0..d).map(|j| a[(i, j)] * a[(i, j)]).sum())
        .collect();
    let mut quad: Vec<f64> = (0..nc)
        .map(|i| (0..d).map(|j| am[(i, j)] * a[(i, j)]).sum())
        .collect();
    let mut ok: Vec<bool> = allowed.map_or_else(|| vec![true; nc], |v| v.to_vec());
    let (mut picked, mut axes, mut retained) = (vec![], vec![], vec![]);
    for _ in 0..k {
        let mut best = (usize::MAX, f64::NEG_INFINITY);
        for i in 0..nc {
            let ret = norms2[i].max(0.0).sqrt() / orig[i];
            if ok[i] && ret >= floor && norms2[i] > 1e-8 {
                let s = quad[i] / norms2[i];
                if s > best.1 {
                    best = (i, s);
                }
            }
        }
        if best.0 == usize::MAX {
            break;
        }
        let j = best.0;
        let nj = norms2[j].sqrt();
        let q: Vec<f64> = (0..d).map(|t| a[(j, t)] / nj).collect();
        retained.push(nj / orig[j]);
        picked.push(j);
        ok[j] = false;
        let mq: Vec<f64> = (0..d)
            .map(|r| (0..d).map(|c| m[(r, c)] * q[c]).sum())
            .collect();
        let qmq = dot(&q, &mq);
        for i in 0..nc {
            let ai = row(a.as_ref(), i);
            let aq = dot(&ai, &q);
            let amq = dot(&ai, &mq);
            quad[i] = quad[i] - 2.0 * aq * amq + aq * aq * qmq;
            norms2[i] -= aq * aq;
            for t in 0..d {
                a[(i, t)] -= aq * q[t];
            }
        }
        axes.push(q);
    }
    let axes = Mat::from_fn(axes.len(), d, |i, j| axes[i][j]);
    Greedy {
        picked,
        axes,
        retained,
    }
}

/// Orthonormal rows spanning `v`'s rows after removing the pole (modified Gram-Schmidt).
pub fn orthonormal_off_pole(v: MatRef<'_, f64>, pole: &[f64]) -> Mat<f64> {
    let mut out: Vec<Vec<f64>> = vec![];
    for i in 0..v.nrows() {
        let mut r = row(v, i);
        let p = dot(&r, pole);
        r.iter_mut().zip(pole).for_each(|(a, b)| *a -= p * b);
        for q in &out {
            let c = dot(&r, q);
            r.iter_mut().zip(q).for_each(|(a, b)| *a -= c * b);
        }
        let nr = norm(&r);
        if nr > 1e-8 {
            out.push(r.iter().map(|x| x / nr).collect());
        }
    }
    let d = v.ncols();
    Mat::from_fn(out.len(), d, |i, j| out[i][j])
}

/// Random orthonormal directions orthogonal to the pole.
pub fn random_axes(k: usize, pole: &[f64], seed: u64) -> Mat<f64> {
    let mut rng = Rng::new(seed);
    let g = Mat::from_fn(k, pole.len(), |_, _| rng.normal());
    orthonormal_off_pole(g.as_ref(), pole)
}

/// Share of off-pole energy captured by the first `k` axes, for each `k`
/// (`None` if fewer axes are available).
pub fn coverage_curve(
    axes: MatRef<'_, f64>,
    m: MatRef<'_, f64>,
    total: f64,
    ks: &[usize],
) -> Vec<Option<f64>> {
    let am = axes * m;
    let per: Vec<f64> = (0..axes.nrows())
        .map(|i| (0..axes.ncols()).map(|j| am[(i, j)] * axes[(i, j)]).sum())
        .collect();
    ks.iter()
        .map(|&k| (axes.nrows() >= k).then(|| per[..k].iter().sum::<f64>() / total))
        .collect()
}

#[derive(Clone, Debug, Serialize)]
pub struct Pruning {
    pub k: Vec<usize>,
    pub alive_frac: Vec<f64>,
    pub alive_frac_oracle: Vec<f64>,
    pub read_fraction: f64,
}

/// Exact progressive top-`topk` search with the prefix/tail bound (LEMP-INCR /
/// FEXIPRO style), all candidates advancing in lockstep through stages `ks`.
/// Returns an error if any true top-`topk` document is ever pruned.
pub fn progressive_pruning(
    yq: MatRef<'_, f64>,
    yd: MatRef<'_, f64>,
    ks: &[usize],
    topk: usize,
) -> Result<Pruning, InvariantError> {
    let (nq, nd, n) = (yq.nrows(), yd.nrows(), yd.ncols());
    let (tq, td) = (tail_norms(yq), tail_norms(yd));
    let full = yq * yd.transpose();
    let mut true_cut = vec![0.0; nq];
    for i in 0..nq {
        let s = sorted((0..nd).map(|j| -full[(i, j)]).collect());
        true_cut[i] = -s[topk.min(nd) - 1];
    }
    let mut alive = vec![vec![true; nd]; nq];
    let mut alive_o = vec![vec![true; nd]; nq];
    let mut thr = vec![f64::NEG_INFINITY; nq];
    let (mut fr, mut fo) = (vec![], vec![]);
    let mut reads = 0.0;
    let mut prev = 0;
    for &k in ks {
        let alive_mean = alive.iter().flatten().filter(|&&a| a).count() as f64 / (nq * nd) as f64;
        reads += alive_mean * (k - prev) as f64;
        for i in 0..nq {
            let mut lbs: Vec<f64> = Vec::with_capacity(nd);
            let mut pre = vec![0.0; nd];
            for (j, p) in pre.iter_mut().enumerate() {
                *p = (0..k).map(|t| yq[(i, t)] * yd[(j, t)]).sum();
                if alive[i][j] {
                    lbs.push(-(*p - tq[(i, k)] * td[(j, k)]));
                }
            }
            let lbs = sorted(lbs);
            if lbs.len() >= topk {
                thr[i] = thr[i].max(-lbs[topk - 1]);
            }
            for j in 0..nd {
                let ub = pre[j] + tq[(i, k)] * td[(j, k)];
                if ub < thr[i] - 1e-12 {
                    alive[i][j] = false;
                }
                if ub < true_cut[i] - 1e-12 {
                    alive_o[i][j] = false;
                }
                if full[(i, j)] >= true_cut[i] && !alive[i][j] {
                    return Err(InvariantError(format!(
                        "exact pruning dropped a true top-{topk} result at k={k}"
                    )));
                }
            }
        }
        fr.push(alive.iter().flatten().filter(|&&a| a).count() as f64 / (nq * nd) as f64);
        fo.push(alive_o.iter().flatten().filter(|&&a| a).count() as f64 / (nq * nd) as f64);
        prev = k;
    }
    Ok(Pruning {
        k: ks.to_vec(),
        alive_frac: fr,
        alive_frac_oracle: fo,
        read_fraction: reads / n as f64,
    })
}

/// Scores of renormalized `k`-dim prefixes: `(q_{1:k}/‖·‖)·(x_{1:k}/‖·‖)`.
pub fn prefix_scores(yq: MatRef<'_, f64>, yd: MatRef<'_, f64>, k: usize) -> Mat<f64> {
    let cut =
        |y: MatRef<'_, f64>| normalize_rows(Mat::from_fn(y.nrows(), k, |i, j| y[(i, j)]).as_ref());
    let (a, b) = (cut(yq), cut(yd));
    &a * b.transpose()
}

/// Share of queries (with any label) whose top-`k` contains a labelled item; NaN if none.
pub fn hit_at_k(scores: MatRef<'_, f64>, labels: &[Vec<usize>], k: usize) -> f64 {
    let mut hits = vec![];
    for (i, lab) in labels.iter().enumerate() {
        if lab.is_empty() {
            continue;
        }
        let mut idx: Vec<usize> = (0..scores.ncols()).collect();
        idx.sort_by(|&a, &b| {
            scores[(i, b)]
                .partial_cmp(&scores[(i, a)])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.push(idx[..k.min(idx.len())].iter().any(|j| lab.contains(j)));
    }
    if hits.is_empty() {
        f64::NAN
    } else {
        hits.iter().filter(|&&h| h).count() as f64 / hits.len() as f64
    }
}

/// Mean nDCG@k with graded relevance and linear gain (as `trec_eval` /
/// `pytrec_eval`'s `ndcg_cut`, which BEIR reports). `rels[i]` lists
/// `(document column, grade > 0)` for query row `i`; queries with no judged
/// document in the scored set are skipped. Ties keep column order.
pub fn ndcg_at_k(scores: MatRef<'_, f64>, rels: &[Vec<(usize, f64)>], k: usize) -> f64 {
    let ranked: Vec<Vec<usize>> = (0..rels.len())
        .map(|i| {
            if rels[i].is_empty() {
                return vec![];
            }
            let mut idx: Vec<usize> = (0..scores.ncols()).collect();
            idx.sort_by(|&a, &b| {
                scores[(i, b)]
                    .partial_cmp(&scores[(i, a)])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            idx.truncate(k);
            idx
        })
        .collect();
    ndcg_ranked(&ranked, rels, k)
}

/// Mean nDCG@k of ranked lists (best first), as [`ndcg_at_k`]: linear gain,
/// queries with no judged document skipped, NaN if none remain.
pub fn ndcg_ranked(ranked: &[Vec<usize>], rels: &[Vec<(usize, f64)>], k: usize) -> f64 {
    let mut vals = vec![];
    for (list, rel) in ranked.iter().zip(rels) {
        if rel.is_empty() {
            continue;
        }
        let grade = |j: usize| rel.iter().find(|(d, _)| *d == j).map_or(0.0, |(_, g)| *g);
        let dcg: f64 = list
            .iter()
            .take(k)
            .enumerate()
            .map(|(r, &j)| grade(j) / ((r + 2) as f64).log2())
            .sum();
        let mut ideal: Vec<f64> = rel.iter().map(|(_, g)| *g).collect();
        ideal.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        let idcg: f64 = ideal
            .iter()
            .take(k)
            .enumerate()
            .map(|(r, g)| g / ((r + 2) as f64).log2())
            .sum();
        vals.push(if idcg > 0.0 { dcg / idcg } else { 0.0 });
    }
    if vals.is_empty() {
        f64::NAN
    } else {
        vals.iter().sum::<f64>() / vals.len() as f64
    }
}

/// For each query row, the `l` columns with the highest scores, best first.
/// Ties go to the lower column, so the result is deterministic.
pub fn top_l(scores: MatRef<'_, f64>, l: usize) -> Vec<Vec<usize>> {
    let l = l.min(scores.ncols());
    (0..scores.nrows())
        .map(|i| {
            let cmp =
                |a: &usize, b: &usize| scores[(i, *b)].total_cmp(&scores[(i, *a)]).then(a.cmp(b));
            let mut idx: Vec<usize> = (0..scores.ncols()).collect();
            if l > 0 && l < idx.len() {
                idx.select_nth_unstable_by(l - 1, cmp);
                idx.truncate(l);
            }
            idx.sort_unstable_by(cmp);
            idx
        })
        .collect()
}

/// Two-stage search: keep the first `l` of each shortlist (best first), re-rank
/// them by `full` scores and return the best `k` of each (ties: lower column).
pub fn rerank(
    shortlists: &[Vec<usize>],
    l: usize,
    full: MatRef<'_, f64>,
    k: usize,
) -> Vec<Vec<usize>> {
    shortlists
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut c: Vec<usize> = s.iter().take(l).copied().collect();
            c.sort_unstable_by(|a, b| full[(i, *b)].total_cmp(&full[(i, *a)]).then(a.cmp(b)));
            c.truncate(k);
            c
        })
        .collect()
}

/// Area under the ROC curve (Mann-Whitney U with average ranks for ties).
pub fn auc(scores: &[f64], labels: &[bool]) -> f64 {
    let mut idx: Vec<usize> = (0..scores.len()).collect();
    idx.sort_by(|&a, &b| {
        scores[a]
            .partial_cmp(&scores[b])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut ranks = vec![0.0; scores.len()];
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && scores[idx[j + 1]] == scores[idx[i]] {
            j += 1;
        }
        let r = (i + j) as f64 / 2.0 + 1.0;
        for t in i..=j {
            ranks[idx[t]] = r;
        }
        i = j + 1;
    }
    let npos = labels.iter().filter(|&&l| l).count() as f64;
    let nneg = labels.len() as f64 - npos;
    let rpos: f64 = ranks
        .iter()
        .zip(labels)
        .filter(|(_, &l)| l)
        .map(|(r, _)| r)
        .sum();
    (rpos - npos * (npos + 1.0) / 2.0) / (npos * nneg)
}
