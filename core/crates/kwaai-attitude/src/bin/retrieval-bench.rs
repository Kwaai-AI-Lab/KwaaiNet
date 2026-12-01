//! `retrieval-bench`: two-stage prefix search and held-out frames on a BEIR unit.
//!
//! ```text
//! retrieval-bench --cache <dir> --kb <DS> --model <model> --stage 1|10|100 \
//!                 --fit-from <DS,DS,...> --out <file.json>
//! ```
//!
//! Questions this answers (research plan H11 and the transfer caveat):
//!
//! * **Two-stage search.** Shortlist the `L` best documents by the cosine of
//!   the first `k` coordinates in a frame, re-rank the shortlist by the full
//!   cosine, report nDCG@10 and how many of the exact top 10 survive. Cost is
//!   `k/n + L/N` of a full scan's multiply-adds per query.
//! * **Held-out frame.** `pca_heldout` is fitted on other corpora
//!   (`--fit-from`, same model; up to 10,000 evenly spaced documents from each)
//!   and never sees the corpus being searched. `pca_self` is fitted on it.
//!   `own` is the model's coordinate order; `random` a Haar rotation.
//! * **Pole first.** `pole_pca_self` / `pole_pca_heldout` put the corpus mean
//!   direction first and PCA of the remainder after it (`Frame::pole_pca`).
//!   Per frame the unit also reports the share of each document's (uncentred)
//!   squared length and of the corpus (centred) variance in the first `k`
//!   coordinates, and how deep the prefix ranking must go to hold each query's
//!   exact top 10 (`depth`).
//!
//! Inputs are the same cache files as `attitude-bench --suite beir`. The unit
//! runs twice in-process and the two results must be byte-identical.
//! Exit codes: 0 ok, 2 bad input, 3 invariant or determinism failure.

use std::path::PathBuf;
use std::process::ExitCode;

use faer::Mat;
use kwaai_attitude::analysis::{ndcg_ranked, prefix_scores, rerank, top_l};
use kwaai_attitude::beir::{heldout_pool, load_unit, mask};
use kwaai_attitude::Frame;
use serde_json::{json, Value};

const KS: [usize; 4] = [16, 32, 64, 128];
const ENERGY_KS: [usize; 5] = [8, 16, 32, 64, 128];
const LS: [usize; 6] = [20, 50, 100, 200, 500, 1000];
const FIT_PER_CORPUS: usize = 10_000;

struct Args {
    cache: PathBuf,
    kb: String,
    model: String,
    stage: u32,
    fit_from: Vec<String>,
    out: PathBuf,
}

enum Fail {
    Input(String),
    Invariant(String),
}

fn parse_args() -> Result<Args, String> {
    let a: Vec<String> = std::env::args().collect();
    let usage = "usage: retrieval-bench --cache DIR --kb DS --model M --stage 1|10|100 --fit-from DS,DS,... --out FILE";
    let get = |flag: &str| -> Result<String, String> {
        a.iter()
            .position(|x| x == flag)
            .and_then(|i| a.get(i + 1).cloned())
            .ok_or_else(|| format!("missing {flag}\n{usage}"))
    };
    let stage: u32 = get("--stage")?
        .parse()
        .map_err(|_| "--stage must be 1, 10 or 100")?;
    if ![1, 10, 100].contains(&stage) {
        return Err("--stage must be 1, 10 or 100".into());
    }
    let kb = get("--kb")?;
    let fit_from: Vec<String> = get("--fit-from")?
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if fit_from.is_empty() || fit_from.contains(&kb) {
        return Err("--fit-from must list other corpora, not the one searched".into());
    }
    Ok(Args {
        cache: PathBuf::from(get("--cache")?),
        kb,
        model: get("--model")?,
        stage,
        fit_from,
        out: PathBuf::from(get("--out")?),
    })
}

/// The first `k` coordinates of `x` in frame `f` (rows of `f.r` are axes).
fn lead(f: &Frame, x: &Mat<f64>, k: usize) -> Mat<f64> {
    let r = Mat::from_fn(k, f.r.ncols(), |i, j| f.r[(i, j)]);
    x * r.transpose()
}

