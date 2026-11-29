//! Transform coding of embeddings: graded forgetting measured in bits.
//!
//! A vector is rotated into a frame and each coordinate `i` is stored with
//! `b_i` bits by a uniform quantizer centred on the coordinate's mean. Bits are
//! allocated greedily by reverse water-filling: the next bit goes to the
//! coordinate whose current distortion `σ_i² · 4^{−b_i}` is largest, which is
//! the classical transform-coding allocation (optimal for Gaussian sources at
//! high rate). A coordinate with 0 bits is reconstructed at its mean, so it is
//! *forgotten* while the coarse location carried by the leading coordinates is
//! kept. Truncation (keep `k` coordinates, forget the rest) is the special case
//! `b_i = B` for `i < k`, `0` otherwise.
//!
//! The same coder applies to hyperspherical angles ([`crate::angles`]) instead
//! of Cartesian frame coordinates.

use faer::{Mat, MatRef};

/// Step size `Δ/σ` of the optimal uniform quantizer for a unit Gaussian with
/// `2^b` levels (Max, 1960), for `b = 1..=8`; beyond 8 bits the step halves per bit.
const GAUSS_STEP: [f64; 8] = [
    1.596, 0.9957, 0.5860, 0.3352, 0.1881, 0.1041, 0.0569, 0.0308,
];

/// `Δ/σ` for `b ≥ 1` bits.
pub fn gauss_step(b: u32) -> f64 {
    if b == 0 {
        f64::INFINITY
    } else if (b as usize) <= GAUSS_STEP.len() {
        GAUSS_STEP[b as usize - 1]
    } else {
        GAUSS_STEP[GAUSS_STEP.len() - 1] / 2f64.powi(b as i32 - GAUSS_STEP.len() as i32)
    }
}

/// Greedy reverse water-filling: `budget` bits over coordinates with the given
/// variances, at most `max_bits` each. Ties go to the lower coordinate.
pub fn waterfill(var: &[f64], budget: usize, max_bits: u32) -> Vec<u32> {
    let mut bits = vec![0u32; var.len()];
    let mut dist: Vec<f64> = var.to_vec();
    for _ in 0..budget {
        let mut best: Option<usize> = None;
        for i in 0..var.len() {
            if bits[i] < max_bits && best.is_none_or(|b| dist[i] > dist[b]) {
                best = Some(i);
            }
        }
        let Some(i) = best else { break };
        bits[i] += 1;
        dist[i] /= 4.0;
    }
    bits
}

/// Per-coordinate means and standard deviations of the rows of `y`.
pub fn moments(y: MatRef<'_, f64>) -> (Vec<f64>, Vec<f64>) {
    let (m, n) = (y.nrows() as f64, y.ncols());
    let mu: Vec<f64> = (0..n)
        .map(|j| (0..y.nrows()).map(|i| y[(i, j)]).sum::<f64>() / m)
        .collect();
    let sd: Vec<f64> = (0..n)
        .map(|j| {
            ((0..y.nrows())
                .map(|i| (y[(i, j)] - mu[j]).powi(2))
                .sum::<f64>()
                / m)
                .sqrt()
        })
        .collect();
    (mu, sd)
}

/// A scalar coder: bits, centre and scale per coordinate.
#[derive(Clone, Debug)]
pub struct Coder {
    pub bits: Vec<u32>,
    pub mu: Vec<f64>,
    pub sd: Vec<f64>,
}

impl Coder {
    /// Total bits per vector.
    pub fn rate(&self) -> usize {
        self.bits.iter().map(|&b| b as usize).sum()
    }

    /// Quantize and reconstruct one value of coordinate `j`.
    pub fn code(&self, j: usize, x: f64) -> f64 {
        let b = self.bits[j];
        if b == 0 || self.sd[j] <= 0.0 {
            return self.mu[j];
        }
        if b >= 32 {
            return x;
        }
        let step = gauss_step(b) * self.sd[j];
        let levels = 1u64 << b;
        // cells centred on mu: c = 0..levels-1, reconstruction mu + (c - (L-1)/2) * step
        let half = (levels as f64 - 1.0) / 2.0;
        let c = ((x - self.mu[j]) / step + half)
            .round()
            .clamp(0.0, levels as f64 - 1.0);
        self.mu[j] + (c - half) * step
    }

    /// Quantize and reconstruct every row of `y`.
    pub fn apply(&self, y: MatRef<'_, f64>) -> Mat<f64> {
        Mat::from_fn(y.nrows(), y.ncols(), |i, j| self.code(j, y[(i, j)]))
    }
}
