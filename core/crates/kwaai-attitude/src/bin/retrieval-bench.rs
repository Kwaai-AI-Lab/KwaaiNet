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
//!
//! Inputs are the same cache files as `attitude-bench --suite beir`. The unit
//! runs twice in-process and the two results must be byte-identical.
//! Exit codes: 0 ok, 2 bad input, 3 invariant or determinism failure.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use faer::Mat;
use kwaai_attitude::analysis::{ndcg_ranked, prefix_scores, rerank, top_l};
use kwaai_attitude::linalg::normalize_rows;
use kwaai_attitude::npy::read_matrix;
use kwaai_attitude::Frame;
use serde_json::{json, Value};

const KS: [usize; 3] = [32, 64, 128];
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

fn read_json(p: &Path) -> Result<Value, Fail> {
    let s = std::fs::read_to_string(p).map_err(|e| Fail::Input(format!("{}: {e}", p.display())))?;
    serde_json::from_str(&s).map_err(|e| Fail::Input(format!("{}: {e}", p.display())))
}

fn indices(v: &Value) -> Vec<usize> {
    v.as_array().map_or(vec![], |v| {
        v.iter()
            .filter_map(|x| x.as_u64().map(|u| u as usize))
            .collect()
    })
}

/// Unit-normalised rows `idx` of a cached embedding matrix; error on NaN (not encoded).
fn embeddings(p: &Path, idx: &[usize]) -> Result<Mat<f64>, Fail> {
    let all = read_matrix(p).map_err(|e| Fail::Input(format!("{}: {e}", p.display())))?;
    if let Some(&i) = idx.iter().find(|&&i| i >= all.nrows()) {
        return Err(Fail::Input(format!(
            "{}: row {i} out of range",
            p.display()
        )));
    }
    let m = Mat::from_fn(idx.len(), all.ncols(), |i, j| all[(idx[i], j)]);
    if (0..m.nrows()).any(|i| (0..m.ncols()).any(|j| m[(i, j)].is_nan())) {
        return Err(Fail::Input(format!(
            "{}: sampled rows not encoded",
            p.display()
        )));
    }
    Ok(normalize_rows(m.as_ref()))
}

/// The first `k` coordinates of `x` in frame `f` (rows of `f.r` are axes).
fn lead(f: &Frame, x: &Mat<f64>, k: usize) -> Mat<f64> {
    let r = Mat::from_fn(k, f.r.ncols(), |i, j| f.r[(i, j)]);
    x * r.transpose()
}

