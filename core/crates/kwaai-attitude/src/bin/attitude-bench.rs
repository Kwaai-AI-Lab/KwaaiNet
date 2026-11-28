//! `attitude-bench`: one validated analysis unit per invocation.
//!
//! ```text
//! attitude-bench unit --cache <dir> --kb <KB> --model <model> --arm raw|clean|filtered \
//!                     --stage 1|10|100 [--suite kwaai|beir] [--private] --out <file.json>
//! ```
//!
//! Suites: `kwaai` (KwaaiNet knowledge bases, proxy relevance labels from word
//! overlap) and `beir` (BEIR subsets with human relevance judgments; a
//! per-stage view `<DS>__s<stage>pct.json` carries the questions and graded
//! qrels, and nDCG@10 is reported alongside hit@10).
//!
//! Inputs are the research prototype's embedding cache (`--cache`, the PX
//! `polar_nn/embeddings/.cache` directory) plus the JSON written by
//! `python -m polar_nn.examples.export_for_rust`.
//!
//! Arms: `raw` (chunks as ingested), `clean` (markup and timestamps stripped),
//! `filtered` (clean, minus chunks listed in `<KB>__junk.json`: mostly markup or
//! extraction noise).
//!
//! Every unit is computed **twice** in-process and the two results must be
//! byte-identical; invariants (frame orthogonality, coverage never above PCA,
//! exact pruning, explanations summing to the cosine) are checked on the way.
//! Exit codes: 0 ok, 2 bad input, 3 invariant or determinism failure.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use faer::Mat;
use kwaai_attitude::analysis::{
    anisotropy, coverage_curve, default_ks, greedy_axes, hit_at_k, k_for_tail, ndcg_at_k,
    off_pole_moment, orthonormal_off_pole, participation_ratio, pca_axes, prefix_scores,
    prepare_candidates, progressive_pruning, random_axes, InvariantError,
};
use kwaai_attitude::linalg::{dot, mean_row, normalize_rows, row, Rng};
use kwaai_attitude::npy::read_matrix;
use kwaai_attitude::text::{axis_labels_many, proxy_labels};
use kwaai_attitude::{general_background, AttitudeModel, Frame, Gazetteer};
use serde_json::{json, Value};

const KS: [usize; 4] = [8, 16, 32, 64];
const SOURCES: [&str; 3] = ["iptc", "openalex_subfields", "openalex_topics"];

struct Args {
    cache: PathBuf,
    kb: String,
    model: String,
    arm: String,
    stage: u32,
    suite: String,
    private: bool,
    out: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let a: Vec<String> = std::env::args().collect();
    if a.get(1).map(String::as_str) != Some("unit") {
        return Err("usage: attitude-bench unit --cache DIR --kb KB --model M --arm raw|clean|filtered --stage 1|10|100 [--suite kwaai|beir] [--private] --out FILE".into());
    }
    let get = |flag: &str| -> Result<String, String> {
        a.iter()
            .position(|x| x == flag)
            .and_then(|i| a.get(i + 1).cloned())
            .ok_or_else(|| format!("missing {flag}"))
    };
    let arm = get("--arm")?;
    if !["raw", "clean", "filtered"].contains(&arm.as_str()) {
        return Err("--arm must be raw, clean or filtered".into());
    }
    let stage: u32 = get("--stage")?
        .parse()
        .map_err(|_| "--stage must be 1, 10 or 100")?;
    if ![1, 10, 100].contains(&stage) {
        return Err("--stage must be 1, 10 or 100".into());
    }
    let suite = get("--suite").unwrap_or_else(|_| "kwaai".into());
    if !["kwaai", "beir"].contains(&suite.as_str()) {
        return Err("--suite must be kwaai or beir".into());
    }
    if suite == "beir" && arm != "clean" {
        return Err("beir has one text version: use --arm clean".into());
    }
    Ok(Args {
        suite,
        cache: PathBuf::from(get("--cache")?),
        kb: get("--kb")?,
        model: get("--model")?,
        arm,
        stage,
        private: a.iter().any(|x| x == "--private"),
        out: PathBuf::from(get("--out")?),
    })
}

enum Fail {
    Input(String),
    Invariant(String),
}

impl From<InvariantError> for Fail {
    fn from(e: InvariantError) -> Self {
        Fail::Invariant(e.0)
    }
}

fn input<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> Result<T, Fail> {
    r.map_err(|e| Fail::Input(format!("{what}: {e}")))
}

