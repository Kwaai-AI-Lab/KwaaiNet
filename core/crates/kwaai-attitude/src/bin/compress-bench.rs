//! `compress-bench`: retrieval quality against bits per document on a BEIR unit.
//!
//! ```text
//! compress-bench --cache <dir> --kb <DS> --model <model> --stage 1|10|100 \
//!                --fit-from <DS,DS,...> --out <file.json>
//! ```
//!
//! Forgetting as compression. Documents are stored with fewer bits; queries stay
//! at full precision; retrieval is scored by nDCG@10 against BEIR's qrels.
//! Graded forgetting keeps every document but drops detail; binary forgetting
//! (the DreamRAG forgetting rule's shape) keeps some documents whole and drops
//! the rest. Methods (each a rate–distortion curve):
//!
//! * `truncate` — first `k` frame coordinates as float32, the rest forgotten
//!   (reconstructed at their corpus mean); bits = 32k.
//! * `waterfill` — every coordinate gets bits by reverse water-filling on its
//!   variance in the frame; bits = budget.
//! * `waterfill_angles` — the same coder on hyperspherical angles in the
//!   corpus PCA frame.
//! * `scalar` — every coordinate of the model's own basis at `b` bits.
//! * `drop` — keep a random share `p` of documents at float32, forget the rest;
//!   bits = mean over the corpus, `p · 32n`.
//!
//! Frames: `pca_self` (fitted on the corpus), `pca_heldout` (fitted, with its
//! coder statistics, on the other corpora), `own`, `random`, and
//! `pole_pca_self` / `pole_pca_heldout` (corpus mean direction first, then PCA
//! of the remainder; `Frame::pole_pca`). `waterfill_angles` runs in both
//! `_self` frames.
//! The unit runs twice in-process and must be byte-identical.

use std::path::PathBuf;
use std::process::ExitCode;

use faer::Mat;
use kwaai_attitude::analysis::{ndcg_ranked, top_l};
use kwaai_attitude::angles::{from_angles, to_angles};
use kwaai_attitude::beir::{heldout_pool, load_unit, mask, Unit};
use kwaai_attitude::compress::{moments, waterfill, Coder};
use kwaai_attitude::linalg::{normalize_rows, Rng};
use kwaai_attitude::Frame;
use serde_json::{json, Value};

const TRUNC_K: [usize; 7] = [4, 8, 16, 32, 64, 128, 256];
const BUDGETS: [usize; 7] = [96, 192, 384, 768, 1536, 3072, 6144];
const SCALAR_BITS: [u32; 4] = [1, 2, 4, 8];
const MAX_BITS: u32 = 16;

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
    let usage = "usage: compress-bench --cache DIR --kb DS --model M --stage 1|10|100 --fit-from DS,DS,... --out FILE";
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

/// nDCG@10 of queries `yq` against reconstructed documents `yd` (same frame), by cosine.
fn score(u: &Unit, yq: &Mat<f64>, yd: &Mat<f64>, dropped: Option<&[bool]>) -> f64 {
    let mut s = mask(yq * normalize_rows(yd.as_ref()).transpose(), &u.exclude);
    if let Some(dr) = dropped {
        for (j, &gone) in dr.iter().enumerate() {
            if gone {
                for i in 0..s.nrows() {
                    s[(i, j)] = f64::NEG_INFINITY;
                }
            }
        }
    }
    ndcg_ranked(&top_l(s.as_ref(), 10), &u.rels, 10)
}

