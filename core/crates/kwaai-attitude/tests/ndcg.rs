//! nDCG@k against hand-computed values (linear gain, as trec_eval).

use faer::Mat;
use kwaai_attitude::analysis::ndcg_at_k;

fn scores(rows: &[&[f64]]) -> Mat<f64> {
    Mat::from_fn(rows.len(), rows[0].len(), |i, j| rows[i][j])
}

#[test]
fn perfect_ranking_is_one() {
    let s = scores(&[&[0.9, 0.8, 0.1, 0.0]]);
    let v = ndcg_at_k(s.as_ref(), &[vec![(0, 2.0), (1, 1.0)]], 10);
    assert!((v - 1.0).abs() < 1e-12);
}

#[test]
fn hand_computed_graded_case() {
    // ranking: doc2 (g=1), doc0 (g=2), doc1 (0), doc3 (0)
    let s = scores(&[&[0.8, 0.5, 0.9, 0.1]]);
    let v = ndcg_at_k(s.as_ref(), &[vec![(0, 2.0), (2, 1.0)]], 10);
    let dcg = 1.0 / 2f64.log2() + 2.0 / 3f64.log2();
    let idcg = 2.0 / 2f64.log2() + 1.0 / 3f64.log2();
    assert!((v - dcg / idcg).abs() < 1e-12);
}

#[test]
fn cutoff_and_skipped_queries() {
    // relevant doc ranked 3rd, k = 2 -> 0; second query has no judgments and is skipped
    let s = scores(&[&[0.9, 0.8, 0.7], &[0.1, 0.2, 0.3]]);
    let v = ndcg_at_k(s.as_ref(), &[vec![(2, 1.0)], vec![]], 2);
    assert_eq!(v, 0.0);
    assert!(ndcg_at_k(s.as_ref(), &[vec![], vec![]], 2).is_nan());
}