fn read_json(p: &Path) -> Result<Value, Fail> {
    let s = input(std::fs::read_to_string(p), &p.display().to_string())?;
    input(serde_json::from_str(&s), &p.display().to_string())
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map_or(vec![], |a| {
        a.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect()
    })
}

fn rows_of(m: &Mat<f64>, idx: &[usize]) -> Mat<f64> {
    Mat::from_fn(idx.len(), m.ncols(), |i, j| m[(idx[i], j)])
}

fn mat_rows(m: &Mat<f64>) -> Vec<Vec<f64>> {
    (0..m.nrows()).map(|i| row(m.as_ref(), i)).collect()
}

/// Mean of the encoded (non-NaN) rows of every corpus available for this model.
fn background(cache: &Path, model: &str) -> Result<Vec<f64>, Fail> {
    let mut mats = vec![];
    let sci = cache.join(format!("scifact__{model}__docs.npy"));
    if sci.exists() {
        mats.push(input(read_matrix(&sci), "scifact embeddings")?);
    }
    let dir = cache.join("kwaai");
    let mut names: Vec<PathBuf> = input(std::fs::read_dir(&dir), "kwaai cache dir")?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| f.ends_with(&format!("__{model}__chunks_clean.npy")))
        })
        .collect();
    names.sort();
    for p in names {
        mats.push(input(read_matrix(&p), "background corpus")?);
    }
    if mats.len() < 2 {
        return Err(Fail::Input(format!(
            "need at least two encoded corpora for a background ({model})"
        )));
    }
    let refs: Vec<_> = mats.iter().map(|m| m.as_ref()).collect();
    Ok(general_background(&refs))
}

fn top_list(items: Vec<(String, f64)>) -> Value {
    Value::Array(
        items
            .into_iter()
            .map(|(n, s)| json!([n, (s * 1e4).round() / 1e4]))
            .collect(),
    )
}

