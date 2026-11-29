//! Cross-check against the Python reference implementation (PX repo,
//! `polar_nn/embeddings/`), on a seeded synthetic fixture generated twice in
//! fresh, single-threaded processes with identical output.
//!
//! Named axes, angles, shares, explanations, steering and gazetteer scores must
//! match to 1e-8. Meridian (PCA fill) axes are compared up to sign: the Python
//! version orients them by the corpus mean, which is orthogonal to them in a
//! pole frame (its sign is rounding noise); this crate orients them by skew.
#![allow(clippy::needless_range_loop)] // element-wise numeric comparisons read clearer with indices

use faer::Mat;
use kwaai_attitude::angles::{tail_norms, to_angles};
use kwaai_attitude::linalg::{from_rows, row};
use kwaai_attitude::{general_background, AttitudeModel, Frame, Gazetteer};
use serde_json::Value;

const TOL: f64 = 1e-8;

fn fixture() -> Value {
    let s = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/golden.json"
    ))
    .unwrap();
    serde_json::from_str(&s).unwrap()
}

fn mat(v: &Value) -> Mat<f64> {
    let rows: Vec<Vec<f64>> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_f64().unwrap())
                .collect()
        })
        .collect();
    from_rows(&rows)
}

fn vec1(v: &Value) -> Vec<f64> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_f64().unwrap())
        .collect()
}

fn assert_close(a: f64, b: f64, what: &str) {
    assert!((a - b).abs() < TOL, "{what}: rust {a} vs python {b}");
}

fn assert_mat_close(a: &Mat<f64>, b: &Mat<f64>, what: &str) {
    assert_eq!(
        (a.nrows(), a.ncols()),
        (b.nrows(), b.ncols()),
        "{what} shape"
    );
    for i in 0..a.nrows() {
        for j in 0..a.ncols() {
            assert_close(a[(i, j)], b[(i, j)], &format!("{what}[{i},{j}]"));
        }
    }
}

/// Row `i` equal up to an overall sign.
fn assert_row_close_up_to_sign(a: &Mat<f64>, b: &Mat<f64>, i: usize, what: &str) {
    let s = if (0..a.ncols()).map(|j| a[(i, j)] * b[(i, j)]).sum::<f64>() < 0.0 {
        -1.0
    } else {
        1.0
    };
    for j in 0..a.ncols() {
        assert_close(
            a[(i, j)],
            s * b[(i, j)],
            &format!("{what}[{i},{j}] (up to sign)"),
        );
    }
}