fn run_unit(a: &Args) -> Result<Value, Fail> {
    let bd = a.cache.join("beir");
    let u = load_unit(&bd, &a.kb, &a.model, a.stage).map_err(Fail::Input)?;
    let pool = heldout_pool(&bd, &a.fit_from, &a.model, 10_000).map_err(Fail::Input)?;
    let (nd, n) = (u.d.nrows(), u.d.ncols());
    let mut checks: Vec<String> = vec![];
    let mut points: Vec<Value> = vec![];
    let mut push = |method: &str, frame: &str, param: f64, bits: f64, ndcg: f64| {
        points.push(json!({"method": method, "frame": frame, "param": param, "bits": bits, "ndcg@10": ndcg}));
    };

    let full = score(&u, &u.q, &u.d, None);
    push("full", "own", 32.0, 32.0 * n as f64, full);

    let frames: Vec<(&str, Frame)> = vec![
        ("pca_self", Frame::pca(u.d.as_ref())),
        ("pca_heldout", Frame::pca(pool.as_ref())),
        ("own", Frame::raw(n)),
        ("random", Frame::random(n, 0)),
        ("pole_pca_self", Frame::pole_pca(u.d.as_ref())),
        ("pole_pca_heldout", Frame::pole_pca(pool.as_ref())),
    ];
    for (name, f) in &frames {
        let yq = f.rotate(u.q.as_ref());
        let yd = f.rotate(u.d.as_ref());
        // coder statistics come from the data the frame was fitted on
        let (mu, sd) = if name.ends_with("_heldout") {
            moments(f.rotate(pool.as_ref()).as_ref())
        } else {
            moments(yd.as_ref())
        };
        let var: Vec<f64> = sd.iter().map(|s| s * s).collect();
        if *name == "own" {
            let lossless = Coder {
                bits: vec![32; n],
                mu: mu.clone(),
                sd: sd.clone(),
            };
            if score(&u, &yq, &lossless.apply(yd.as_ref()), None) != full {
                return Err(Fail::Invariant("32-bit coder changed the ranking".into()));
            }
            checks.push("a 32-bit coder reproduces full-vector nDCG exactly".into());
            for &b in &SCALAR_BITS {
                let c = Coder {
                    bits: vec![b; n],
                    mu: mu.clone(),
                    sd: sd.clone(),
                };
                push(
                    "scalar",
                    name,
                    b as f64,
                    c.rate() as f64,
                    score(&u, &yq, &c.apply(yd.as_ref()), None),
                );
            }
        }
        for &k in TRUNC_K.iter().filter(|&&k| k < n) {
            let c = Coder {
                bits: (0..n).map(|i| if i < k { 32 } else { 0 }).collect(),
                mu: mu.clone(),
                sd: sd.clone(),
            };
            push(
                "truncate",
                name,
                k as f64,
                32.0 * k as f64,
                score(&u, &yq, &c.apply(yd.as_ref()), None),
            );
        }
        for &r in &BUDGETS {
            let bits = waterfill(&var, r, MAX_BITS);
            let c = Coder {
                bits,
                mu: mu.clone(),
                sd: sd.clone(),
            };
            if c.rate() != r.min(n * MAX_BITS as usize) {
                return Err(Fail::Invariant(format!(
                    "waterfill spent {} of {r} bits",
                    c.rate()
                )));
            }
            push(
                "waterfill",
                name,
                r as f64,
                r as f64,
                score(&u, &yq, &c.apply(yd.as_ref()), None),
            );
        }
        if name.ends_with("_self") {
            let ad = to_angles(yd.as_ref());
            let (amu, asd) = moments(ad.as_ref());
            let avar: Vec<f64> = asd.iter().map(|s| s * s).collect();
            for &r in &BUDGETS {
                let c = Coder {
                    bits: waterfill(&avar, r, MAX_BITS),
                    mu: amu.clone(),
                    sd: asd.clone(),
                };
                let rec = from_angles(c.apply(ad.as_ref()).as_ref());
                push(
                    "waterfill_angles",
                    name,
                    r as f64,
                    r as f64,
                    score(&u, &yq, &rec, None),
                );
            }
        }
    }
    checks.push("water-filling spends exactly the bit budget".into());

    // binary forgetting: keep a random share p of documents whole
    let mut rng = Rng::new(29);
    let mut order: Vec<usize> = (0..nd).collect();
    for i in (1..nd).rev() {
        let j = (rng.uniform() * (i + 1) as f64) as usize;
        order.swap(i, j.min(i));
    }
    for j in 1..=7 {
        let p = 0.5f64.powi(j);
        let keep = ((p * nd as f64).round() as usize).max(1);
        let mut dropped = vec![true; nd];
        for &i in &order[..keep] {
            dropped[i] = false;
        }
        let share = keep as f64 / nd as f64;
        push(
            "drop",
            "own",
            share,
            share * 32.0 * n as f64,
            score(&u, &u.q, &u.d, Some(&dropped)),
        );
    }

    Ok(json!({
        "kb": a.kb,
        "model": a.model,
        "stage_pct": a.stage,
        "n_docs": nd,
        "n_queries": u.q.nrows(),
        "dim": n,
        "fit_from": a.fit_from,
        "n_fit_heldout": pool.nrows(),
        "full_ndcg@10": full,
        "points": points,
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
