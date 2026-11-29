//! Semantic attitude: reading a unit embedding as named coordinates.
//!
//! | term | meaning |
//! |---|---|
//! | elevation | angle from the pole (corpus mean direction), degrees |
//! | latitude | 90° − conditional angle on a named axis: +90° fully on the + pole, 0° neutral |
//! | meridian j | discovered axis j (PCA of what the named axes leave) |
//! | residual | share of the vector outside pole, named axes and the meridians shown |
//!
//! Latitudes after the first axis are *conditional*: measured in the subspace
//! left after removing the earlier axes. They are also reported relative to the
//! corpus (z-score and percentile), because raw latitudes crowd near 0°.
//! The frame is a rotation, so per-axis contributions to a cosine sum to it.

use faer::{Mat, MatRef};
use serde::Serialize;

use crate::frames::{Frame, FrameError};
use crate::linalg::{dot, mean_row, norm, normalize_rows, row};

/// Attitudes of a batch of vectors. Axis order: named axes, then meridians.
#[derive(Clone, Debug, Serialize)]
pub struct Attitude {
    pub axis_names: Vec<String>,
    pub elevation_deg: Vec<f64>,
    /// `[vector][axis]` conditional latitudes (degrees), frame order.
    pub latitude_deg: Vec<Vec<f64>>,
    pub z: Vec<Vec<f64>>,
    pub percentile: Vec<Vec<f64>>,
    pub share_pole: Vec<f64>,
    pub share_named: Vec<f64>,
    pub share_meridians: Vec<f64>,
    pub share_residual: Vec<f64>,
}

/// Pole + named concept axes + discovered meridians, fitted on a corpus.
#[derive(Clone, Debug)]
pub struct AttitudeModel {
    pub frame: Frame,
    pub concept_names: Vec<String>,
    pub n_meridians: usize,
    pub use_pole: bool,
    /// Show concept names as given (ontology concepts) instead of "<name> latitude".
    pub plain_names: bool,
    mean_lat: Vec<f64>,
    std_lat: Vec<f64>,
    sorted_lat: Vec<Vec<f64>>,
    mean_y: Vec<f64>,
}

/// Latitudes (degrees) of the first `upto` axes of the angle chain:
/// `90 − arccos(y_i / s_{i-1})`, where `s_{i-1}` is the tail norm before axis `i`.
pub fn conditional_latitudes(y: MatRef<'_, f64>, upto: usize) -> Mat<f64> {
    let (m, n) = (y.nrows(), y.ncols());
    let upto = upto.min(n);
    Mat::from_fn(m, upto, |i, a| {
        let prev: f64 = (0..a).map(|k| y[(i, k)] * y[(i, k)]).sum();
        let tail = (1.0 - prev).max(1e-300).sqrt();
        let c = (y[(i, a)] / tail).clamp(-1.0, 1.0);
        90.0 - c.acos().to_degrees()
    })
}

impl AttitudeModel {
    /// Fit on a corpus `x` (rows, need not be normalized).
    pub fn fit(
        x: MatRef<'_, f64>,
        concepts: &[(String, Vec<f64>)],
        n_meridians: usize,
        use_pole: bool,
    ) -> Result<AttitudeModel, FrameError> {
        let x = normalize_rows(x);
        let frame = Frame::concept_anchored(x.as_ref(), concepts, use_pole)?;
        let y = frame.rotate(x.as_ref());
        let mean_y = mean_row(y.as_ref());
        let mut am = AttitudeModel {
            frame,
            concept_names: concepts.iter().map(|(n, _)| n.clone()).collect(),
            n_meridians,
            use_pole,
            plain_names: false,
            mean_lat: vec![],
            std_lat: vec![],
            sorted_lat: vec![],
            mean_y,
        };
        let lat = am.raw_latitudes(y.as_ref());
        let k = lat.ncols();
        let m = lat.nrows() as f64;
        for a in 0..k {
            let col: Vec<f64> = (0..lat.nrows()).map(|i| lat[(i, a)]).collect();
            let mu = col.iter().sum::<f64>() / m;
            let var = col.iter().map(|v| (v - mu) * (v - mu)).sum::<f64>() / m;
            let mut sorted = col.clone();
            sorted.sort_by(|p, q| p.partial_cmp(q).unwrap_or(std::cmp::Ordering::Equal));
            am.mean_lat.push(mu);
            am.std_lat.push(var.sqrt() + 1e-12);
            am.sorted_lat.push(sorted);
        }
        Ok(am)
    }

    fn offset(&self) -> usize {
        usize::from(self.use_pole)
    }

    pub fn n_named(&self) -> usize {
        self.concept_names.len()
    }

