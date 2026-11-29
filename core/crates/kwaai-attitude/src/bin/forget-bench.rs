//! `forget-bench`: DreamRAG forgetting arms at matched memory on one graph snapshot.
//!
//! ```text
//! forget-bench --dir <export dir> --snap <name> --out <file.json>
//! ```
//!
//! DreamRAG's hypothesis is controlled forgetting as compression: once dreaming
//! has consolidated a chunk (short-term memory) into the graph (long-term
//! memory), memory can shrink while recall drops less than memory does. This
//! bench scores retrieval for several ways of forgetting the consolidated chunks
//! of one snapshot, and the memory each leaves, so the result is a curve of
//! recall drop against memory drop.
//!
//! Inputs (written by `tests/kwaai-knowledge/eval_beir/forget_beir.py export`):
//! * `chunks.npy` (N×n) stored chunk vectors, `queries.npy` (M×n) query vectors;
//! * `bench.json`: chunk → document, chunk text bytes, graded qrels and
//!   identical-id exclusions per query;
//! * `snap_<name>.json` and `cards_<name>.npy`: the snapshot's live entities
//!   (card vectors, evidence chunks in stored order, linked chunks), the
//!   consolidated chunks, and the graph's size in bytes.
//!
//! Arms (every one sees the same graph):
//! * `R` — nothing forgotten (the reference: recall drop 0, memory 1).
//! * `F-binary` — consolidated chunks are withheld (DreamRAG's `--forget` rule).
//! * `F-random` — the same number of chunks withheld, chosen at random (control).
//! * `F-graded` — consolidated chunks lose their text and keep their vector as a
//!   water-filled code of `b` bits in the corpus PCA frame ([`Coder`]).
//! * `F-angular` — as `F-graded`, but each consolidated chunk's bits follow its
//!   residual: the share of its direction outside the span of the cards of the
//!   entities that consolidated it. A chunk the graph already explains gets few
//!   bits. Mean bits per chunk equal `b`.
//!
//! Retrieval: chunk items (full or decoded vectors) and card items (entity
//! vectors) are ranked together by cosine with the query. A chunk item returns
//! its document; a card item returns the documents of its evidence chunks that
//! are no longer addressable (withheld), in stored order: long-term memory stands
//! in for what short-term memory forgot. Scored by nDCG@10 against BEIR qrels.
//!
//! Memory (bytes): a full chunk is its text, its float32 vector and an 8-byte id;
//! a coded chunk is `ceil(b/8)` + 8; a withheld chunk is 0; the graph is counted
//! as given. The codec (PCA axes in use plus per-coordinate centre and scale, as
//! float32) is reported apart. Memory ratios are against all chunks kept in
//! full with no graph.
//!
//! The snapshot runs twice in-process and must be byte-identical.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use faer::Mat;
use kwaai_attitude::analysis::ndcg_ranked;
use kwaai_attitude::compress::{moments, waterfill, Coder};
use kwaai_attitude::linalg::{dot, normalize_rows, Rng};
use kwaai_attitude::npy::read_matrix;
use kwaai_attitude::Frame;
use serde_json::{json, Value};

const BITS: [usize; 6] = [32, 64, 96, 192, 384, 768];
const MAX_BITS: u32 = 16;
const K: usize = 10;

struct Args {
    dir: PathBuf,
    snap: String,
    out: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let a: Vec<String> = std::env::args().collect();
    let usage = "usage: forget-bench --dir DIR --snap NAME --out FILE";
    let get = |flag: &str| -> Result<String, String> {
        a.iter()
            .position(|x| x == flag)
            .and_then(|i| a.get(i + 1).cloned())
            .ok_or_else(|| format!("missing {flag}\n{usage}"))
    };
    Ok(Args {
        dir: PathBuf::from(get("--dir")?),
        snap: get("--snap")?,
        out: PathBuf::from(get("--out")?),
    })
}

fn read_json(p: &Path) -> Result<Value, String> {
    let s = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))
}

fn usizes(v: &Value) -> Vec<usize> {
    v.as_array().map_or(vec![], |a| {
        a.iter()
            .filter_map(|x| x.as_u64().map(|u| u as usize))
            .collect()
    })
}

fn lists(v: &Value) -> Vec<Vec<usize>> {
    v.as_array()
        .map_or(vec![], |a| a.iter().map(usizes).collect())
}

