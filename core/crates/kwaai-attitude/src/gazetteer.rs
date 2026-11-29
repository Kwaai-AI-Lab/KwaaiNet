//! Gazetteer: place names for a text's position on the embedding sphere.
//!
//! A frame gives coordinates; a gazetteer gives *place names*: ontology concepts
//! a text is close to, named by the ontology's hierarchy (e.g. IPTC Media
//! Topics `subject › … › topic`, MeSH `category › branch › concept`).
//!
//! Scoring is similarity above a general background:
//!
//! ```text
//! score(x, c) = cos(x, c) − mean_b cos(b, c) = c · (x − μ)
//! ```
//!
//! where `μ` is the mean unit vector of a mixed reference collection (equal
//! weight per corpus). Subtracting `μ` removes "hub" concepts that sit close to
//! every text without washing out the subject of a single-domain corpus.
//! Scoring relative to the corpus being read (per-concept z-scores) was tried
//! first and turns into noise for single-domain corpora.

use faer::MatRef;
use serde::{Deserialize, Serialize};

use crate::linalg::{dot, norm, row};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Gazetteer {
    /// Unit concept embeddings, one per concept.
    pub directions: Vec<Vec<f64>>,
    /// Mean unit vector of a general reference collection.
    pub background: Vec<f64>,
    pub names: Vec<String>,
    pub paths: Vec<String>,
}

fn unit(v: &[f64]) -> Vec<f64> {
    let n = norm(v);
    v.iter().map(|x| x / n).collect()
}

impl Gazetteer {
    pub fn new(
        concepts: &[Vec<f64>],
        background: Vec<f64>,
        names: Vec<String>,
        paths: Vec<String>,
    ) -> Gazetteer {
        Gazetteer {
            directions: concepts.iter().map(|c| unit(c)).collect(),
            background,
            names,
            paths,
        }
    }

    /// `cos(x, c) − cos(μ, c)` for every concept.
    pub fn score(&self, x: &[f64]) -> Vec<f64> {
        let u = unit(x);
        let centered: Vec<f64> = u.iter().zip(&self.background).map(|(a, b)| a - b).collect();
        self.directions.iter().map(|c| dot(&centered, c)).collect()
    }

    fn top(scores: &[f64], k: usize) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..scores.len()).collect();
        idx.sort_by(|&a, &b| {
            scores[b]
                .partial_cmp(&scores[a])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        idx.truncate(k);
        idx
    }

    /// Strongest place names for one text: `(path, score)`.
    pub fn read(&self, x: &[f64], k: usize) -> Vec<(String, f64)> {
        let s = self.score(x);
        Gazetteer::top(&s, k)
            .into_iter()
            .map(|i| (self.paths[i].clone(), s[i]))
            .collect()
    }

    /// Place names both texts are near, ranked by `min(score_q, score_d)`.
    pub fn shared(&self, q: &[f64], d: &[f64], k: usize) -> Vec<(String, f64, f64)> {
        let (sq, sd) = (self.score(q), self.score(d));
        let both: Vec<f64> = sq.iter().zip(&sd).map(|(a, b)| a.min(*b)).collect();
        Gazetteer::top(&both, k)
            .into_iter()
            .filter(|&i| both[i] > 0.0)
            .map(|i| (self.names[i].clone(), sq[i], sd[i]))
            .collect()
    }
}

/// Mean unit vector of a mixed reference collection, equal weight per corpus.
/// Rows containing NaN (not yet encoded) are skipped.
pub fn general_background(corpora: &[MatRef<'_, f64>]) -> Vec<f64> {
    let mut means: Vec<Vec<f64>> = Vec::new();
    for e in corpora {
        let mut acc = vec![0.0; e.ncols()];
        let mut count = 0usize;
        for i in 0..e.nrows() {
            let r = row(*e, i);
            if r.iter().any(|v| v.is_nan()) {
                continue;
            }
            let u = unit(&r);
            acc.iter_mut().zip(&u).for_each(|(a, b)| *a += b);
            count += 1;
        }
        if count > 0 {
            means.push(acc.iter().map(|v| v / count as f64).collect());
        }
    }
    let d = means.first().map_or(0, |m| m.len());
    (0..d)
        .map(|j| means.iter().map(|m| m[j]).sum::<f64>() / means.len().max(1) as f64)
        .collect()
}
