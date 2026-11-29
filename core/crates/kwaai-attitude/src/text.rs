//! Lightweight TF-IDF for two jobs: proxy relevance labels (chunks most similar
//! to a question's expected answer) and meridian labels (terms over-represented
//! at each end of a discovered axis). Deterministic and dependency-free; close
//! to, not identical with, scikit-learn's `TfidfVectorizer` used by the prototype.

use std::collections::{BTreeMap, HashMap};

/// A compact English stopword list.
const STOP: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "either",
    "else",
    "etc",
    "even",
    "ever",
    "every",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "however",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "may",
    "me",
    "might",
    "more",
    "most",
    "much",
    "must",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "one",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "per",
    "same",
    "shall",
    "she",
    "should",
    "since",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "though",
    "through",
    "thus",
    "to",
    "too",
    "two",
    "under",
    "until",
    "up",
    "upon",
    "us",
    "very",
    "via",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "whether",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "within",
    "without",
    "would",
    "yet",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

/// Lowercase alphanumeric tokens of length ≥ 2, stopwords removed.
pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(str::to_lowercase)
        .filter(|t| !STOP.contains(&t.as_str()))
        .collect()
}

/// Sparse L2-normalized TF-IDF vectors (`term id → weight`).
pub type Sparse = BTreeMap<usize, f64>;

pub struct Tfidf {
    pub vocab: HashMap<String, usize>,
    pub terms: Vec<String>,
    idf: Vec<f64>,
    sublinear: bool,
}

impl Tfidf {
    /// Fit on documents; keep terms appearing in at least `min_df` documents.
    /// `keep` filters terms (e.g. alphabetic-only for labels).
    pub fn fit(docs: &[String], min_df: usize, sublinear: bool, keep: fn(&str) -> bool) -> Tfidf {
        let mut df: BTreeMap<String, usize> = BTreeMap::new();
        for d in docs {
            let mut seen: Vec<String> = tokenize(d).into_iter().filter(|t| keep(t)).collect();
            seen.sort();
            seen.dedup();
            for t in seen {
                *df.entry(t).or_default() += 1;
            }
        }
        let n = docs.len() as f64;
        let mut vocab = HashMap::new();
        let mut terms = vec![];
        let mut idf = vec![];
        for (t, c) in df {
            if c >= min_df {
                vocab.insert(t.clone(), terms.len());
                terms.push(t);
                idf.push(((1.0 + n) / (1.0 + c as f64)).ln() + 1.0);
            }
        }
        Tfidf {
            vocab,
            terms,
            idf,
            sublinear,
        }
    }

    pub fn transform(&self, text: &str) -> Sparse {
        let mut tf: BTreeMap<usize, f64> = BTreeMap::new();
        for t in tokenize(text) {
            if let Some(&id) = self.vocab.get(&t) {
                *tf.entry(id).or_default() += 1.0;
            }
        }
        let mut v: Sparse = tf
            .into_iter()
            .map(|(id, c)| {
                (
                    id,
                    if self.sublinear { 1.0 + c.ln() } else { c } * self.idf[id],
                )
            })
            .collect();
        let nrm = v.values().map(|w| w * w).sum::<f64>().sqrt();
        if nrm > 0.0 {
            v.values_mut().for_each(|w| *w /= nrm);
        }
        v
    }
}

pub fn sparse_dot(a: &Sparse, b: &Sparse) -> f64 {
    let (small, big) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    small
        .iter()
        .filter_map(|(k, v)| big.get(k).map(|w| v * w))
        .sum()
}

fn any_term(_: &str) -> bool {
    true
}

fn alpha_term(t: &str) -> bool {
    t.chars().next().is_some_and(char::is_alphabetic) && t.chars().count() >= 3
}

/// For each query text: the `k` chunks most similar by TF-IDF cosine (empty if none overlap).
pub fn proxy_labels(chunks: &[String], queries: &[String], k: usize) -> Vec<Vec<usize>> {
    let tf = Tfidf::fit(chunks, 1, true, any_term);
    let docs: Vec<Sparse> = chunks.iter().map(|c| tf.transform(c)).collect();
    queries
        .iter()
        .map(|q| {
            let qv = tf.transform(q);
            let mut s: Vec<(usize, f64)> = docs
                .iter()
                .enumerate()
                .map(|(i, d)| (i, sparse_dot(&qv, d)))
                .collect();
            s.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            });
            if s.first().is_none_or(|x| x.1 <= 0.0) {
                vec![]
            } else {
                s.iter().take(k).map(|x| x.0).collect()
            }
        })
        .collect()
}

/// Terms over-represented among the documents at each end of an axis:
/// mean TF-IDF of the `n_ext` lowest / highest documents minus the corpus mean.
pub fn axis_labels(
    chunks: &[String],
    values: &[f64],
    n_ext: usize,
    n_terms: usize,
) -> (Vec<String>, Vec<String>) {
    axis_labels_many(
        chunks,
        std::slice::from_ref(&values.to_vec()),
        n_ext,
        n_terms,
    )
    .pop()
    .unwrap()
}

/// [`axis_labels`] for several axes over the same documents, fitting TF-IDF once.
pub fn axis_labels_many(
    chunks: &[String],
    axes: &[Vec<f64>],
    n_ext: usize,
    n_terms: usize,
) -> Vec<(Vec<String>, Vec<String>)> {
    let tf = Tfidf::fit(chunks, 3, false, alpha_term);
    let docs: Vec<Sparse> = chunks.iter().map(|c| tf.transform(c)).collect();
    let mut overall = vec![0.0; tf.terms.len()];
    for d in &docs {
        for (k, w) in d {
            overall[*k] += w / docs.len() as f64;
        }
    }
    let end = |idx: &[usize]| -> Vec<String> {
        let mut m = vec![0.0; tf.terms.len()];
        for &i in idx {
            for (k, w) in &docs[i] {
                m[*k] += w / idx.len() as f64;
            }
        }
        let mut s: Vec<(usize, f64)> = m
            .iter()
            .zip(&overall)
            .map(|(a, b)| a - b)
            .enumerate()
            .collect();
        s.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        s.iter()
            .take(n_terms)
            .map(|(k, _)| tf.terms[*k].clone())
            .collect()
    };
    axes.iter()
        .map(|values| {
            let mut order: Vec<usize> = (0..values.len()).collect();
            order.sort_by(|&a, &b| {
                values[a]
                    .partial_cmp(&values[b])
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.cmp(&b))
            });
            let n_ext = n_ext.min(order.len() / 2).max(1);
            (end(&order[..n_ext]), end(&order[order.len() - n_ext..]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_find_the_obvious_chunk() {
        let chunks: Vec<String> = [
            "the whale swam in the deep ocean",
            "python functions take keyword arguments",
            "the supreme court ruled on the statute",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let labels = proxy_labels(&chunks, &["court statute ruling".into(), "zzz".into()], 1);
        assert_eq!(labels, vec![vec![2], vec![]]);
    }

    #[test]
    fn axis_labels_split_ends() {
        let mut chunks = vec![];
        let mut vals = vec![];
        for i in 0..20 {
            chunks.push(
                if i < 10 {
                    "ocean whale ship harpoon"
                } else {
                    "court statute judge ruling"
                }
                .to_string(),
            );
            vals.push(i as f64);
        }
        let (neg, pos) = axis_labels(&chunks, &vals, 5, 2);
        assert!(neg
            .iter()
            .all(|t| ["ocean", "whale", "ship", "harpoon"].contains(&t.as_str())));
        assert!(pos
            .iter()
            .all(|t| ["court", "statute", "judge", "ruling"].contains(&t.as_str())));
    }
}
