//! Stage-2 analysis cross-checked against the Python reference (fixture
//! generated twice in fresh single-threaded processes, identical output).

#![allow(clippy::needless_range_loop)] // element-wise numeric comparisons read clearer with indices

use kwaai_attitude::analysis::{
    anisotropy, auc, coverage_curve, default_ks, greedy_axes, k_for_tail, off_pole_moment,
    participation_ratio, prepare_candidates, progressive_pruning,
};
use kwaai_attitude::linalg::from_rows;
use kwaai_attitude::Frame;
use serde_json::Value;

fn fixture() -> Value {
    let s = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/golden_analysis.json"
    ))
    .unwrap();
    serde_json::from_str(&s).unwrap()
}

fn rows(v: &Value) -> Vec<Vec<f64>> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_f64().unwrap())
                .collect()
        })
        .collect()
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

#[test]
fn geometry_matches_python() {
    let g = fixture();
    let x = from_rows(&rows(&g["X"]));
    let a = anisotropy(x.as_ref());
    let pa = &g["anisotropy"];
    assert!((a.mean_pairwise_cos - f(&pa["mean_pairwise_cos"])).abs() < 1e-10);
    assert!((a.pole_angle_mean_deg - f(&pa["pole_angle_mean_deg"])).abs() < 1e-8);
    assert!((a.pole_angle_p90_deg - f(&pa["pole_angle_p90_deg"])).abs() < 1e-8);
    assert!((participation_ratio(x.as_ref()) - f(&g["participation_ratio"])).abs() < 1e-8);
    let pole = Frame::pole_pca(x.as_ref());
    assert_eq!(
        k_for_tail(pole.rotate(x.as_ref()).as_ref(), 0.5),
        g["k_tail_pole"].as_u64().unwrap() as usize
    );
    let ks: Vec<usize> = g["ks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as usize)
        .collect();
    assert_eq!(default_ks(x.ncols()), ks);
}

#[test]
fn pruning_matches_python() {
    let g = fixture();
    let (x, q) = (from_rows(&rows(&g["X"])), from_rows(&rows(&g["Q"])));
    let pole = Frame::pole_pca(x.as_ref());
    let ks = default_ks(x.ncols());
    let pr = progressive_pruning(
        pole.rotate(q.as_ref()).as_ref(),
        pole.rotate(x.as_ref()).as_ref(),
        &ks,
        5,
    )
    .unwrap();
    let pp = &g["pruning"];
    assert!((pr.read_fraction - f(&pp["read_fraction"])).abs() < 1e-10);
    let alive: Vec<f64> = pp["alive_frac"].as_array().unwrap().iter().map(f).collect();
    for (a, b) in pr.alive_frac.iter().zip(&alive) {
        assert!((a - b).abs() < 1e-12);
    }
}

#[test]
fn greedy_axes_and_coverage_match_python() {
    let g = fixture();
    let x = from_rows(&rows(&g["X"]));
    let c = from_rows(&rows(&g["C"]));
    let (pole, m, total) = off_pole_moment(x.as_ref());
    assert!((total - f(&g["total"])).abs() < 1e-10);
    let cand = prepare_candidates(c.as_ref(), &pole);
    let gr = greedy_axes(cand.as_ref(), m.as_ref(), 6, None, 0.0, None);
    let picked: Vec<usize> = g["greedy_picked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as usize)
        .collect();
    assert_eq!(gr.picked, picked);
    let kept: Vec<f64> = g["greedy_retained"]
        .as_array()
        .unwrap()
        .iter()
        .map(f)
        .collect();
    for (a, b) in gr.retained.iter().zip(&kept) {
        assert!((a - b).abs() < 1e-8);
    }
    let cov = coverage_curve(gr.axes.as_ref(), m.as_ref(), total, &[2, 4, 6]);
    let pc: Vec<f64> = g["greedy_coverage"]
        .as_array()
        .unwrap()
        .iter()
        .map(f)
        .collect();
    for (a, b) in cov.iter().zip(&pc) {
        assert!((a.unwrap() - b).abs() < 1e-10);
    }
}

#[test]
fn auc_known_values() {
    assert_eq!(
        auc(&[0.1, 0.4, 0.35, 0.8], &[false, false, true, true]),
        0.75
    );
    assert_eq!(auc(&[1.0, 2.0, 3.0], &[false, true, true]), 1.0);
    assert_eq!(auc(&[0.5, 0.5], &[false, true]), 0.5);
}
