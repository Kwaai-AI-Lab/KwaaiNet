//! Two-stage prefix search (cargo feature `two-stage`).
//!
//! At build time a frame is fitted to the tenant's vectors (the corpus the
//! index searches): plain PCA ([`PrefixFrame::Pca`], the default) or the corpus
//! mean direction first and PCA of the remainder ([`PrefixFrame::PolePca`]). Each vector is stored a second time as its first `k`
//! coordinates in that frame, re-normalised. A query is scored against those
//! short rows to keep a shortlist of `shortlist` documents, which are then
//! re-ranked by the full cosine.
//!
//! On six BEIR datasets with three embedding models, `k = 64` and a 200-document
//! shortlist kept 99.5% of full-vector nDCG@10 on average (worst 97.3%) for
//! about 12% of a full scan's multiply-adds (`kwaai-attitude`'s
//! `retrieval-bench`; PX `polar_nn/embeddings/results/beir/two_stage_results.html`).
//!
//! The rotation is never wrong, only more or less efficient: vectors added
//! after the fit are projected with the existing frame, and deletes remove
//! their row. Refit with [`crate::TenantIndex::enable_two_stage`] after the
//! corpus has changed a lot.

use std::collections::HashMap;

use kwaai_attitude::Frame;

/// Which frame the prefix coordinates are taken in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrefixFrame {
    /// Principal components of the corpus, by variance (`Frame::pca`).
    #[default]
    Pca,
    /// Corpus mean direction first, then PCA of the remainder (`Frame::pole_pca`).
    PolePca,
}

impl PrefixFrame {
    /// Parse `pca` or `pole_pca` (also `pole+pca`, `pole-pca`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pca" => Some(PrefixFrame::Pca),
            "pole_pca" | "pole+pca" | "pole-pca" => Some(PrefixFrame::PolePca),
            _ => None,
        }
    }

    /// Short name (`pca`, `pole_pca`).
    pub fn name(self) -> &'static str {
        match self {
            PrefixFrame::Pca => "pca",
            PrefixFrame::PolePca => "pole_pca",
        }
    }
}

/// Documents used to fit the frame at most (evenly spaced over sorted ids).
pub const MAX_FIT_DOCS: usize = 20_000;

/// Prefix rows plus the frame's leading axes for one tenant.
pub struct TwoStage {
    /// Prefix length (coordinates kept per vector).
    pub k: usize,
    /// Shortlist length re-ranked by the full cosine.
    pub shortlist: usize,
    dim: usize,
    /// `k x dim`, row-major: the frame's leading axes.
    axes: Vec<f32>,
    /// Row `r` of `prefix` belongs to `ids[r]`.
    ids: Vec<i64>,
    row_of: HashMap<i64, usize>,
    /// `ids.len() x k`, row-major, each row unit length (or zero).
    prefix: Vec<f32>,
    /// Vectors the frame was fitted on.
    pub n_fit: usize,
    /// Frame the prefix coordinates are taken in.
    pub frame: PrefixFrame,
}

impl TwoStage {
    /// Fit a PCA frame on `vecs` and project every vector.
    pub fn build(vecs: &HashMap<i64, Vec<f32>>, dim: usize, k: usize, shortlist: usize) -> Self {
        Self::build_with(vecs, dim, k, shortlist, PrefixFrame::Pca)
    }

    /// Fit the given frame on `vecs` and project every vector.
    pub fn build_with(
        vecs: &HashMap<i64, Vec<f32>>,
        dim: usize,
        k: usize,
        shortlist: usize,
        frame: PrefixFrame,
    ) -> Self {
        let k = k.clamp(1, dim.max(1));
        let mut ids: Vec<i64> = vecs.keys().copied().collect();
        ids.sort_unstable();
        let m = MAX_FIT_DOCS.min(ids.len());
        let fit: Vec<&[f32]> = (0..m)
            .map(|i| vecs[&ids[i * ids.len() / m]].as_slice())
            .collect();
        let axes = if fit.is_empty() {
            // no data: identity prefix
            (0..k)
                .flat_map(|i| (0..dim).map(move |j| if i == j { 1.0 } else { 0.0 }))
                .collect()
        } else {
            match frame {
                PrefixFrame::Pca => Frame::pca_from_rows(&fit),
                PrefixFrame::PolePca => Frame::pole_pca_from_rows(&fit),
            }
            .leading_axes_f32(k)
        };
        let mut ts = TwoStage {
            k,
            shortlist: shortlist.max(1),
            dim,
            axes,
            ids: Vec::with_capacity(ids.len()),
            row_of: HashMap::with_capacity(ids.len()),
            prefix: Vec::with_capacity(ids.len() * k),
            n_fit: m,
            frame,
        };
        for id in ids {
            ts.upsert(id, &vecs[&id]);
        }
        ts
    }