    /// Names of the reported axes: named axes, then meridians.
    pub fn axis_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .concept_names
            .iter()
            .map(|n| {
                if self.plain_names || n.ends_with("itude") {
                    n.clone()
                } else {
                    format!("{n} latitude")
                }
            })
            .collect();
        out.extend((1..=self.n_meridians).map(|j| format!("meridian {j}")));
        out
    }

    /// Unit direction (original space) of reported axis `i`.
    pub fn axis_direction(&self, i: usize) -> Vec<f64> {
        self.frame.axis(self.offset() + i)
    }

    fn raw_latitudes(&self, y: MatRef<'_, f64>) -> Mat<f64> {
        let o = self.offset();
        let upto = o + self.n_named() + self.n_meridians;
        let all = conditional_latitudes(y, upto);
        Mat::from_fn(all.nrows(), upto - o, |i, a| all[(i, o + a)])
    }

    /// Attitudes of the rows of `x`.
    pub fn attitude(&self, x: MatRef<'_, f64>) -> Attitude {
        let x = normalize_rows(x);
        let y = self.frame.rotate(x.as_ref());
        let lat = self.raw_latitudes(y.as_ref());
        let (o, m, k) = (self.offset(), self.n_named(), self.n_meridians);
        let mut out = Attitude {
            axis_names: self.axis_names(),
            elevation_deg: vec![],
            latitude_deg: vec![],
            z: vec![],
            percentile: vec![],
            share_pole: vec![],
            share_named: vec![],
            share_meridians: vec![],
            share_residual: vec![],
        };
        for i in 0..y.nrows() {
            let l: Vec<f64> = (0..lat.ncols()).map(|a| lat[(i, a)]).collect();
            out.z.push(
                l.iter()
                    .enumerate()
                    .map(|(a, v)| (v - self.mean_lat[a]) / self.std_lat[a])
                    .collect(),
            );
            out.percentile.push(
                l.iter()
                    .enumerate()
                    .map(|(a, v)| {
                        let s = &self.sorted_lat[a];
                        100.0 * s.partition_point(|w| w < v) as f64 / s.len() as f64
                    })
                    .collect(),
            );
            out.latitude_deg.push(l);
            let sq = |a: usize, b: usize| (a..b).map(|j| y[(i, j)] * y[(i, j)]).sum::<f64>();
            let n = y.ncols();
            out.share_pole
                .push(if self.use_pole { sq(0, 1) } else { 0.0 });
            out.share_named.push(sq(o, o + m));
            out.share_meridians.push(sq(o + m, o + m + k));
            out.share_residual.push(sq(o + m + k, n));
            out.elevation_deg.push(if self.use_pole {
                y[(i, 0)].clamp(-1.0, 1.0).acos().to_degrees()
            } else {
                f64::NAN
            });
        }
        out
    }

    fn rotated_unit(&self, v: &[f64]) -> Vec<f64> {
        let nv = norm(v);
        let u: Vec<f64> = v.iter().map(|x| x / nv).collect();
        (0..self.frame.r.nrows())
            .map(|a| dot(&row(self.frame.r.as_ref(), a), &u))
            .collect()
    }

    fn group(&self, c: &[f64]) -> Vec<(String, f64)> {
        let (o, m, k) = (self.offset(), self.n_named(), self.n_meridians);
        let mut out = Vec::new();
        if self.use_pole {
            out.push(("pole".to_string(), c[0]));
        }
        for (j, name) in self.axis_names().into_iter().enumerate() {
            out.push((name, c[o + j]));
        }
        out.push(("residual".to_string(), c[o + m + k..].iter().sum()));
        out
    }

    /// Exact split of `cos(q, d)` into pole, named axes, meridians and residual.
    pub fn explain(&self, q: &[f64], d: &[f64]) -> Vec<(String, f64)> {
        let (yq, yd) = (self.rotated_unit(q), self.rotated_unit(d));
        let c: Vec<f64> = yq.iter().zip(&yd).map(|(a, b)| a * b).collect();
        self.group(&c)
    }

    /// Why `d` beats the *average* corpus document for `q`: splits
    /// `cos(q, d) − mean cos(q, ·)` exactly into `q_i (d_i − mean_i)`.
    pub fn explain_relative(&self, q: &[f64], d: &[f64]) -> Vec<(String, f64)> {
        let (yq, yd) = (self.rotated_unit(q), self.rotated_unit(d));
        let c: Vec<f64> = (0..yq.len())
            .map(|i| yq[i] * (yd[i] - self.mean_y[i]))
            .collect();
        self.group(&c)
    }

    /// Rotate `q` by `degrees` along the great circle toward (+) or away from (−)
    /// reported axis `axis`. Norm is preserved. (Normalized additive steering
    /// `q + λa` follows the same great circle; this measures it in degrees.)
    pub fn steer(&self, q: &[f64], axis: usize, degrees: f64) -> Vec<f64> {
        let nq = norm(q);
        let q: Vec<f64> = q.iter().map(|x| x / nq).collect();
        let a = self.axis_direction(axis);
        let qa = dot(&q, &a);
        let mut u: Vec<f64> = a.iter().zip(&q).map(|(ai, qi)| ai - qa * qi).collect();
        let nu = norm(&u);
        if nu < 1e-12 {
            return q;
        }
        u.iter_mut().for_each(|v| *v /= nu);
        let t = degrees.to_radians();
        q.iter()
            .zip(&u)
            .map(|(qi, ui)| t.cos() * qi + t.sin() * ui)
            .collect()
    }
}
