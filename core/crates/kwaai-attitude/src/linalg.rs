//! Small linear-algebra helpers on top of `faer` (pure Rust: no BLAS, LAPACK or OpenMP).
//!
//! Convention: a matrix of vectors stores one vector per **row** (`m x n`).

use faer::{Mat, MatRef, Side};

/// Dot product of two equal-length slices.
pub fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Euclidean norm of a slice.
pub fn norm(a: &[f64]) -> f64 {
    dot(a, a).sqrt()
}

/// Row `i` of `m` as an owned vector.
pub fn row(m: MatRef<'_, f64>, i: usize) -> Vec<f64> {
    (0..m.ncols()).map(|j| m[(i, j)]).collect()
}

/// Build a matrix from row vectors (all the same length).
pub fn from_rows(rows: &[Vec<f64>]) -> Mat<f64> {
    let n = rows.first().map_or(0, |r| r.len());
    Mat::from_fn(rows.len(), n, |i, j| rows[i][j])
}

/// Copy of `m` with every row scaled to unit length (zero rows stay zero).
pub fn normalize_rows(m: MatRef<'_, f64>) -> Mat<f64> {
    let norms: Vec<f64> = (0..m.nrows()).map(|i| norm(&row(m, i))).collect();
    Mat::from_fn(m.nrows(), m.ncols(), |i, j| {
        if norms[i] > 0.0 {
            m[(i, j)] / norms[i]
        } else {
            0.0
        }
    })
}

/// Mean of the rows.
pub fn mean_row(m: MatRef<'_, f64>) -> Vec<f64> {
    let n = m.nrows().max(1) as f64;
    (0..m.ncols())
        .map(|j| (0..m.nrows()).map(|i| m[(i, j)]).sum::<f64>() / n)
        .collect()
}

/// Symmetric eigen-decomposition with eigenvalues sorted **descending**;
/// eigenvectors are the matching columns of the returned matrix.
pub fn eigh_desc(c: MatRef<'_, f64>) -> (Vec<f64>, Mat<f64>) {
    let evd = c
        .self_adjoint_eigen(Side::Lower)
        .expect("self-adjoint eigendecomposition failed");
    let s = evd.S();
    let u = evd.U();
    let n = c.nrows();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| s[b].partial_cmp(&s[a]).unwrap_or(std::cmp::Ordering::Equal));
    let vals = order.iter().map(|&k| s[k]).collect();
    let vecs = Mat::from_fn(n, n, |i, j| u[(i, order[j])]);
    (vals, vecs)
}

/// Orthonormal basis (`n x (n - m)`, as columns) of the complement of the
/// column span of `q` (`n x m`, orthonormal columns). Householder QR of `[q | I]`.
pub fn complement_basis(q: MatRef<'_, f64>) -> Mat<f64> {
    let n = q.nrows();
    let m = q.ncols();
    if m == 0 {
        return Mat::identity(n, n);
    }
    let aug = Mat::from_fn(n, m + n, |i, j| {
        if j < m {
            q[(i, j)]
        } else if i == j - m {
            1.0
        } else {
            0.0
        }
    });
    let full = aug.qr().compute_thin_Q(); // n x n, first m columns span q
    Mat::from_fn(n, n - m, |i, j| full[(i, m + j)])
}

/// Centered covariance (`k x k`) of the rows of `x` expressed in basis `b`
/// (`n x k`, orthonormal columns).
pub fn covariance_in_basis(x: MatRef<'_, f64>, b: MatRef<'_, f64>) -> Mat<f64> {
    let z = x * b;
    let mu = mean_row(z.as_ref());
    let m = z.nrows();
    let k = z.ncols();
    let zc = Mat::from_fn(m, k, |i, j| z[(i, j)] - mu[j]);
    let denom = (m.saturating_sub(1)).max(1) as f64;
    let mut cov = zc.transpose() * &zc;
    for i in 0..k {
        for j in 0..k {
            cov[(i, j)] /= denom;
        }
    }
    cov
}

/// Deterministic pseudo-random numbers (SplitMix64 + Box-Muller): no external RNG crate,
/// identical sequences on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in (0, 1).
    pub fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
    /// Standard normal.
    pub fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}
