//! Loading a BEIR unit from the research prototype's cache (`<cache>/beir`,
//! written by PX `polar_nn/examples/beir_corpora.py`).
//!
//! A unit is one dataset × model × stage: unit-normalised document and query
//! embeddings, graded qrels mapped to document rows, and BEIR's identical-id
//! exclusions (a retrieved document whose id equals the query's is ignored).

use std::collections::HashMap;
use std::path::Path;

use faer::Mat;
use serde_json::Value;

use crate::linalg::normalize_rows;
use crate::npy::read_matrix;

/// One BEIR dataset × model × stage.
pub struct Unit {
    /// Corpus row of each sampled document.
    pub idx: Vec<usize>,
    /// Documents, unit rows.
    pub d: Mat<f64>,
    /// Queries, unit rows.
    pub q: Mat<f64>,
    /// Per query: `(document row, grade > 0)`.
    pub rels: Vec<Vec<(usize, f64)>>,
    /// `(query row, document row)` pairs to ignore.
    pub exclude: Vec<(usize, usize)>,
}

fn read_json(p: &Path) -> Result<Value, String> {
    let s = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))
}

fn indices(v: &Value) -> Vec<usize> {
    v.as_array().map_or(vec![], |v| {
        v.iter()
            .filter_map(|x| x.as_u64().map(|u| u as usize))
            .collect()
    })
}

/// Unit-normalised rows `idx` of a cached embedding matrix; error on NaN (not encoded).
pub fn embeddings(p: &Path, idx: &[usize]) -> Result<Mat<f64>, String> {
    let all = read_matrix(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if let Some(&i) = idx.iter().find(|&&i| i >= all.nrows()) {
        return Err(format!("{}: row {i} out of range", p.display()));
    }
    let m = Mat::from_fn(idx.len(), all.ncols(), |i, j| all[(idx[i], j)]);
    if (0..m.nrows()).any(|i| (0..m.ncols()).any(|j| m[(i, j)].is_nan())) {
        return Err(format!("{}: sampled rows not encoded", p.display()));
    }
    Ok(normalize_rows(m.as_ref()))
}

/// Load a unit from `bd` (the cache's `beir` directory).
pub fn load_unit(bd: &Path, kb: &str, model: &str, stage: u32) -> Result<Unit, String> {
    let tag = format!("s{stage}pct");
    let view = read_json(&bd.join(format!("{kb}__{tag}.json")))?;
    let idx = indices(&read_json(&bd.join(format!("sample_{kb}_{tag}.json")))?);
    let d = embeddings(&bd.join(format!("{kb}__{model}__chunks_clean.npy")), &idx)?;
    let qp = bd.join(format!("{kb}__{model}__questions_{tag}.npy"));
    let q = normalize_rows(
        read_matrix(&qp)
            .map_err(|e| format!("{}: {e}", qp.display()))?
            .as_ref(),
    );
    if q.ncols() != d.ncols() {
        return Err(format!("query dim {} != doc dim {}", q.ncols(), d.ncols()));
    }
    let pos: HashMap<usize, usize> = idx.iter().enumerate().map(|(p, &i)| (i, p)).collect();
    let rows = view["qrels"].as_array().cloned().unwrap_or_default();
    if rows.len() != q.nrows() {
        return Err(format!(
            "{} qrels rows for {} queries",
            rows.len(),
            q.nrows()
        ));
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
        return Err(format!("query {i} has no judged document in the sample"));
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
    Ok(Unit {
        idx,
        d,
        q,
        rels,
        exclude,
    })
}

/// Up to `per_corpus` evenly spaced documents from each of `corpora` (full
/// 100% samples, same model), stacked: the fitting set for a held-out frame.
pub fn heldout_pool(
    bd: &Path,
    corpora: &[String],
    model: &str,
    per_corpus: usize,
) -> Result<Mat<f64>, String> {
    let mut parts: Vec<Mat<f64>> = vec![];
    for ds in corpora {
        let all = indices(&read_json(&bd.join(format!("sample_{ds}_s100pct.json")))?);
        let m = per_corpus.min(all.len());
        let pick: Vec<usize> = (0..m).map(|i| all[i * all.len() / m]).collect();
        parts.push(embeddings(
            &bd.join(format!("{ds}__{model}__chunks_clean.npy")),
            &pick,
        )?);
    }
    let n = parts.first().map_or(0, |p| p.ncols());
    let total: usize = parts.iter().map(Mat::nrows).sum();
    let mut pool = Mat::<f64>::zeros(total, n);
    let mut r0 = 0;
    for p in &parts {
        for i in 0..p.nrows() {
            for j in 0..n {
                pool[(r0 + i, j)] = p[(i, j)];
            }
        }
        r0 += p.nrows();
    }
    Ok(pool)
}

/// Set excluded `(query, document)` scores to −∞.
pub fn mask(mut s: Mat<f64>, exclude: &[(usize, usize)]) -> Mat<f64> {
    for &(qi, p) in exclude {
        s[(qi, p)] = f64::NEG_INFINITY;
    }
    s
}