fn matrix(p: &Path) -> Result<Mat<f64>, String> {
    let m = read_matrix(p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(normalize_rows(m.as_ref()))
}

struct Input {
    d: Mat<f64>,
    q: Mat<f64>,
    cards: Mat<f64>,
    chunk_doc: Vec<usize>,
    text_bytes: Vec<usize>,
    rels: Vec<Vec<(usize, f64)>>,
    exclude: Vec<Vec<usize>>,
    evidence: Vec<Vec<usize>>,
    linked: Vec<Vec<usize>>,
    consolidated: Vec<usize>,
    graph_bytes: usize,
    graph_text_bytes: usize,
    snap_meta: Value,
}

fn load(a: &Args) -> Result<Input, String> {
    let b = read_json(&a.dir.join("bench.json"))?;
    let s = read_json(&a.dir.join(format!("snap_{}.json", a.snap)))?;
    let d = matrix(&a.dir.join("chunks.npy"))?;
    let q = matrix(&a.dir.join("queries.npy"))?;
    let n_cards = s["n_cards"].as_u64().unwrap_or(0) as usize;
    let cards = if n_cards > 0 {
        matrix(&a.dir.join(format!("cards_{}.npy", a.snap)))?
    } else {
        Mat::zeros(0, d.ncols())
    };
    let chunk_doc = usizes(&b["chunk_doc"]);
    let text_bytes = usizes(&b["chunk_text_bytes"]);
    let rels: Vec<Vec<(usize, f64)>> = b["rels"].as_array().map_or(vec![], |qs| {
        qs.iter()
            .map(|r| {
                r.as_array().map_or(vec![], |r| {
                    r.iter()
                        .filter_map(|x| Some((x[0].as_u64()? as usize, x[1].as_f64()?)))
                        .collect()
                })
            })
            .collect()
    });
    let exclude = lists(&b["exclude"]);
    let evidence = lists(&s["evidence"]);
    let linked = lists(&s["linked"]);
    let consolidated = usizes(&s["consolidated"]);
    let (nd, nq) = (d.nrows(), q.nrows());
    if chunk_doc.len() != nd || text_bytes.len() != nd {
        return Err(format!("bench.json describes {} chunks, chunks.npy has {nd}", chunk_doc.len()));
    }
    if rels.len() != nq || exclude.len() != nq {
        return Err(format!("{} qrels rows for {nq} queries", rels.len()));
    }
    if cards.nrows() != n_cards || evidence.len() != n_cards || linked.len() != nd {
        return Err("snapshot card/evidence/link counts disagree".into());
    }
    if q.ncols() != d.ncols() || (n_cards > 0 && cards.ncols() != d.ncols()) {
        return Err("vector dimensions disagree".into());
    }
    if consolidated.iter().any(|&c| c >= nd)
        || evidence.iter().flatten().any(|&c| c >= nd)
        || linked.iter().flatten().any(|&e| e >= n_cards)
    {
        return Err("snapshot index out of range".into());
    }
    Ok(Input {
        d,
        q,
        cards,
        chunk_doc,
        text_bytes,
        rels,
        exclude,
        evidence,
        linked,
        consolidated,
        graph_bytes: s["graph_bytes"].as_u64().unwrap_or(0) as usize,
        graph_text_bytes: s["graph_text_bytes"].as_u64().unwrap_or(0) as usize,
        snap_meta: s["meta"].clone(),
    })
}

/// What each chunk is under an arm.
#[derive(Clone)]
enum Keep {
    Full,
    Coded(Vec<f64>),
    Gone,
}

/// nDCG@10 for one arm: chunks and cards ranked together by cosine.
fn score(inp: &Input, keep: &[Keep]) -> f64 {
    let (nq, nc) = (inp.q.nrows(), inp.cards.nrows());
    let n = inp.d.ncols();
    let gone: Vec<bool> = keep.iter().map(|k| matches!(k, Keep::Gone)).collect();
    // card -> documents of its withheld evidence chunks, in stored order
    let card_docs: Vec<Vec<usize>> = inp
        .evidence
        .iter()
        .map(|ev| ev.iter().filter(|&&c| gone[c]).map(|&c| inp.chunk_doc[c]).collect())
        .collect();
    let mut ranked = Vec::with_capacity(nq);
    for qi in 0..nq {
        let qv: Vec<f64> = (0..n).map(|j| inp.q[(qi, j)]).collect();
        // (score, kind, index): kind 0 = chunk, 1 = card; ties go to chunks, then lower index
        let mut items: Vec<(f64, u8, usize)> = Vec::with_capacity(keep.len() + nc);
        for (c, k) in keep.iter().enumerate() {
            let s = match k {
                Keep::Full => (0..n).map(|j| inp.d[(c, j)] * qv[j]).sum(),
                Keep::Coded(v) => dot(v, &qv),
                Keep::Gone => continue,
            };
            items.push((s, 0, c));
        }
        for (e, docs) in card_docs.iter().enumerate() {
            if !docs.is_empty() {
                items.push(((0..n).map(|j| inp.cards[(e, j)] * qv[j]).sum(), 1, e));
            }
        }
        items.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut out: Vec<usize> = vec![];
        'fill: for &(_, kind, i) in &items {
            let docs: &[usize] = if kind == 0 {
                std::slice::from_ref(&inp.chunk_doc[i])
            } else {
                &card_docs[i]
            };
            for &doc in docs {
                if !inp.exclude[qi].contains(&doc) && !out.contains(&doc) {
                    out.push(doc);
                    if out.len() == K {
                        break 'fill;
                    }
                }
            }
        }
        ranked.push(out);
    }
    ndcg_ranked(&ranked, &inp.rels, K)
}

