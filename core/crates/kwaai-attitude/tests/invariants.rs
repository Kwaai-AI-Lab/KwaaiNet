//! Invariants mirrored from the Python research suite (polar_nn/tests).
#![allow(clippy::needless_range_loop)] // element-wise numeric comparisons read clearer with indices

use faer::Mat;
use kwaai_attitude::angles::{from_angles, tail_norms, tail_norms_from_angles, to_angles};
use kwaai_attitude::linalg::{dot, from_rows, norm, normalize_rows, row, Rng};
use kwaai_attitude::{general_background, AttitudeModel, Frame, Gazetteer};
use proptest::prelude::*;

fn unit_rows(m: usize, n: usize, seed: u64, cone: f64) -> Mat<f64> {
    let mut rng = Rng::new(seed);
    let offset: Vec<f64> = (0..n).map(|_| cone * rng.normal()).collect();
    let x = Mat::from_fn(m, n, |_, j| rng.normal() + offset[j]);
    normalize_rows(x.as_ref())
}

fn max_abs_diff(a: &Mat<f64>, b: &Mat<f64>) -> f64 {
    let mut d = 0.0f64;
    for i in 0..a.nrows() {
        for j in 0..a.ncols() {
            d = d.max((a[(i, j)] - b[(i, j)]).abs());
        }
    }
    d
}

#[test]
fn round_trip_at_embedding_dimensions() {
    for n in [2, 3, 10, 384, 768] {
        let x = unit_rows(20, n, n as u64, 0.0);
        let back = from_angles(to_angles(x.as_ref()).as_ref());
        assert!(max_abs_diff(&x, &back) < 1e-10, "n={n}");
    }
}

#[test]
fn near_pole_accuracy() {
    let mut v = Mat::<f64>::zeros(1, 64);
    v[(0, 0)] = (1e-9f64).cos();
    v[(0, 1)] = (1e-9f64).sin();
    assert!((to_angles(v.as_ref())[(0, 0)] - 1e-9).abs() < 1e-15);
}

#[test]
fn tail_norm_is_product_of_sines() {
    let x = unit_rows(25, 33, 7, 0.0);
    let t = tail_norms(x.as_ref());
    let s = tail_norms_from_angles(to_angles(x.as_ref()).as_ref());
    for i in 0..x.nrows() {
        for k in 0..33 {
            assert!((t[(i, k)] - s[(i, k)]).abs() < 1e-10);
        }
    }
}

fn check_frame(f: &Frame, x: &Mat<f64>) {
    let n = x.ncols();
    let rrt = &f.r * f.r.transpose();
    assert!(
        max_abs_diff(&rrt, &Mat::identity(n, n)) < 1e-10,
        "{} not orthogonal",
        f.name
    );
    let y = f.rotate(x.as_ref());
    assert!(
        max_abs_diff(&(&y * y.transpose()), &(x * x.transpose())) < 1e-10,
        "{} changes cosines",
        f.name
    );
}

#[test]
fn frames_are_orthogonal_and_preserve_cosine() {
    let x = unit_rows(200, 32, 3, 1.5);
    let mut a = vec![0.0; 32];
    a[0] = 1.0;
    let mut b = vec![0.0; 32];
    b[0] = 1.0;
    b[1] = 1.0;
    let concepts = vec![("a".to_string(), a), ("b".to_string(), b)];
    for f in [
        Frame::raw(32),
        Frame::random(32, 1),
        Frame::pca(x.as_ref()),
        Frame::pole_pca(x.as_ref()),
        Frame::concept_anchored(x.as_ref(), &concepts, true).unwrap(),
    ] {
        check_frame(&f, &x);
    }
}

#[test]
fn pole_axis_is_mean_direction_and_gram_schmidt_order() {
    let x = unit_rows(300, 16, 5, 2.0);
    let f = Frame::pole_pca(x.as_ref());
    let mu = kwaai_attitude::linalg::mean_row(x.as_ref());
    let nm = norm(&mu);
    for j in 0..16 {
        assert!((f.r[(0, j)] - mu[j] / nm).abs() < 1e-10);
    }
    let mut a = vec![0.0; 8];
    a[0] = 1.0;
    let mut b = vec![0.0; 8];
    b[0] = 1.0;
    b[1] = 1.0;
    let x8 = unit_rows(100, 8, 9, 0.0);
    let g =
        Frame::concept_anchored(x8.as_ref(), &[("a".into(), a), ("b".into(), b)], false).unwrap();
    assert!((g.r[(0, 0)] - 1.0).abs() < 1e-12);
    assert!((g.r[(1, 1)].abs() - 1.0).abs() < 1e-12);
    assert!((g.retained[1] - 0.5f64.sqrt()).abs() < 1e-12);
}