    /// First `k` frame coordinates of `v`, unit length (zero if `v` projects to zero).
    fn project(&self, v: &[f32]) -> Vec<f32> {
        let mut p: Vec<f32> = (0..self.k)
            .map(|i| {
                let a = &self.axes[i * self.dim..(i + 1) * self.dim];
                a.iter().zip(v).map(|(x, y)| x * y).sum()
            })
            .collect();
        let n = p.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 0.0 {
            p.iter_mut().for_each(|x| *x /= n);
        }
        p
    }

    /// Add or replace a document's prefix row.
    pub fn upsert(&mut self, id: i64, v: &[f32]) {
        if v.len() != self.dim {
            return;
        }
        let p = self.project(v);
        if let Some(&r) = self.row_of.get(&id) {
            self.prefix[r * self.k..(r + 1) * self.k].copy_from_slice(&p);
        } else {
            self.row_of.insert(id, self.ids.len());
            self.ids.push(id);
            self.prefix.extend_from_slice(&p);
        }
    }

    /// Remove a document's prefix row (swap-remove).
    pub fn remove(&mut self, id: i64) {
        let Some(r) = self.row_of.remove(&id) else {
            return;
        };
        let last = self.ids.len() - 1;
        if r != last {
            let moved = self.ids[last];
            self.ids[r] = moved;
            self.row_of.insert(moved, r);
            let (head, tail) = self.prefix.split_at_mut(last * self.k);
            head[r * self.k..(r + 1) * self.k].copy_from_slice(&tail[..self.k]);
        }
        self.ids.pop();
        self.prefix.truncate(last * self.k);
    }

    /// Number of prefix rows.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// True if there are no prefix rows.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The `shortlist` best ids by prefix cosine, best first (ties: lower id).
    pub fn shortlist_ids(&self, query: &[f32]) -> Vec<i64> {
        let q = self.project(query);
        let mut scored: Vec<(f32, i64)> = self
            .prefix
            .chunks_exact(self.k)
            .zip(&self.ids)
            .map(|(row, &id)| (row.iter().zip(&q).map(|(a, b)| a * b).sum(), id))
            .collect();
        let cmp = |a: &(f32, i64), b: &(f32, i64)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        let l = self.shortlist.min(scored.len());
        if l > 0 && l < scored.len() {
            scored.select_nth_unstable_by(l - 1, cmp);
            scored.truncate(l);
        }
        scored.sort_unstable_by(cmp);
        scored.into_iter().map(|(_, id)| id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::PrefixFrame;
    use crate::TenantIndex;

    /// Deterministic clustered unit vectors with a decaying spectrum.
    fn corpus(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut s = seed.max(1);
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s as f64 / u64::MAX as f64) as f32 * 2.0 - 1.0
        };
        let centres: Vec<Vec<f32>> = (0..20)
            .map(|_| (0..dim).map(|_| next()).collect())
            .collect();
        (0..n)
            .map(|i| {
                let c = &centres[i % centres.len()];
                // noise variance decays across coordinates, as an embedding's spectrum does
                let v: Vec<f32> = c
                    .iter()
                    .enumerate()
                    .map(|(j, &x)| x + 0.8 * next() / (1.0 + j as f32 / 4.0))
                    .collect();
                let nv = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                v.into_iter().map(|x| x / nv).collect()
            })
            .collect()
    }

    fn index(vecs: &[Vec<f32>]) -> TenantIndex {
        let mut ix = TenantIndex::new(vecs[0].len());
        for (i, v) in vecs.iter().enumerate() {
            ix.insert(i as i64 * 7 + 3, v);
        }
        ix
    }

    #[test]
    fn shortlist_of_everything_equals_exact_search() {
        let vecs = corpus(600, 32, 11);
        let mut ix = index(&vecs);
        ix.enable_two_stage(8, 600);
        for q in corpus(10, 32, 99) {
            let a: Vec<i64> = ix.search_two_stage(&q, 10).iter().map(|r| r.0).collect();
            let b: Vec<i64> = ix.search_exact(&q, 10).iter().map(|r| r.0).collect();
            assert_eq!(a, b);
        }
    }

