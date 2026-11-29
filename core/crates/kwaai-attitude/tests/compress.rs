//! Transform coder: water-filling, quantizer, truncation as a special case.

use faer::Mat;
use kwaai_attitude::compress::{gauss_step, moments, waterfill, Coder};

#[test]
fn waterfill_spends_budget_and_favours_high_variance() {
    let var = [16.0, 4.0, 1.0, 0.0];
    let b = waterfill(&var, 4, 16);
    assert_eq!(b.iter().sum::<u32>(), 4);
    // distortions 16,4,1,0 -> coord 0 (now 4); tie 4,4 -> coord 0 (now 1);
    // 1,4,1 -> coord 1 (now 1); tie 1,1,1 -> coord 0
    assert_eq!(b, vec![3, 1, 0, 0]);
    // the bit cap stops a coordinate; a budget beyond the cap is not spent
    assert_eq!(waterfill(&[1.0], 10, 3), vec![3]);
}

#[test]
fn quantizer_error_shrinks_with_bits_and_zero_bits_gives_mean() {
    let c = |b| Coder {
        bits: vec![b],
        mu: vec![0.5],
        sd: vec![1.0],
    };
    assert_eq!(c(0).code(0, 3.0), 0.5);
    let xs: Vec<f64> = (0..200).map(|i| -2.5 + i as f64 * 0.025).collect();
    let err = |b| {
        xs.iter()
            .map(|&x| (c(b).code(0, x + 0.5) - (x + 0.5)).powi(2))
            .sum::<f64>()
    };
    assert!(err(1) > err(2) && err(2) > err(4) && err(4) > err(8));
    assert_eq!(c(32).code(0, 0.123), 0.123);
    assert!(gauss_step(9) < gauss_step(8));
}

#[test]
fn reconstructions_are_cell_centres_symmetric_about_the_mean() {
    let c = Coder {
        bits: vec![1],
        mu: vec![0.0],
        sd: vec![1.0],
    };
    assert!((c.code(0, 0.3) - 0.798).abs() < 1e-12);
    assert!((c.code(0, -0.3) + 0.798).abs() < 1e-12);
}

#[test]
fn truncation_is_a_coder_with_zero_bits_past_k() {
    let y = Mat::from_fn(4, 3, |i, j| (i * 3 + j) as f64);
    let (mu, sd) = moments(y.as_ref());
    let c = Coder {
        bits: vec![32, 32, 0],
        mu: mu.clone(),
        sd,
    };
    let r = c.apply(y.as_ref());
    for i in 0..4 {
        assert_eq!(r[(i, 0)], y[(i, 0)]);
        assert_eq!(r[(i, 2)], mu[2]);
    }
    assert_eq!(c.rate(), 64);
}