/// Bytes kept by an arm (full bytes, and text only as DreamRAG first counted it).
fn memory(inp: &Input, keep: &[Keep], code_bytes: &[usize]) -> (usize, usize) {
    let n = inp.d.ncols();
    let (mut all, mut text) = (inp.graph_bytes, inp.graph_text_bytes);
    for (c, k) in keep.iter().enumerate() {
        match k {
            Keep::Full => {
                all += inp.text_bytes[c] + 4 * n + 8;
                text += inp.text_bytes[c];
            }
            Keep::Coded(_) => all += code_bytes[c] + 8,
            Keep::Gone => {}
        }
    }
    (all, text)
}

/// Residual share of each consolidated chunk outside the span of its linked cards.
fn residuals(inp: &Input) -> Vec<f64> {
    let n = inp.d.ncols();
    inp.consolidated
        .iter()
        .map(|&c| {
            let x: Vec<f64> = (0..n).map(|j| inp.d[(c, j)]).collect();
            let mut basis: Vec<Vec<f64>> = vec![];
            for &e in &inp.linked[c] {
                let mut u: Vec<f64> = (0..n).map(|j| inp.cards[(e, j)]).collect();
                for b in &basis {
                    let p = dot(&u, b);
                    for j in 0..n {
                        u[j] -= p * b[j];
                    }
                }
                let nu = dot(&u, &u).sqrt();
                if nu > 1e-9 {
                    basis.push(u.iter().map(|v| v / nu).collect());
                }
            }
            let explained: f64 = basis.iter().map(|b| dot(&x, b).powi(2)).sum();
            (1.0 - explained).clamp(0.0, 1.0)
        })
        .collect()
}