    #[test]
    fn scores_are_full_cosines() {
        let vecs = corpus(300, 16, 5);
        let mut ix = index(&vecs);
        ix.enable_two_stage(4, 50);
        let q = &vecs[17];
        let r = ix.search_two_stage(q, 3);
        assert_eq!(r[0].0, 17 * 7 + 3, "a stored vector finds itself");
        assert!((r[0].1 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn inserts_and_deletes_after_the_fit_are_tracked() {
        let vecs = corpus(400, 16, 7);
        let mut ix = index(&vecs[..300]);
        ix.enable_two_stage(6, 400);
        for (i, v) in vecs.iter().enumerate().skip(300) {
            ix.insert(i as i64 * 7 + 3, v);
        }
        for i in 0..50 {
            assert!(ix.tombstone(i * 7 + 3));
        }
        let ts = ix.two_stage.as_ref().unwrap();
        assert_eq!(ts.len(), ix.live_count());
        // with a shortlist covering everything, results still equal exact search
        for q in corpus(5, 16, 123) {
            let a: Vec<i64> = ix.search_two_stage(&q, 10).iter().map(|r| r.0).collect();
            let b: Vec<i64> = ix.search_exact(&q, 10).iter().map(|r| r.0).collect();
            assert_eq!(a, b);
        }
        // a deleted vector is never returned
        let gone = ix.search_two_stage(&vecs[0], 10);
        assert!(gone.iter().all(|r| r.0 != 3));
    }

    #[test]
    fn large_corpus_dispatches_to_two_stage() {
        let vecs = corpus(3000, 64, 3);
        let mut ix = index(&vecs);
        ix.enable_two_stage(16, 200);
        let qs = corpus(20, 64, 77);
        let mut kept = 0;
        for q in &qs {
            // above the brute-force threshold, search() is the two-stage search
            assert_eq!(ix.search(q, 10), ix.search_two_stage(q, 10));
            let exact: Vec<i64> = ix.search_exact(q, 10).iter().map(|r| r.0).collect();
            kept += ix
                .search(q, 10)
                .iter()
                .filter(|r| exact.contains(&r.0))
                .count();
        }
        // synthetic data is only a sanity floor; real recall is measured on BEIR
        let recall = kept as f64 / (10 * qs.len()) as f64;
        assert!(recall > 0.8, "recall@10 vs exact = {recall}");
        ix.disable_two_stage();
        assert_eq!(ix.search(&qs[0], 10), ix.search_hnsw(&qs[0], 10));
    }

    #[test]
    fn pole_pca_shortlist_of_everything_equals_exact_search() {
        let vecs = corpus(600, 32, 11);
        let mut ix = index(&vecs);
        ix.enable_two_stage_with(8, 600, PrefixFrame::PolePca);
        assert_eq!(ix.two_stage.as_ref().unwrap().frame, PrefixFrame::PolePca);
        for q in corpus(10, 32, 99) {
            let a: Vec<i64> = ix.search_two_stage(&q, 10).iter().map(|r| r.0).collect();
            let b: Vec<i64> = ix.search_exact(&q, 10).iter().map(|r| r.0).collect();
            assert_eq!(a, b);
        }
    }

    #[test]
    fn default_frame_is_pca() {
        let vecs = corpus(200, 16, 4);
        let mut ix = index(&vecs);
        ix.enable_two_stage(4, 50);
        assert_eq!(ix.two_stage.as_ref().unwrap().frame, PrefixFrame::Pca);
        assert_eq!(PrefixFrame::default(), PrefixFrame::Pca);
        assert_eq!(PrefixFrame::parse("pole_pca"), Some(PrefixFrame::PolePca));
        assert_eq!(PrefixFrame::parse("pca"), Some(PrefixFrame::Pca));
        assert_eq!(PrefixFrame::parse("nope"), None);
    }

    #[test]
    fn pole_pca_large_corpus_recall_floor() {
        let vecs = corpus(3000, 64, 3);
        let mut ix = index(&vecs);
        ix.enable_two_stage_with(16, 200, PrefixFrame::PolePca);
        let qs = corpus(20, 64, 77);
        let mut kept = 0;
        for q in &qs {
            let exact: Vec<i64> = ix.search_exact(q, 10).iter().map(|r| r.0).collect();
            kept += ix
                .search_two_stage(q, 10)
                .iter()
                .filter(|r| exact.contains(&r.0))
                .count();
        }
        let recall = kept as f64 / (10 * qs.len()) as f64;
        assert!(recall > 0.8, "recall@10 vs exact = {recall}");
    }

    #[test]
    fn upsert_replaces_a_row() {
        let vecs = corpus(100, 8, 9);
        let mut ix = index(&vecs);
        ix.enable_two_stage(4, 100);
        ix.insert(3, &vecs[50]); // id 3 now holds vector 50
        let ts = ix.two_stage.as_ref().unwrap();
        assert_eq!(ts.len(), 100);
        let r = ix.search_two_stage(&vecs[50], 2);
        assert!(r.iter().any(|x| x.0 == 3));
    }
}