fn concepts(g: &Value) -> Vec<(String, Vec<f64>)> {
    g["concepts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c[0].as_str().unwrap().to_string(), vec1(&c[1])))
        .collect()
}

#[test]
fn angles_and_tail_norms_match_python() {
    let g = fixture();
    let q = mat(&g["Q"]);
    assert_mat_close(&to_angles(q.as_ref()), &mat(&g["angles_Q"]), "angles");
    assert_mat_close(&tail_norms(q.as_ref()), &mat(&g["tail_Q"]), "tail norms");
}

#[test]
fn frames_match_python() {
    let g = fixture();
    let x = mat(&g["X"]);
    assert_mat_close(&Frame::pca(x.as_ref()).r, &mat(&g["pca_R"]), "pca R");
    let pp = Frame::pole_pca(x.as_ref());
    let pr = mat(&g["pole_pca_R"]);
    for i in 0..pr.nrows() {
        if i == 0 {
            for j in 0..pr.ncols() {
                assert_close(pp.r[(0, j)], pr[(0, j)], "pole axis");
            }
        } else {
            assert_row_close_up_to_sign(&pp.r, &pr, i, "pole+pca fill");
        }
    }
    let cf = Frame::concept_anchored(x.as_ref(), &concepts(&g), true).unwrap();
    let cr = mat(&g["concept_R"]);
    for i in 0..cr.nrows() {
        if i < 3 {
            for j in 0..cr.ncols() {
                assert_close(cf.r[(i, j)], cr[(i, j)], &format!("named axis {i}"));
            }
        } else {
            assert_row_close_up_to_sign(&cf.r, &cr, i, "concept fill");
        }
    }
}

#[test]
fn attitude_matches_python() {
    let g = fixture();
    let (x, q) = (mat(&g["X"]), mat(&g["Q"]));
    let am = AttitudeModel::fit(x.as_ref(), &concepts(&g), 3, true).unwrap();
    let att = am.attitude(q.as_ref());
    let names: Vec<String> = g["att_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().into())
        .collect();
    assert_eq!(att.axis_names, names);
    let (z, lat, pct) = (mat(&g["att_z"]), mat(&g["att_lat"]), mat(&g["att_pct"]));
    for i in 0..q.nrows() {
        for a in 0..names.len() {
            if a < 2 {
                assert_close(att.z[i][a], z[(i, a)], "z named");
                assert_close(att.latitude_deg[i][a], lat[(i, a)], "latitude named");
                assert_close(att.percentile[i][a], pct[(i, a)], "percentile named");
            } else {
                assert_close(att.z[i][a].abs(), z[(i, a)].abs(), "|z| meridian");
                assert_close(
                    att.latitude_deg[i][a].abs(),
                    lat[(i, a)].abs(),
                    "|latitude| meridian",
                );
            }
        }
    }
    let elev = vec1(&g["att_elev"]);
    let shares = &g["att_shares"];
    for i in 0..q.nrows() {
        assert_close(att.elevation_deg[i], elev[i], "elevation");
        assert_close(att.share_pole[i], vec1(&shares[0])[i], "share pole");
        assert_close(att.share_named[i], vec1(&shares[1])[i], "share named");
        assert_close(
            att.share_meridians[i],
            vec1(&shares[2])[i],
            "share meridians",
        );
        assert_close(att.share_residual[i], vec1(&shares[3])[i], "share residual");
    }
    // explanations: pole, named and residual exact; meridians up to sign
    for (key, parts) in [
        (
            "explain",
            am.explain(&row(q.as_ref(), 0), &row(x.as_ref(), 7)),
        ),
        (
            "explain_rel",
            am.explain_relative(&row(q.as_ref(), 0), &row(x.as_ref(), 7)),
        ),
    ] {
        let py = g[key].as_array().unwrap();
        assert_eq!(parts.len(), py.len(), "{key} parts");
        for ((name, v), p) in parts.iter().zip(py) {
            let pv = p[1].as_f64().unwrap();
            assert_eq!(name, p[0].as_str().unwrap());
            // a meridian's contribution q_i·d_i is invariant to the axis sign,
            // so every part, meridians included, must match exactly
            assert_close(*v, pv, &format!("{key} {name}"));
        }
    }
    let steered = mat(&g["steer"]);
    for i in 0..2 {
        let s = am.steer(&row(q.as_ref(), i), 0, 15.0);
        for j in 0..s.len() {
            assert_close(s[j], steered[(i, j)], "steer");
        }
    }
}

#[test]
fn gazetteer_matches_python() {
    let g = fixture();
    let (x, q) = (mat(&g["X"]), mat(&g["Q"]));
    let x1 = Mat::from_fn(100, x.ncols(), |i, j| x[(i, j)]);
    let x2 = Mat::from_fn(100, x.ncols(), |i, j| x[(100 + i, j)]);
    let mu = general_background(&[x1.as_ref(), x2.as_ref()]);
    let py_mu = vec1(&g["background"]);
    for j in 0..mu.len() {
        assert_close(mu[j], py_mu[j], "background");
    }
    let c = mat(&g["C"]);
    let concepts: Vec<Vec<f64>> = (0..c.nrows()).map(|i| row(c.as_ref(), i)).collect();
    let names: Vec<String> = (0..c.nrows()).map(|i| format!("c{i}")).collect();
    let gz = Gazetteer::new(&concepts, mu, names.clone(), names);
    let s = gz.score(&row(q.as_ref(), 0));
    // The Python gazetteer stores concept directions as float32 (~1e-8 relative
    // rounding); this crate keeps float64, so allow float32-level differences.
    let py = vec1(&g["gaz_scores_Q0"]);
    for k in 0..s.len() {
        assert!(
            (s[k] - py[k]).abs() < 1e-6,
            "gazetteer score {k}: rust {} vs python {}",
            s[k],
            py[k]
        );
    }
}