#[test]
fn degenerate_concept_is_an_error() {
    let x = unit_rows(50, 4, 1, 0.0);
    let a = vec![1.0, 0.0, 0.0, 0.0];
    let r = Frame::concept_anchored(
        x.as_ref(),
        &[("a".into(), a.clone()), ("again".into(), a)],
        false,
    );
    assert!(r.is_err());
}

#[test]
fn frames_are_deterministic() {
    let x = unit_rows(150, 24, 11, 1.0);
    let f1 = Frame::pole_pca(x.as_ref());
    let f2 = Frame::pole_pca(x.as_ref());
    assert_eq!(max_abs_diff(&f1.r, &f2.r), 0.0);
}

fn model(x: &Mat<f64>, k: usize) -> AttitudeModel {
    let n = x.ncols();
    let mut a = vec![0.0; n];
    a[3] = 1.0;
    let mut b = vec![0.0; n];
    b[5] = 1.0;
    b[3] = 0.3;
    AttitudeModel::fit(
        x.as_ref(),
        &[("certitude".into(), a), ("benefit".into(), b)],
        k,
        true,
    )
    .unwrap()
}

#[test]
fn explanations_sum_exactly() {
    let x = unit_rows(400, 24, 2, 1.5);
    let m = model(&x, 4);
    let (q, d) = (row(x.as_ref(), 0), row(x.as_ref(), 1));
    let parts: f64 = m.explain(&q, &d).iter().map(|(_, v)| v).sum();
    assert!((parts - dot(&q, &d)).abs() < 1e-12);
    let mean = kwaai_attitude::linalg::mean_row(x.as_ref());
    let rel: f64 = m.explain_relative(&q, &d).iter().map(|(_, v)| v).sum();
    assert!((rel - (dot(&q, &d) - dot(&q, &mean))).abs() < 1e-10);
}

#[test]
fn shares_sum_to_one_axis_reads_plus_90_and_z_is_centered() {
    let x = unit_rows(400, 24, 2, 1.5);
    let m = model(&x, 4);
    let att = m.attitude(x.as_ref());
    for i in 0..x.nrows() {
        let t =
            att.share_pole[i] + att.share_named[i] + att.share_meridians[i] + att.share_residual[i];
        assert!((t - 1.0).abs() < 1e-10);
    }
    let a0 = m.attitude(from_rows(&[m.axis_direction(0)]).as_ref());
    assert!((a0.latitude_deg[0][0] - 90.0).abs() < 1e-6);
    let mean_z: f64 = att.z.iter().map(|r| r[0]).sum::<f64>() / att.z.len() as f64;
    assert!(mean_z.abs() < 1e-8);
}

#[test]
fn steering_preserves_norm_and_moves_toward_axis() {
    let x = unit_rows(400, 24, 2, 1.5);
    let m = model(&x, 4);
    for i in 0..20 {
        let q = row(x.as_ref(), i);
        let s = m.steer(&q, 0, 15.0);
        assert!((norm(&s) - 1.0).abs() < 1e-12);
        assert!((dot(&q, &s).clamp(-1.0, 1.0).acos().to_degrees() - 15.0).abs() < 1e-6);
        let before = m
            .attitude(from_rows(std::slice::from_ref(&q)).as_ref())
            .latitude_deg[0][0];
        let after = m.attitude(from_rows(&[s]).as_ref()).latitude_deg[0][0];
        assert!(after > before);
    }
}