/// Split `total` bits over chunks in proportion to `w` (largest remainder, ties to
/// the lower index), each at most `cap`.
fn apportion(w: &[f64], total: usize, cap: usize) -> Vec<usize> {
    let sw: f64 = w.iter().sum();
    if sw <= 0.0 {
        let base = total / w.len().max(1);
        return vec![base.min(cap); w.len()];
    }
    let raw: Vec<f64> = w.iter().map(|x| total as f64 * x / sw).collect();
    let mut b: Vec<usize> = raw.iter().map(|r| (r.floor() as usize).min(cap)).collect();
    let mut left = total.saturating_sub(b.iter().sum());
    let mut order: Vec<usize> = (0..w.len()).collect();
    order.sort_by(|&i, &j| {
        (raw[j] - raw[j].floor())
            .total_cmp(&(raw[i] - raw[i].floor()))
            .then(i.cmp(&j))
    });
    while left > 0 {
        let mut moved = false;
        for &i in &order {
            if left == 0 {
                break;
            }
            if b[i] < cap {
                b[i] += 1;
                left -= 1;
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    b
}

fn run(a: &Args) -> Result<Value, String> {
    let inp = load(a)?;
    let (nd, n) = (inp.d.nrows(), inp.d.ncols());
    let frame = Frame::pca(inp.d.as_ref());
    let yd = frame.rotate(inp.d.as_ref());
    let (mu, sd) = moments(yd.as_ref());
    let var: Vec<f64> = sd.iter().map(|s| s * s).collect();
    let cons = &inp.consolidated;

    // reference
    let full = vec![Keep::Full; nd];
    let no_code = vec![0usize; nd];
    let r_ndcg = score(&inp, &full);
    let base_all: usize = (0..nd).map(|c| inp.text_bytes[c] + 4 * n + 8).sum();
    let base_text: usize = inp.text_bytes.iter().sum();
    let mut points: Vec<Value> = vec![];
    let mut push = |arm: &str, b: f64, ndcg: f64, mem: (usize, usize)| {
        points.push(json!({
            "arm": arm, "bits": b, "ndcg@10": ndcg,
            "recall_drop": 1.0 - ndcg / r_ndcg,
            "memory_bytes": mem.0, "memory_ratio": mem.0 as f64 / base_all as f64,
            "memory_text_bytes": mem.1, "memory_text_ratio": mem.1 as f64 / base_text as f64,
        }));
    };
    push("R", 32.0 * n as f64, r_ndcg, memory(&inp, &full, &no_code));
    push("R-no-graph", 32.0 * n as f64, r_ndcg, (base_all, base_text));

    // binary forgetting of the consolidated chunks, and a random control of equal size
    let mut binary = full.clone();
    for &c in cons {
        binary[c] = Keep::Gone;
    }
    push("F-binary", 0.0, score(&inp, &binary), memory(&inp, &binary, &no_code));
    let mut rng = Rng::new(31);
    let mut order: Vec<usize> = (0..nd).collect();
    for i in (1..nd).rev() {
        let j = ((rng.uniform() * (i + 1) as f64) as usize).min(i);
        order.swap(i, j);
    }
    let mut random = full.clone();
    for &c in &order[..cons.len()] {
        random[c] = Keep::Gone;
    }
    push("F-random", 0.0, score(&inp, &random), memory(&inp, &random, &no_code));

    // graded: consolidated chunks kept as water-filled codes
    let code = |bits_c: usize, cache: &mut std::collections::HashMap<usize, Coder>, c: usize| {
        let coder = cache.entry(bits_c).or_insert_with(|| Coder {
            bits: waterfill(&var, bits_c, MAX_BITS),
            mu: mu.clone(),
            sd: sd.clone(),
        });
        let row: Vec<f64> = (0..n).map(|j| coder.code(j, yd[(c, j)])).collect();
        let back = frame.unrotate(Mat::from_fn(1, n, |_, j| row[j]).as_ref());
        let nr = (0..n).map(|j| back[(0, j)].powi(2)).sum::<f64>().sqrt().max(1e-12);
        let v: Vec<f64> = (0..n).map(|j| back[(0, j)] / nr).collect();
        (v, coder.bits.iter().rposition(|&b| b > 0).map_or(0, |i| i + 1))
    };
    let resid = residuals(&inp);
    let mut cache = std::collections::HashMap::new();
    let mut axes_used = 0usize;
    let mut checks: Vec<String> = vec![];
    for &b in &BITS {
        for arm in ["F-graded", "F-angular"] {
            let per: Vec<usize> = if arm == "F-graded" {
                vec![b; cons.len()]
            } else {
                apportion(&resid, b * cons.len(), n * MAX_BITS as usize)
            };
            if per.iter().sum::<usize>() != b * cons.len() && !cons.is_empty() {
                return Err(format!("{arm} spent {} of {} bits", per.iter().sum::<usize>(), b * cons.len()));
            }
            let mut keep = full.clone();
            let mut cb = vec![0usize; nd];
            for (i, &c) in cons.iter().enumerate() {
                if per[i] == 0 {
                    keep[c] = Keep::Gone;
                    continue;
                }
                let (v, k) = code(per[i], &mut cache, c);
                axes_used = axes_used.max(k);
                keep[c] = Keep::Coded(v);
                cb[c] = per[i].div_ceil(8);
            }
            push(arm, b as f64, score(&inp, &keep), memory(&inp, &keep, &cb));
        }
    }
    checks.push("graded and angular arms spend exactly their bit budgets".into());

    let resid_summary = if resid.is_empty() {
        json!(null)
    } else {
        let mut r = resid.clone();
        r.sort_by(f64::total_cmp);
        json!({"min": r[0], "median": r[r.len() / 2], "max": r[r.len() - 1],
               "mean": r.iter().sum::<f64>() / r.len() as f64})
    };
    Ok(json!({
        "snapshot": a.snap,
        "meta": inp.snap_meta,
        "n_chunks": nd, "n_queries": inp.q.nrows(), "n_cards": inp.cards.nrows(), "dim": n,
        "consolidated": cons.len(),
        "consolidated_share": cons.len() as f64 / nd as f64,
        "graph_bytes": inp.graph_bytes, "graph_text_bytes": inp.graph_text_bytes,
        "stm_bytes": base_all, "stm_text_bytes": base_text,
        "codec_bytes": 4 * (axes_used * n + 2 * n),
        "codec_axes_used": axes_used,
        "residual": resid_summary,
        "ndcg_full": r_ndcg,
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
    match (run(&args), run(&args)) {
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
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apportion_spends_the_budget_in_proportion() {
        let b = apportion(&[1.0, 3.0, 0.0], 100, 1000);
        assert_eq!(b.iter().sum::<usize>(), 100);
        assert_eq!(b, vec![25, 75, 0]);
        // remainders go to the larger fractional parts, ties to the lower index
        let b = apportion(&[1.0, 1.0, 1.0], 10, 1000);
        assert_eq!(b, vec![4, 3, 3]);
        // a cap moves the excess to the others
        let b = apportion(&[1.0, 9.0], 10, 6);
        assert_eq!(b, vec![4, 6]);
    }

    #[test]
    fn apportion_with_no_weight_splits_evenly() {
        assert_eq!(apportion(&[0.0, 0.0], 8, 100), vec![4, 4]);
    }
}
