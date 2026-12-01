//! Two-stage prefix search against exact and HNSW search on real embeddings.
//!
//! ```text
//! cargo run --release -p kwaai-storage --features two-stage --example two_stage_bench -- \
//!     <docs.npy> <queries.npy> [k,L ...] [frame=pca|pole_pca|both]
//! ```
//!
//! Loads documents and queries (`.npy`, rows = vectors; NaN rows skipped) into a
//! `TenantIndex` and reports, per method, median and p95 query latency (µs,
//! single thread) and recall@10 against exact search. Default settings:
//! `32,200 64,100 64,200 64,500 128,100`; default frame `pca`.

use std::time::Instant;

use kwaai_attitude::npy::read_matrix;
use kwaai_storage::two_stage::PrefixFrame;
use kwaai_storage::TenantIndex;

fn rows(path: &str) -> Vec<Vec<f32>> {
    let m = read_matrix(std::path::Path::new(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    (0..m.nrows())
        .map(|i| {
            (0..m.ncols())
                .map(|j| m[(i, j)] as f32)
                .collect::<Vec<f32>>()
        })
        .filter(|r| r.iter().all(|x| x.is_finite()))
        .collect()
}

fn pct(mut v: Vec<f64>, p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn run(name: &str, qs: &[Vec<f32>], exact: &[Vec<i64>], f: impl Fn(&[f32]) -> Vec<(i64, f64)>) {
    let mut lat = vec![];
    let mut kept = 0usize;
    for (q, ex) in qs.iter().zip(exact) {
        let t = Instant::now();
        let r = f(q);
        lat.push(t.elapsed().as_secs_f64() * 1e6);
        kept += r.iter().filter(|x| ex.contains(&x.0)).count();
    }
    println!(
        "{name:<16} median {:>9.0} µs   p95 {:>9.0} µs   recall@10 {:.3}",
        pct(lat.clone(), 0.5),
        pct(lat, 0.95),
        kept as f64 / (10 * qs.len()) as f64
    );
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        eprintln!(
            "usage: two_stage_bench <docs.npy> <queries.npy> [k,L ...] [frame=pca|pole_pca|both]"
        );
        std::process::exit(2);
    }
    let docs = rows(&a[1]);
    let mut qs = rows(&a[2]);
    qs.truncate(300);
    let frames: Vec<PrefixFrame> = match a[3..]
        .iter()
        .find_map(|s| s.strip_prefix("frame="))
        .unwrap_or("pca")
    {
        "both" => vec![PrefixFrame::Pca, PrefixFrame::PolePca],
        f => vec![PrefixFrame::parse(f).unwrap_or_else(|| {
            eprintln!("unknown frame {f}");
            std::process::exit(2)
        })],
    };
    let pairs: Vec<&String> = a[3..].iter().filter(|s| !s.starts_with("frame=")).collect();
    let settings: Vec<(usize, usize)> = if !pairs.is_empty() {
        pairs
            .iter()
            .filter_map(|s| {
                let (k, l) = s.split_once(',')?;
                Some((k.parse().ok()?, l.parse().ok()?))
            })
            .collect()
    } else {
        vec![(32, 200), (64, 100), (64, 200), (64, 500), (128, 100)]
    };
    let dim = docs[0].len();
    println!("{} docs x {dim}, {} queries", docs.len(), qs.len());

    let t = Instant::now();
    let mut ix = TenantIndex::new(dim);
    for (i, v) in docs.iter().enumerate() {
        ix.insert(i as i64, v);
    }
    println!("insert + HNSW build: {:.1} s", t.elapsed().as_secs_f64());

    let exact: Vec<Vec<i64>> = qs
        .iter()
        .map(|q| ix.search_exact(q, 10).iter().map(|r| r.0).collect())
        .collect();
    run("exact", &qs, &exact, |q| ix.search_exact(q, 10));
    for ef in [64, 256] {
        run(&format!("hnsw ef={ef}"), &qs, &exact, |q| {
            ix.search_hnsw_ef(q, 10, ef)
        });
    }
    for &frame in &frames {
        for &(k, l) in &settings {
            let t = Instant::now();
            ix.enable_two_stage_with(k, l, frame);
            let fit = t.elapsed().as_secs_f64();
            let name = match frame {
                PrefixFrame::Pca => format!("two-stage {k},{l}"),
                f => format!("{} {k},{l}", f.name()),
            };
            run(&name, &qs, &exact, |q| ix.search_two_stage(q, 10));
            println!("{:<16} (fit + project {fit:.1} s)", "");
        }
    }
}
