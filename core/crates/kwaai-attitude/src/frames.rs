//! Reference frames: which way is north on the embedding sphere.
//!
//! A frame is an orthogonal matrix `R` whose rows are axes. Rotating `y = R x`
//! keeps every cosine similarity; it only decides which directions come first
//! in the angle chain, and so what the angles mean.
//!
//! | frame | axes |
//! |---|---|
//! | raw | identity (the model's own basis) |
//! | random | Haar-random rotation (control) |
//! | pca | principal components of the corpus, by variance |
//! | pole+pca | corpus mean direction first, then PCA of the remainder |
//! | concept | [pole] + named concept axes (Gram-Schmidt, in order) + PCA fill |

use faer::{Mat, MatRef};

use crate::linalg::{
    complement_basis, covariance_in_basis, dot, eigh_desc, mean_row, norm, normalize_rows, row, Rng,
};

/// An orthogonal frame; `r` is `n x n` with one axis per row.
#[derive(Clone, Debug)]
pub struct Frame {
    pub name: String,
    pub r: Mat<f64>,
    /// Names of the leading named axes (pole and concepts), if any.
    pub axis_names: Vec<String>,
    /// For each named axis: share of its direction kept after Gram-Schmidt.
    pub retained: Vec<f64>,
}

/// Error building a frame.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameError {
    /// A concept direction lies (almost) in the span of the axes before it.
    DegenerateConcept(String),
    /// Dimensions do not match.
    Shape(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::DegenerateConcept(c) => {
                write!(f, "concept '{c}' is spanned by earlier axes")
            }
            FrameError::Shape(s) => write!(f, "shape mismatch: {s}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl Frame {
    /// `y = x Rᵀ`: coordinates of each row of `x` in this frame.
    pub fn rotate(&self, x: MatRef<'_, f64>) -> Mat<f64> {
        x * self.r.transpose()
    }

    /// Inverse of [`Frame::rotate`].
    pub fn unrotate(&self, y: MatRef<'_, f64>) -> Mat<f64> {
        y * &self.r
    }

    /// Axis `i` (a unit row of `R`) in the original space.
    pub fn axis(&self, i: usize) -> Vec<f64> {
        row(self.r.as_ref(), i)
    }

    /// The model's own basis.
    pub fn raw(n: usize) -> Frame {
        Frame {
            name: "raw".into(),
            r: Mat::identity(n, n),
            axis_names: vec![],
            retained: vec![],
        }
    }

    /// A Haar-random rotation (QR of a Gaussian matrix with sign correction).
    pub fn random(n: usize, seed: u64) -> Frame {
        let mut rng = Rng::new(seed);
        let g = Mat::from_fn(n, n, |_, _| rng.normal());
        let qr = g.qr();
        let q = qr.compute_thin_Q();
        let rr = qr.R();
        // sign-correct so the distribution is Haar
        let signs: Vec<f64> = (0..n)
            .map(|k| if rr[(k, k)] < 0.0 { -1.0 } else { 1.0 })
            .collect();
        let r = Mat::from_fn(n, n, |i, j| q[(j, i)] * signs[i]);
        Frame {
            name: "random".into(),
            r,
            axis_names: vec![],
            retained: vec![],
        }
    }

    /// Principal components of `x` (rows), ordered by variance; signs fixed so
    /// the corpus mean projects non-negatively.
    pub fn pca(x: MatRef<'_, f64>) -> Frame {
        let n = x.ncols();
        let basis = pca_basis(x, Mat::<f64>::identity(n, n).as_ref());
        let r = fix_signs(basis.transpose().to_owned(), &mean_row(x));
        Frame {
            name: "pca".into(),
            r,
            axis_names: vec![],
            retained: vec![],
        }
    }

    /// [`Frame::pca`] of `f32` rows, as a vector store holds them; each row is
    /// unit-normalised first (zero rows are skipped).
    pub fn pca_from_rows(rows: &[&[f32]]) -> Frame {
        Frame::pca(unit_rows_f64(rows).as_ref())
    }

    /// [`Frame::pole_pca`] of `f32` rows, as a vector store holds them; each row
    /// is unit-normalised first (zero rows are skipped).
    ///
    /// Embeddings sit in a narrow cone, so the corpus mean direction has little
    /// *variance* and plain PCA spreads it over late axes; the leading `k`
    /// coordinates of a PCA frame then keep only part of each (uncentred)
    /// vector's length. Putting the pole first keeps it in every prefix.
    pub fn pole_pca_from_rows(rows: &[&[f32]]) -> Frame {
        Frame::pole_pca(unit_rows_f64(rows).as_ref())
    }

    /// Mean share of each row's squared length kept by the first `k` axes
    /// (rows are not centred; for unit rows this is the prefix energy).
    pub fn prefix_energy(&self, x: MatRef<'_, f64>, k: usize) -> f64 {
        let k = k.min(self.r.nrows());
        let lead = Mat::from_fn(k, self.r.ncols(), |i, j| self.r[(i, j)]);
        let y = x * lead.transpose();
        let mut tot = 0.0;
        let mut live = 0usize;
        for i in 0..x.nrows() {
            let full: f64 = (0..x.ncols()).map(|j| x[(i, j)].powi(2)).sum();
            if full > 0.0 {
                tot += (0..k).map(|j| y[(i, j)].powi(2)).sum::<f64>() / full;
                live += 1;
            }
        }
        if live == 0 {
            0.0
        } else {
            tot / live as f64
        }
    }

    /// The leading `k` axes as a row-major `k x n` `f32` matrix.
    pub fn leading_axes_f32(&self, k: usize) -> Vec<f32> {
        let k = k.min(self.r.nrows());
        (0..k)
            .flat_map(|i| (0..self.r.ncols()).map(move |j| (i, j)))
            .map(|(i, j)| self.r[(i, j)] as f32)
            .collect()
    }

    /// Pole (corpus mean direction) first, then PCA of the remainder.
    pub fn pole_pca(x: MatRef<'_, f64>) -> Frame {
        let mut f = Frame::concept_anchored(x, &[], true).expect("pole frame cannot be degenerate");
        f.name = "pole+pca".into();
        f
    }

    /// `[pole] + concepts (Gram-Schmidt in the given order) + PCA fill`.
    ///
    /// Each concept after the first is the part of it not explained by the
    /// earlier axes, so its angle is *conditional* on them. Concept axes keep
    /// their given orientation; only the PCA fill is sign-fixed.
    pub fn concept_anchored(
        x: MatRef<'_, f64>,
        concepts: &[(String, Vec<f64>)],
        use_pole: bool,
    ) -> Result<Frame, FrameError> {
        let n = x.ncols();
        let mut dirs: Vec<(String, Vec<f64>)> = Vec::new();
        if use_pole {
            dirs.push(("pole".into(), mean_row(x)));
        }
        for (name, d) in concepts {
            if d.len() != n {
                return Err(FrameError::Shape(format!(
                    "concept '{name}' has {} dims, expected {n}",
                    d.len()
                )));
            }
            dirs.push((name.clone(), d.clone()));
        }
        let mut q: Vec<Vec<f64>> = Vec::new();
        let mut names = Vec::new();
        let mut retained = Vec::new();
        for (name, d) in &dirs {
            let dn = norm(d);
            let mut r: Vec<f64> = d.iter().map(|v| v / dn).collect();
            for qk in &q {
                let c = dot(&r, qk);
                for (ri, qi) in r.iter_mut().zip(qk) {
                    *ri -= c * qi;
                }
            }
            let kept = norm(&r);
            if kept < 1e-8 {
                return Err(FrameError::DegenerateConcept(name.clone()));
            }
            r.iter_mut().for_each(|v| *v /= kept);
            q.push(r);
            names.push(name.clone());
            retained.push(kept);
        }
        let m = q.len();
        let qmat = Mat::from_fn(n, m, |i, j| q[j][i]);
        let comp = complement_basis(qmat.as_ref());
        let fill = pca_basis(x, comp.as_ref()); // n x (n - m)
                                                // Fill axes are orthogonal to the pole, so the mean projects to ~0 on
                                                // them and the mean-sign rule would follow rounding noise. Orient them
                                                // by the skew of the corpus projections instead.
        let fill_rows = fix_signs_by_skew(fill.transpose().to_owned(), x);
        let r = Mat::from_fn(n, n, |i, j| {
            if i < m {
                q[i][j]
            } else {
                fill_rows[(i - m, j)]
            }
        });
        Ok(Frame {
            name: "concept".into(),
            r,
            axis_names: names,
            retained,
        })
    }
}

/// PCA of `x` restricted to the span of `b` (`n x k`, orthonormal columns):
/// returns `b` rotated so its columns are ordered by variance (descending).
fn pca_basis(x: MatRef<'_, f64>, b: MatRef<'_, f64>) -> Mat<f64> {
    let cov = covariance_in_basis(x, b);
    let (_, vecs) = eigh_desc(cov.as_ref());
    b * &vecs
}

/// Flip each axis (row) so the corpus mean projects non-negatively.
fn fix_signs(mut axes: Mat<f64>, mean: &[f64]) -> Mat<f64> {
    for i in 0..axes.nrows() {
        let s = dot(&row(axes.as_ref(), i), mean);
        if s < 0.0 {
            for j in 0..axes.ncols() {
                axes[(i, j)] = -axes[(i, j)];
            }
        }
    }
    axes
}

/// Orient each axis (row) so the corpus projections have positive skew
/// (third central moment); if the skew is ~0, make the largest component positive.
fn fix_signs_by_skew(mut axes: Mat<f64>, x: MatRef<'_, f64>) -> Mat<f64> {
    let proj = x * axes.transpose(); // m x k
    let m = proj.nrows() as f64;
    for a in 0..axes.nrows() {
        let col: Vec<f64> = (0..proj.nrows()).map(|i| proj[(i, a)]).collect();
        let mu = col.iter().sum::<f64>() / m;
        let var = col.iter().map(|v| (v - mu).powi(2)).sum::<f64>() / m;
        let skew = col.iter().map(|v| (v - mu).powi(3)).sum::<f64>() / m;
        let flip = if skew.abs() > 1e-6 * var.max(1e-300).powf(1.5) {
            skew < 0.0
        } else {
            let r = row(axes.as_ref(), a);
            let (j, _) = r.iter().enumerate().fold((0, 0.0f64), |acc, (j, v)| {
                if v.abs() > acc.1 {
                    (j, v.abs())
                } else {
                    acc
                }
            });
            r[j] < 0.0
        };
        if flip {
            for j in 0..axes.ncols() {
                axes[(a, j)] = -axes[(a, j)];
            }
        }
    }
    axes
}

/// SemAxis-style concept direction: mean(positive pole) − mean(negative pole), unit length.
pub fn concept_direction(pos: MatRef<'_, f64>, neg: MatRef<'_, f64>) -> Vec<f64> {
    let (mp, mn) = (mean_row(pos), mean_row(neg));
    let d: Vec<f64> = mp.iter().zip(&mn).map(|(a, b)| a - b).collect();
    let dn = norm(&d);
    d.iter().map(|v| v / dn).collect()
}

/// Live (right length, non-zero) `f32` rows as unit `f64` rows.
fn unit_rows_f64(rows: &[&[f32]]) -> Mat<f64> {
    let n = rows.first().map_or(0, |r| r.len());
    let live: Vec<&[f32]> = rows
        .iter()
        .copied()
        .filter(|r| r.len() == n && r.iter().any(|&x| x != 0.0))
        .collect();
    let x = Mat::from_fn(live.len(), n, |i, j| live[i][j] as f64);
    normalize_rows(x.as_ref())
}