fn run_unit(a: &Args) -> Result<Value, Fail> {
    let bd = a.cache.join("beir");
    let tag = format!("s{}pct", a.stage);
    let view = read_json(&bd.join(format!("{}__{tag}.json", a.kb)))?;
    let idx = indices(&read_json(&bd.join(format!("sample_{}_{tag}.json", a.kb)))?);
    let d = embeddings(
        &bd.join(format!("{}__{}__chunks_clean.npy", a.kb, a.model)),
        &idx,
    )?;
    let qp = bd.join(format!("{}__{}__questions_{tag}.npy", a.kb, a.model));
    let q = normalize_rows(
        read_matrix(&qp)
            .map_err(|e| Fail::Input(format!("{}: {e}", qp.display())))?
            .as_ref(),
    );
    let (nd, n) = (d.nrows(), d.ncols());
    if q.ncols() != n {
        return Err(Fail::Input(format!(
            "query dim {} != doc dim {n}",
            q.ncols()
        )));
    }

    // graded qrels and BEIR's identical-id exclusions, mapped into sample positions
    let pos: HashMap<usize, usize> = idx.iter().enumerate().map(|(p, &i)| (i, p)).collect();
    let rows = view["qrels"].as_array().cloned().unwrap_or_default();
    if rows.len() != q.nrows() {
        return Err(Fail::Input(format!(
            "{} qrels rows for {} queries",
            rows.len(),
            q.nrows()
        )));
    }
    let rels: Vec<Vec<(usize, f64)>> = rows
        .iter()
        .map(|r| {
            r.as_array().map_or(vec![], |r| {
                r.iter()
                    .filter_map(|x| Some((*pos.get(&(x[0].as_u64()? as usize))?, x[1].as_f64()?)))
                    .collect()
            })
        })
        .collect();
    if let Some(i) = rels.iter().position(Vec::is_empty) {
        return Err(Fail::Input(format!(
            "query {i} has no judged document in the sample"
        )));
    }
    let exclude: Vec<(usize, usize)> = view["exclude"].as_array().map_or(vec![], |rs| {
        rs.iter()
            .enumerate()
            .flat_map(|(qi, r)| {
                indices(r)
                    .into_iter()
                    .filter_map(|dd| pos.get(&dd).map(|&p| (qi, p)))
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    let mask = |mut s: Mat<f64>| {
        for &(qi, p) in &exclude {
            s[(qi, p)] = f64::NEG_INFINITY;
        }
        s
    };
    let mut checks: Vec<String> = vec![];

    // frames; the held-out PCA never sees this corpus
    let mut pool_rows: Vec<Mat<f64>> = vec![];
    for ds in &a.fit_from {
        let all = indices(&read_json(&bd.join(format!("sample_{ds}_s100pct.json")))?);
        let m = FIT_PER_CORPUS.min(all.len());
        let pick: Vec<usize> = (0..m).map(|i| all[i * all.len() / m]).collect();
        pool_rows.push(embeddings(
            &bd.join(format!("{ds}__{}__chunks_clean.npy", a.model)),
            &pick,
        )?);
    }
    let n_fit: usize = pool_rows.iter().map(Mat::nrows).sum();
    let mut pool = Mat::<f64>::zeros(n_fit, n);
    let mut r0 = 0;
    for m in &pool_rows {
        for i in 0..m.nrows() {
            for j in 0..n {
                pool[(r0 + i, j)] = m[(i, j)];
            }
        }
        r0 += m.nrows();
    }
    drop(pool_rows);
    let frames: Vec<(&str, Frame)> = vec![
        ("pca_self", Frame::pca(d.as_ref())),
        ("pca_heldout", Frame::pca(pool.as_ref())),
        ("own", Frame::raw(n)),
        ("random", Frame::random(n, 0)),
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
    let overlap64 = (0..k64)
        .flat_map(|i| (0..k64).map(move |j| (i, j)))
        .map(|(i, j)| s[(i, j)].powi(2))
        .sum::<f64>()
        / k64 as f64;

    // exact search
    let full = mask(&q * d.transpose());
    let exact = top_l(full.as_ref(), 10);
    let full_ndcg = ndcg_ranked(&exact, &rels, 10);

    let ks: Vec<usize> = KS.iter().copied().filter(|&k| k < n).collect();
    let ls: Vec<usize> = LS.iter().copied().filter(|&l| l < nd).collect();
    let lmax = *ls.last().unwrap_or(&10);
    let mut out_frames = serde_json::Map::new();
    let mut energy = serde_json::Map::new();
    let kmax = *ks.iter().max().unwrap();
    for (name, f) in &frames {
        let yq = lead(f, &q, kmax);
        let yd = lead(f, &d, kmax);
        let e64 = (0..nd)
            .map(|i| (0..k64).map(|j| yd[(i, j)].powi(2)).sum::<f64>())
            .sum::<f64>()
            / nd as f64;
        energy.insert((*name).into(), json!(e64));
        let mut per_k = serde_json::Map::new();
        for &k in &ks {
            let ps = mask(prefix_scores(yq.as_ref(), yd.as_ref(), k));
            let sl = top_l(ps.as_ref(), lmax);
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
                json!({"prefix_only_ndcg@10": prefix_ndcg, "two_stage": per_l}),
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
        "energy_in_first64": energy,
        "full_ndcg@10": full_ndcg,
        "frames": out_frames,
        "validation": {"checks": checks},
    }))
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