fn run_unit(a: &Args) -> Result<Value, Fail> {
    let bd = a.cache.join("beir");
    let u = load_unit(&bd, &a.kb, &a.model, a.stage).map_err(Fail::Input)?;
    let (d, q, rels, exclude) = (u.d, u.q, u.rels, u.exclude);
    let (nd, n) = (d.nrows(), d.ncols());
    let mask = |s: Mat<f64>| mask(s, &exclude);
    let mut checks: Vec<String> = vec![];

    // frames; the held-out PCA never sees this corpus
    let pool = heldout_pool(&bd, &a.fit_from, &a.model, FIT_PER_CORPUS).map_err(Fail::Input)?;
    let n_fit = pool.nrows();
    let frames: Vec<(&str, Frame)> = vec![
        ("pca_self", Frame::pca(d.as_ref())),
        ("pca_heldout", Frame::pca(pool.as_ref())),
        ("own", Frame::raw(n)),
        ("random", Frame::random(n, 0)),
        ("pole_pca_self", Frame::pole_pca(d.as_ref())),
        ("pole_pca_heldout", Frame::pole_pca(pool.as_ref())),
    ];
    drop(pool);
    for (name, f) in &frames {
        let rrt = &f.r * f.r.transpose();
        let err = (0..n)
            .flat_map(|i| (0..n).map(move |j| (i, j)))
            .map(|(i, j)| (rrt[(i, j)] - if i == j { 1.0 } else { 0.0 }).abs())
            .fold(0.0, f64::max);
        if err > 1e-9 {
            return Err(Fail::Invariant(format!(
                "{name} frame not orthogonal ({err:e})"
            )));
        }
    }
    checks.push("frames orthogonal (1e-9)".into());
    // how alike the two PCA frames' leading 64-d subspaces are (1 = same subspace)
    let k64 = 64.min(n);
    let a64 = Mat::from_fn(k64, n, |i, j| frames[0].1.r[(i, j)]);
    let b64 = Mat::from_fn(k64, n, |i, j| frames[1].1.r[(i, j)]);
    let s = &a64 * b64.transpose();
    let overlap = |s: &Mat<f64>| {
        (0..k64)
            .flat_map(|i| (0..k64).map(move |j| (i, j)))
            .map(|(i, j)| s[(i, j)].powi(2))
            .sum::<f64>()
            / k64 as f64
    };
    let overlap64 = overlap(&s);
    let pa64 = Mat::from_fn(k64, n, |i, j| frames[4].1.r[(i, j)]);
    let pb64 = Mat::from_fn(k64, n, |i, j| frames[5].1.r[(i, j)]);
    let pole_overlap64 = overlap(&(&pa64 * pb64.transpose()));
    // total centred variance of the documents (trace of the covariance)
    let dmean = kwaai_attitude::linalg::mean_row(d.as_ref());
    let total_var = (0..nd)
        .map(|i| (0..n).map(|j| (d[(i, j)] - dmean[j]).powi(2)).sum::<f64>())
        .sum::<f64>()
        / nd as f64;

    // exact search
    let full = mask(&q * d.transpose());
    let exact = top_l(full.as_ref(), 10);
    let full_ndcg = ndcg_ranked(&exact, &rels, 10);

    let ks: Vec<usize> = KS.iter().copied().filter(|&k| k < n).collect();
    let ls: Vec<usize> = LS.iter().copied().filter(|&l| l < nd).collect();
    let lmax = *ls.last().unwrap_or(&10);
    let mut out_frames = serde_json::Map::new();
    let mut energy = serde_json::Map::new();
    let mut energy_k = serde_json::Map::new();
    let mut variance_k = serde_json::Map::new();
    let kmax = *ks.iter().max().unwrap();
    for (name, f) in &frames {
        let yq = lead(f, &q, kmax);
        let yd = lead(f, &d, kmax);
        let e64 = (0..nd)
            .map(|i| (0..k64).map(|j| yd[(i, j)].powi(2)).sum::<f64>())
            .sum::<f64>()
            / nd as f64;
        energy.insert((*name).into(), json!(e64));
        let mut ek = serde_json::Map::new();
        let mut vk = serde_json::Map::new();
        for &k in ENERGY_KS.iter().filter(|&&k| k <= kmax) {
            let e = (0..nd)
                .map(|i| (0..k).map(|j| yd[(i, j)].powi(2)).sum::<f64>())
                .sum::<f64>()
                / nd as f64;
            let v = (0..k)
                .map(|j| {
                    let mu = (0..nd).map(|i| yd[(i, j)]).sum::<f64>() / nd as f64;
                    (0..nd).map(|i| (yd[(i, j)] - mu).powi(2)).sum::<f64>() / nd as f64
                })
                .sum::<f64>()
                / total_var;
            ek.insert(k.to_string(), json!(e));
            vk.insert(k.to_string(), json!(v));
        }
        energy_k.insert((*name).into(), Value::Object(ek));
        variance_k.insert((*name).into(), Value::Object(vk));
        let mut per_k = serde_json::Map::new();
        for &k in &ks {
            let ps = mask(prefix_scores(yq.as_ref(), yd.as_ref(), k));
            let sl = top_l(ps.as_ref(), lmax);
            let depth = depth_stats(&ps, &exact);
            drop(ps);
            let prefix_ndcg = ndcg_ranked(&sl, &rels, 10);
            let mut per_l = serde_json::Map::new();
            let mut last_overlap = -1.0;
            for &l in &ls {
                let rr = rerank(&sl, l, full.as_ref(), 10);
                let overlap = rr
                    .iter()
                    .zip(&exact)
                    .map(|(r, e)| {
                        r.iter().filter(|x| e.contains(x)).count() as f64 / e.len().max(1) as f64
                    })
                    .sum::<f64>()
                    / rr.len() as f64;
                // a document of the exact top 10 that is in the shortlist always
                // re-ranks into the top 10, so overlap cannot fall as L grows
                if overlap + 1e-12 < last_overlap {
                    return Err(Fail::Invariant(format!(
                        "{name} k={k}: overlap fell at L={l}"
                    )));
                }
                last_overlap = overlap;
                per_l.insert(
                    l.to_string(),
                    json!({
                        "ndcg@10": ndcg_ranked(&rr, &rels, 10),
                        "exact_top10_kept": overlap,
                        "cost": k as f64 / n as f64 + l as f64 / nd as f64,
                    }),
                );
            }
            per_k.insert(
                k.to_string(),
                json!({"prefix_only_ndcg@10": prefix_ndcg, "two_stage": per_l, "depth": depth}),
            );
        }
        out_frames.insert((*name).into(), Value::Object(per_k));
    }
    checks.push("exact top-10 kept never falls as the shortlist grows".into());

    Ok(json!({
        "kb": a.kb,
        "model": a.model,
        "stage_pct": a.stage,
        "n_docs": nd,
        "n_queries": q.nrows(),
        "dim": n,
        "n_excluded_identical": exclude.len(),
        "fit_from": a.fit_from,
        "n_fit_heldout": n_fit,
        "pca_subspace_overlap64": overlap64,
        "pole_pca_subspace_overlap64": pole_overlap64,
        "energy_in_first64": energy,
        "energy_in_first_k": energy_k,
        "variance_in_first_k": variance_k,
        "full_ndcg@10": full_ndcg,
        "frames": out_frames,
        "validation": {"checks": checks},
    }))
}