fn run_unit(a: &Args) -> Result<Value, Fail> {
    let kw = a.cache.join(&a.suite);
    let beir = a.suite == "beir";
    let tag = format!("s{}pct", a.stage);
    // BEIR: a per-stage view holds the questions and qrels; texts live in the full corpus file
    let corpus = if beir {
        read_json(&kw.join(format!("{}__{tag}.json", a.kb)))?
    } else {
        read_json(&kw.join(format!("{}.json", a.kb)))?
    };
    let raw_all = if beir {
        let f = corpus["texts_file"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        strings(&read_json(&kw.join(f))?["texts"])
    } else {
        strings(&corpus["texts"])
    };
    let clean_all = if beir {
        raw_all.clone()
    } else {
        strings(&read_json(&kw.join(format!("{}__clean_texts.json", a.kb)))?)
    };
    let as_indices = |v: Value| -> Vec<usize> {
        v.as_array().map_or(vec![], |v| {
            v.iter()
                .filter_map(|x| x.as_u64().map(|u| u as usize))
                .collect()
        })
    };
    let mut idx = as_indices(read_json(
        &kw.join(format!("sample_{}_s{}pct.json", a.kb, a.stage)),
    )?);
    let mut n_excluded = 0usize;
    if a.arm == "filtered" {
        let junk: std::collections::HashSet<usize> =
            as_indices(read_json(&kw.join(format!("{}__junk.json", a.kb)))?)
                .into_iter()
                .collect();
        let before = idx.len();
        idx.retain(|i| !junk.contains(i));
        n_excluded = before - idx.len();
        if idx.len() < 50 {
            return Err(Fail::Input(format!(
                "{}: only {} chunks left after filtering",
                a.kb,
                idx.len()
            )));
        }
    }
    let what = if a.arm == "raw" {
        "chunks"
    } else {
        "chunks_clean"
    };
    let all = input(
        read_matrix(&kw.join(format!("{}__{}__{}.npy", a.kb, a.model, what))),
        "chunk embeddings",
    )?;
    let d_raw = rows_of(&all, &idx);
    if (0..d_raw.nrows()).any(|i| (0..d_raw.ncols()).any(|j| d_raw[(i, j)].is_nan())) {
        return Err(Fail::Input(format!(
            "{}: sampled chunks not encoded for {} ({what}); run the encode stage",
            a.kb, a.model
        )));
    }
    let d = normalize_rows(d_raw.as_ref());
    let qfile = if beir {
        format!("{}__{}__questions_{tag}.npy", a.kb, a.model)
    } else {
        format!("{}__{}__questions.npy", a.kb, a.model)
    };
    let q = normalize_rows(input(read_matrix(&kw.join(qfile)), "question embeddings")?.as_ref());
    let clean: Vec<String> = idx.iter().map(|&i| clean_all[i].clone()).collect();
    let texts: Vec<String> = if a.arm == "raw" {
        idx.iter().map(|&i| raw_all[i].clone()).collect()
    } else {
        clean.clone()
    };
    let questions = corpus["questions"].as_array().cloned().unwrap_or_default();
    let answers: Vec<String> = questions
        .iter()
        .map(|x| {
            let ans = x["a"].as_str().unwrap_or("");
            if ans.is_empty() {
                x["q"].as_str().unwrap_or("").to_string()
            } else {
                ans.to_string()
            }
        })
        .collect();
    let n = d.ncols();
    let mut checks: Vec<String> = vec![];

    // geometry
    let pca = Frame::pca(d.as_ref());
    let pole = Frame::pole_pca(d.as_ref());
    let rnd = Frame::random(n, 0);
    for f in [&pca, &pole, &rnd] {
        let rrt = &f.r * f.r.transpose();
        let err = (0..n)
            .flat_map(|i| (0..n).map(move |j| (i, j)))
            .map(|(i, j)| (rrt[(i, j)] - if i == j { 1.0 } else { 0.0 }).abs())
            .fold(0.0, f64::max);
        if err > 1e-9 {
            return Err(Fail::Invariant(format!(
                "{} frame not orthogonal ({err:e})",
                f.name
            )));
        }
    }
    checks.push("frames orthogonal (1e-9)".into());
    let k_tail = json!({
        "pca": k_for_tail(pca.rotate(d.as_ref()).as_ref(), 0.5),
        "pole+pca": k_for_tail(pole.rotate(d.as_ref()).as_ref(), 0.5),
        "random": k_for_tail(rnd.rotate(d.as_ref()).as_ref(), 0.5),
    });
    let mut rng = Rng::new(17);
    let mut perm: Vec<usize> = (0..d.nrows()).collect();
    for i in (1..perm.len()).rev() {
        let j = (rng.uniform() * (i + 1) as f64) as usize;
        perm.swap(i, j.min(i));
    }
    let mut sub: Vec<usize> = perm.into_iter().take(3000).collect();
    sub.sort_unstable();
    let pr = progressive_pruning(
        pole.rotate(q.as_ref()).as_ref(),
        pole.rotate(rows_of(&d, &sub).as_ref()).as_ref(),
        &default_ks(n),
        10,
    )?;
    checks.push("exact pruning kept every true top-10".into());

    // retrieval: BEIR qrels (graded, mapped into the sample) or proxy labels from clean text
    let graded: Option<Vec<Vec<(usize, f64)>>> = if beir {
        let pos: std::collections::HashMap<usize, usize> =
            idx.iter().enumerate().map(|(p, &i)| (i, p)).collect();
        let rows = corpus["qrels"].as_array().cloned().unwrap_or_default();
        if rows.len() != q.nrows() {
            return Err(Fail::Input(format!(
                "{}: {} qrels rows for {} question embeddings",
                a.kb,
                rows.len(),
                q.nrows()
            )));
        }
        let g: Vec<Vec<(usize, f64)>> = rows
            .iter()
            .map(|r| {
                r.as_array().map_or(vec![], |r| {
                    r.iter()
                        .filter_map(|x| {
                            let d = x[0].as_u64()? as usize;
                            Some((*pos.get(&d)?, x[1].as_f64()?))
                        })
                        .collect()
                })
            })
            .collect();
        // below 100% the sample keeps a capped set of positives per query, so judged
        // documents may be absent; every query must still have one in the sample
        if let Some(i) = g.iter().position(Vec::is_empty) {
            return Err(Fail::Input(format!(
                "{}: question {i} has no judged document in the sample",
                a.kb
            )));
        }
        Some(g)
    } else {
        None
    };
    let labels: Vec<Vec<usize>> = match &graded {
        Some(g) => g.iter().map(|r| r.iter().map(|x| x.0).collect()).collect(),
        None => proxy_labels(&clean, &answers, 5),
    };
    // BEIR's evaluator ignores a document whose id equals the query's
    // (`ignore_identical_ids`; ArguAna queries are themselves corpus documents)
    let exclude: Vec<(usize, usize)> = if beir {
        let pos: std::collections::HashMap<usize, usize> =
            idx.iter().enumerate().map(|(p, &i)| (i, p)).collect();
        corpus["exclude"].as_array().map_or(vec![], |rows| {
            rows.iter()
                .enumerate()
                .flat_map(|(qi, r)| {
                    r.as_array()
                        .map_or(vec![], |r| r.iter().filter_map(|x| x.as_u64()).collect())
                        .into_iter()
                        .filter_map(|d| pos.get(&(d as usize)).map(|&p| (qi, p)))
                        .collect::<Vec<_>>()
                })
                .collect()
        })
    } else {
        vec![]
    };
    let masked = |mut s: Mat<f64>| {
        for &(qi, p) in &exclude {
            s[(qi, p)] = f64::NEG_INFINITY;
        }
        s
    };
    // one score matrix per ranking, each scored by hit@10 and (BEIR) nDCG@10
    let k64 = 64.min(n);
    let rankings: Vec<(&str, Mat<f64>)> = vec![
        ("full", masked(&q * d.transpose())),
        (
            "pca_frame",
            masked(prefix_scores(
                pca.rotate(q.as_ref()).as_ref(),
                pca.rotate(d.as_ref()).as_ref(),
                k64,
            )),
        ),
        (
            "own_order",
            masked(prefix_scores(q.as_ref(), d.as_ref(), k64)),
        ),
        (
            "random_frame",
            masked(prefix_scores(
                rnd.rotate(q.as_ref()).as_ref(),
                rnd.rotate(d.as_ref()).as_ref(),
                k64,
            )),
        ),
    ];
    let hit = |name: &str| {
        let m = &rankings.iter().find(|r| r.0 == name).unwrap().1;
        hit_at_k(m.as_ref(), &labels, 10)
    };
    let ndcg = graded.as_ref().map(|g| {
        let v = |name: &str| {
            let m = &rankings.iter().find(|r| r.0 == name).unwrap().1;
            ndcg_at_k(m.as_ref(), g, 10)
        };
        json!({
            "full": v("full"),
            "prefix64": {"pca_frame": v("pca_frame"), "own_order": v("own_order"), "random_frame": v("random_frame")}
        })
    });
    let full = &rankings[0].1;

    // coverage
    let (pole_v, m, total) = off_pole_moment(d.as_ref());
    let kmax = *KS.iter().max().unwrap();
    let pca_ax = pca_axes(m.as_ref(), kmax);
    let pca_cov = coverage_curve(pca_ax.as_ref(), m.as_ref(), total, &KS);
    let mut coverage = serde_json::Map::new();
    coverage.insert("pca".into(), json!(pca_cov));
    let check_curve = |name: &str, c: &[Option<f64>]| -> Result<(), Fail> {
        for (i, v) in c.iter().enumerate() {
            if let (Some(v), Some(p)) = (v, pca_cov[i]) {
                if *v > p + 1e-9 {
                    return Err(Fail::Invariant(format!(
                        "{name} coverage {v} exceeds PCA {p} at K={}",
                        KS[i]
                    )));
                }
                if i > 0 && c[i - 1].is_some_and(|w| *v + 1e-12 < w) {
                    return Err(Fail::Invariant(format!("{name} coverage decreases with K")));
                }
            }
        }
        Ok(())
    };
    let mut gaz: Vec<Gazetteer> = vec![];
    let bg = background(&a.cache, &a.model)?;
    for src in SOURCES {
        let e = input(
            read_matrix(&a.cache.join(format!("ont_{src}__{}.npy", a.model))),
            src,
        )?;
        let lab = read_json(
            &a.cache
                .join("ontologies")
                .join(format!("labels_{src}.json")),
        )?;
        let cand = prepare_candidates(e.as_ref(), &pole_v);
        let g = greedy_axes(cand.as_ref(), m.as_ref(), kmax, None, 0.0, None);
        let c = coverage_curve(g.axes.as_ref(), m.as_ref(), total, &KS);
        check_curve(src, &c)?;
        coverage.insert(src.into(), json!(c));
        gaz.push(Gazetteer::new(
            &mat_rows(&e),
            bg.clone(),
            strings(&lab["names"]),
            strings(&lab["paths"]),
        ));
    }
    let rax = random_axes(kmax, &pole_v, 0);
    let rcov = coverage_curve(rax.as_ref(), m.as_ref(), total, &KS);
    check_curve("random", &rcov)?;
    coverage.insert("random_directions".into(), json!(rcov));
    checks.push("coverage ≤ PCA and non-decreasing in K".into());

    // KwaaiNet per-KB ontology (entity types)
    let types_path = kw.join(format!("{}__onto_types.json", a.kb));
    let types = if types_path.exists() {
        strings(&read_json(&types_path)?)
    } else {
        vec![]
    };
    let onto_path = kw.join(format!("{}__{}__onto.npy", a.kb, a.model));
    let mut kb_onto = Value::Null;
    let mut kb_gaz = None;
    if types.len() > 1 && onto_path.exists() {
        let eo = input(read_matrix(&onto_path), "ontology types")?;
        let qo = orthonormal_off_pole(prepare_candidates(eo.as_ref(), &pole_v).as_ref(), &pole_v);
        let k = qo.nrows();
        let at =
            |ax: &Mat<f64>| coverage_curve(ax.as_ref(), m.as_ref(), total, &[k.min(ax.nrows())])[0];
        kb_onto = json!({"n_types": k, "types": types, "coverage": at(&qo), "pca_same_k": at(&pca_ax), "random_same_k": at(&rax)});
        kb_gaz = Some(Gazetteer::new(
            &mat_rows(&eo),
            bg.clone(),
            types.clone(),
            types.clone(),
        ));
    }

    // explanation invariant
    let am = input(
        AttitudeModel::fit(d.as_ref(), &[], 8, true),
        "attitude model",
    )?;
    let (q0, d0) = (
        row(q.as_ref(), 0),
        row(
            d.as_ref(),
            (0..d.nrows())
                .max_by(|&i, &j| full[(0, i)].partial_cmp(&full[(0, j)]).unwrap())
                .unwrap(),
        ),
    );
    let parts: f64 = am.explain(&q0, &d0).iter().map(|(_, v)| v).sum();
    if (parts - dot(&q0, &d0)).abs() > 1e-9 {
        return Err(Fail::Invariant(
            "explanation does not sum to the cosine".into(),
        ));
    }
    checks.push("explanation sums to the cosine (1e-9)".into());

    let mut res = json!({
        "kb": a.kb, "model": a.model, "arm": a.arm, "stage_pct": a.stage,
        "n_chunks": d.nrows(), "n_questions": q.nrows(), "n_excluded_junk": n_excluded,
        "share_changed_by_cleaning": idx.iter().filter(|&&i| clean_all[i] != raw_all[i].split_whitespace().collect::<Vec<_>>().join(" ")).count() as f64 / idx.len() as f64,
        "anisotropy": anisotropy(d.as_ref()),
        "participation_ratio": participation_ratio(d.as_ref()),
        "k_tail_0.5": k_tail,
        "pruning_reads_pole+pca": pr.read_fraction,
        "hit@10_full": hit("full"),
        "hit@10_prefix64": {"pca_frame": hit("pca_frame"), "own_order": hit("own_order"), "random_frame": hit("random_frame")},
        "n_excluded_identical": exclude.len(),
        "coverage_ks": KS, "coverage": coverage, "kb_ontology": kb_onto,
        "suite": a.suite, "label_source": if beir { "qrels" } else { "proxy" },
        "ndcg@10": ndcg.unwrap_or(Value::Null),
        "n_judged_in_sample": graded.as_ref().map_or(Value::Null, |g| json!(g.iter().map(Vec::len).sum::<usize>())),
    });

    if !a.private {
        let corpus_pole = mean_row(d.as_ref());
        res["corpus_iptc"] = top_list(gaz[0].read(&corpus_pole, 4));
        res["corpus_openalex"] = top_list(gaz[1].read(&corpus_pole, 3));
        let yp = pole.rotate(d.as_ref());
        let axes: Vec<Vec<f64>> = (1..=5.min(n - 1))
            .map(|j| (0..yp.nrows()).map(|i| yp[(i, j)]).collect())
            .collect();
        let mer: Vec<Value> = axis_labels_many(&texts, &axes, 40, 4)
            .into_iter()
            .map(|(neg, pos)| json!([neg, pos]))
            .collect();
        res["meridians"] = json!(mer);
        let mut crng = Rng::new(7);
        let mut picks = vec![];
        while picks.len() < 2.min(d.nrows()) {
            let i = (crng.uniform() * d.nrows() as f64) as usize;
            if !picks.contains(&i) {
                picks.push(i);
            }
        }
        res["cards"] = json!(picks
            .iter()
            .map(|&i| {
                let x = row(d.as_ref(), i);
                json!({
                    "text": texts[i].chars().take(220).collect::<String>(),
                    "iptc": top_list(gaz[0].read(&x, 3)),
                    "subjects": top_list(gaz[1].read(&x, 3)),
                    "topics": top_list(gaz[2].read(&x, 4)),
                    "kb_types": kb_gaz.as_ref().map_or(json!([]), |g| top_list(g.read(&x, 3))),
                })
            })
            .collect::<Vec<_>>());
    }
    res["validation"] = json!({"checks": checks});
    Ok(res)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let first = run_unit(&args);
    let second = run_unit(&args);
    match (first, second) {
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