#[test]
fn gazetteer_scores_and_shared() {
    let x = unit_rows(300, 16, 4, 1.0);
    let mut rng = Rng::new(5);
    let c: Vec<Vec<f64>> = (0..50)
        .map(|_| (0..16).map(|_| rng.normal()).collect())
        .collect();
    let (x1, x2) = (
        Mat::from_fn(150, 16, |i, j| x[(i, j)]),
        Mat::from_fn(150, 16, |i, j| x[(150 + i, j)]),
    );
    let mu = general_background(&[x1.as_ref(), x2.as_ref()]);
    let names: Vec<String> = (0..50).map(|i| format!("c{i}")).collect();
    let g = Gazetteer::new(&c, mu.clone(), names.clone(), names);
    let x0 = row(x.as_ref(), 0);
    let s = g.score(&x0);
    let cn: Vec<f64> = c[3].iter().map(|v| v / norm(&c[3])).collect();
    assert!((s[3] - (dot(&x0, &cn) - dot(&mu, &cn))).abs() < 1e-12);
    let top = g.read(&x0, 5);
    assert!(top[0].1 >= top[4].1);
    assert!(g
        .shared(&x0, &x0, 3)
        .iter()
        .all(|(_, a, b)| *a > 0.0 && *b > 0.0));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn prefix_bound_contains_true_cosine(n in 2usize..60, seed in 0u64..10_000) {
        let q = unit_rows(1, n, seed, 0.0);
        let x = unit_rows(1, n, seed + 1, 0.0);
        let (qr, xr) = (row(q.as_ref(), 0), row(x.as_ref(), 0));
        let truth = dot(&qr, &xr);
        let (tq, tx) = (tail_norms(q.as_ref()), tail_norms(x.as_ref()));
        for k in 0..=n {
            let prefix = dot(&qr[..k], &xr[..k]);
            let slack = tq[(0, k)] * tx[(0, k)];
            prop_assert!(prefix - slack - 1e-12 <= truth && truth <= prefix + slack + 1e-12);
        }
    }

    #[test]
    fn round_trip_any_vector(n in 2usize..80, seed in 0u64..10_000) {
        let x = unit_rows(3, n, seed, 0.0);
        let back = from_angles(to_angles(x.as_ref()).as_ref());
        prop_assert!(max_abs_diff(&x, &back) < 1e-9);
    }
}

/// Unit rows in a narrow cone: a strong shared direction plus a decaying
/// spectrum of variation, as sentence embeddings look.
fn cone_rows(m: usize, n: usize, seed: u64) -> Mat<f64> {
    let mut rng = Rng::new(seed);
    let centre: Vec<f64> = (0..n).map(|_| rng.normal()).collect();
    let cn = norm(&centre);
    let x = Mat::from_fn(m, n, |_, j| {
        3.0 * centre[j] / cn + 0.6 * rng.normal() / (1.0 + j as f64 / 3.0)
    });
    normalize_rows(x.as_ref())
}

fn f32_rows(x: &Mat<f64>) -> Vec<Vec<f32>> {
    (0..x.nrows())
        .map(|i| (0..x.ncols()).map(|j| x[(i, j)] as f32).collect())
        .collect()
}

#[test]
fn pole_pca_from_rows_is_orthogonal_and_preserves_cosine() {
    let x = cone_rows(400, 48, 21);
    let rows = f32_rows(&x);
    let refs: Vec<&[f32]> = rows.iter().map(|r| r.as_slice()).collect();
    let f = Frame::pole_pca_from_rows(&refs);
    assert_eq!(f.name, "pole+pca");
    assert_eq!(f.axis_names, vec!["pole".to_string()]);
    check_frame(&f, &x);
    // matches pole_pca on the same (f32-rounded, renormalised) rows
    let xr = normalize_rows(Mat::from_fn(400, 48, |i, j| rows[i][j] as f64).as_ref());
    assert!(max_abs_diff(&f.r, &Frame::pole_pca(xr.as_ref()).r) < 1e-12);
    // plain PCA from rows is unchanged by the refactor
    assert!(max_abs_diff(&Frame::pca_from_rows(&refs).r, &Frame::pca(xr.as_ref()).r) < 1e-12);
}

#[test]
fn from_rows_skips_zero_and_short_rows() {
    let x = cone_rows(100, 16, 4);
    let mut rows = f32_rows(&x);
    rows.push(vec![0.0; 16]);
    rows.push(vec![1.0; 3]);
    let refs: Vec<&[f32]> = rows.iter().map(|r| r.as_slice()).collect();
    let clean: Vec<&[f32]> = refs[..100].to_vec();
    assert!(
        max_abs_diff(
            &Frame::pole_pca_from_rows(&refs).r,
            &Frame::pole_pca_from_rows(&clean).r
        ) < 1e-12
    );
}

#[test]
fn pole_first_keeps_more_energy_on_a_cone() {
    let x = cone_rows(600, 64, 9);
    let (pca, pole) = (Frame::pca(x.as_ref()), Frame::pole_pca(x.as_ref()));
    for k in [1, 2, 4, 8, 16, 32] {
        let (ep, eq) = (pca.prefix_energy(x.as_ref(), k), pole.prefix_energy(x.as_ref(), k));
        assert!(eq >= ep - 1e-12, "k={k}: pole {eq} < pca {ep}");
    }
    // on a cone the gap at small k is large
    assert!(pole.prefix_energy(x.as_ref(), 4) > pca.prefix_energy(x.as_ref(), 4) + 0.3);
    // all axes keep everything
    assert!((pole.prefix_energy(x.as_ref(), 64) - 1.0).abs() < 1e-10);
    assert!((pca.prefix_energy(x.as_ref(), 64) - 1.0).abs() < 1e-10);
}