/// How deep a prefix ranking must go to hold the exact top 10.
///
/// For each query, the 1-based prefix rank of each exact top-10 document
/// (ties: lower column first, as in `top_l`). Reports the per-query depth that
/// holds all of them (median, p90, mean) and the depth that holds 95% / 99% of
/// all (query, document) pairs.
fn depth_stats(ps: &Mat<f64>, exact: &[Vec<usize>]) -> Value {
    let mut per_query: Vec<f64> = vec![];
    let mut pairs: Vec<f64> = vec![];
    for (i, ex) in exact.iter().enumerate() {
        let mut worst = 0usize;
        for &e in ex {
            let se = ps[(i, e)];
            let rank = 1 + (0..ps.ncols())
                .filter(|&j| {
                    let c = ps[(i, j)].total_cmp(&se);
                    c.is_gt() || (c.is_eq() && j < e)
                })
                .count();
            worst = worst.max(rank);
            pairs.push(rank as f64);
        }
        if !ex.is_empty() {
            per_query.push(worst as f64);
        }
    }
    let q = |v: &mut Vec<f64>, p: f64| -> f64 {
        if v.is_empty() {
            return f64::NAN;
        }
        v.sort_by(f64::total_cmp);
        v[((v.len() as f64 * p).ceil() as usize).clamp(1, v.len()) - 1]
    };
    let mean = per_query.iter().sum::<f64>() / per_query.len().max(1) as f64;
    json!({
        "all10_median": q(&mut per_query, 0.5),
        "all10_p90": q(&mut per_query, 0.9),
        "all10_mean": mean,
        "pairs95": q(&mut pairs, 0.95),
        "pairs99": q(&mut pairs, 0.99),
    })
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match (run_unit(&args), run_unit(&args)) {
        (Ok(mut a), Ok(b)) => {
            if serde_json::to_string(&a).ok() != serde_json::to_string(&b).ok() {
                eprintln!("determinism check failed: two in-process runs differ");
                return ExitCode::from(3);
            }
            a["validation"]["determinism"] = json!("two in-process runs byte-identical");
            if let Err(e) = std::fs::write(&args.out, serde_json::to_string_pretty(&a).unwrap()) {
                eprintln!("write {}: {e}", args.out.display());
                return ExitCode::from(2);
            }
            ExitCode::SUCCESS
        }
        (Err(Fail::Input(e)), _) | (_, Err(Fail::Input(e))) => {
            eprintln!("input error: {e}");
            ExitCode::from(2)
        }
        (Err(Fail::Invariant(e)), _) | (_, Err(Fail::Invariant(e))) => {
            eprintln!("INVARIANT FAILED: {e}");
            ExitCode::from(3)
        }
    }
}
