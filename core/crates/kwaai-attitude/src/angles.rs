//! Hyperspherical (n-sphere) coordinates for batches of unit vectors.
//!
//! Convention:
//!
//! ```text
//! x_1 = cos φ_1
//! x_i = sin φ_1 … sin φ_{i-1} cos φ_i        (i < n)
//! x_n = sin φ_1 … sin φ_{n-2} sin φ_{n-1}
//! ```
//!
//! with φ_1 … φ_{n-2} ∈ [0, π] and φ_{n-1} ∈ [0, 2π). Angles are computed from
//! suffix norms with `atan2`, which stays accurate near 0 and π at n = 384–1024.
//!
//! The *tail norm* `s_k = ‖x_{k+1:}‖ = ∏_{i≤k} sin φ_i` is the length not yet
//! located after `k` angles. For queries and documents in the same frame,
//! `|cos(q,x) − q_{1:k}·x_{1:k}| ≤ s_k(q)·s_k(x)` (the LEMP / FEXIPRO bound).

use faer::{Mat, MatRef};

/// Suffix norms: `T[i, k] = ‖Y[i, k..]‖` for `k = 0..=n` (`T[i, n] = 0`).
pub fn tail_norms(y: MatRef<'_, f64>) -> Mat<f64> {
    let (m, n) = (y.nrows(), y.ncols());
    let mut t = Mat::<f64>::zeros(m, n + 1);
    for i in 0..m {
        let mut acc = 0.0;
        for k in (0..n).rev() {
            acc += y[(i, k)] * y[(i, k)];
            t[(i, k)] = acc.sqrt();
        }
    }
    t
}

/// Cartesian rows (`m x n`, n ≥ 2) → angles (`m x (n-1)`). The radius is dropped.
pub fn to_angles(y: MatRef<'_, f64>) -> Mat<f64> {
    let (m, n) = (y.nrows(), y.ncols());
    assert!(n >= 2, "need at least 2 dimensions");
    let t = tail_norms(y);
    let two_pi = 2.0 * std::f64::consts::PI;
    Mat::from_fn(m, n - 1, |i, k| {
        if k < n - 2 {
            t[(i, k + 1)].atan2(y[(i, k)])
        } else {
            y[(i, n - 1)].atan2(y[(i, n - 2)]).rem_euclid(two_pi)
        }
    })
}

/// Angles (`m x (n-1)`) → unit Cartesian rows (`m x n`).
pub fn from_angles(a: MatRef<'_, f64>) -> Mat<f64> {
    let (m, n1) = (a.nrows(), a.ncols());
    let n = n1 + 1;
    let mut y = Mat::<f64>::zeros(m, n);
    for i in 0..m {
        let mut sin_prefix = 1.0;
        for k in 0..n1 {
            y[(i, k)] = sin_prefix * a[(i, k)].cos();
            sin_prefix *= a[(i, k)].sin();
        }
        y[(i, n - 1)] = sin_prefix;
    }
    y
}

/// `s_k = ∏_{i≤k} |sin φ_i|` for `k = 0..n-1` (`s_0 = 1`), shape `m x n`.
pub fn tail_norms_from_angles(a: MatRef<'_, f64>) -> Mat<f64> {
    let (m, n1) = (a.nrows(), a.ncols());
    let mut s = Mat::<f64>::zeros(m, n1 + 1);
    for i in 0..m {
        let mut p = 1.0;
        s[(i, 0)] = 1.0;
        for k in 0..n1 {
            p *= a[(i, k)].sin();
            s[(i, k + 1)] = p.abs();
        }
    }
    s
}
