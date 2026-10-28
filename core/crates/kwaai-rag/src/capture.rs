//! Capture check: what a dream cycle may mark as consolidated.
//!
//! A chunk used to be marked consolidated whenever an accepted completion had
//! read it. The 10% forgetting runs showed that mark is too weak to forget on:
//! withholding the marked chunks cut NIST's answer recall from 0.88 to about
//! 0.3, and the graph did not recover it. The check makes the mark mean what
//! forgetting assumes — the graph alone answers what the chunk says.
//!
//! Before a chunk is marked, the model writes up to [`MAX_PROBES`] short
//! question/answer pairs from it. Each question goes through graph-only
//! retrieval, the same path the graph-only eval uses, and a second call may
//! answer only from the cards that come back. The comparison with the
//! reference answer is made here, not by the model ([`answer_matches`]): an 8B
//! judge asked "is this supported?" accepts entity cards far too readily.
//! The chunk is marked when the share of probes answered reaches the
//! threshold ([`chunk_captured`]).

use serde::{Deserialize, Serialize};

/// Question/answer pairs written per chunk.
pub const MAX_PROBES: usize = 3;
/// Cards retrieved per probe question.
pub const CARDS_PER_PROBE: usize = 8;
/// Character cap on the cards one judge call sees, all probes together.
pub const MAX_CARD_CHARS: usize = 12_000;

/// Both check calls run at temperature 0, so a verdict does not depend on the draw.
pub const CHECK_TEMPERATURE: f32 = 0.0;

/// Judge calls per chunk before it is left without a verdict.
pub const JUDGE_ATTEMPTS: usize = 2;
/// Share of checked chunks whose check may fail before the cycle does.
pub const MAX_ERROR_SHARE: f32 = 0.1;

/// One thing a chunk tells a reader, as a question and its short answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub question: String,
    pub answer: String,
}

pub fn probe_prompt(chunk_text: &str) -> String {
    format!(
        "Read the passage and write up to {MAX_PROBES} questions that a reader could answer \
         only by having read it. Each question must be answerable from the passage alone, \
         and its answer must be short: a name, a date, a number or a phrase of at most \
         eight words, copied from the passage. Prefer the passage's specific facts \
         (who, what, when, where, how many) over its general theme. Each question must \
         stand on its own for someone who has not seen the passage: name the people, \
         places, organisations, documents or events it asks about, never \"the writer\", \
         \"the project\" or \"the report\". The answer must not be a word of the \
         question. If the passage \
         states no facts (a heading, a table of contents, a citation list), return an \
         empty list.\n\n\
         Passage:\n---\n{chunk_text}\n---\n\n\
         Return ONLY JSON, no markdown:\n\
         {{\"probes\":[{{\"question\":\"...\",\"answer\":\"...\"}}]}}"
    )
}

/// The JSON object in a model response: fences and surrounding prose dropped.
fn json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end > start).then(|| &raw[start..=end])
}

/// Probes from a [`probe_prompt`] response. `None` when the response is not
/// the requested JSON; an empty list is a valid answer (a chunk with no facts).
/// Pairs with an empty question or answer are dropped, and so are pairs whose
/// question already gives the answer ("What is the name of the project?" →
/// "Project"): any card would "answer" them. At most [`MAX_PROBES`].
pub fn parse_probes(raw: &str) -> Option<Vec<Probe>> {
    #[derive(Deserialize)]
    struct Payload {
        probes: Vec<Probe>,
    }
    let p: Payload = serde_json::from_str(json_object(raw)?).ok()?;
    Some(
        p.probes
            .into_iter()
            .filter(|p| !p.question.trim().is_empty() && !p.answer.trim().is_empty())
            .filter(|p| !gives_answer(&p.question, &p.answer))
            .take(MAX_PROBES)
            .collect(),
    )
}

/// The judge call: answer each probe question from the cards alone, or null.
/// The reference answers are not shown.
pub fn judge_prompt(probes: &[Probe], cards: &[String]) -> String {
    let questions = probes
        .iter()
        .enumerate()
        .map(|(i, p)| format!("{}. {}", i + 1, p.question))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Answer each question using ONLY the knowledge-graph cards below. If the cards do \
         not state the answer, answer null. Do not use outside knowledge and do not guess.\n\n\
         Cards:\n---\n{}\n---\n\n\
         Questions:\n{questions}\n\n\
         Return ONLY JSON, no markdown, with one entry per question in order:\n\
         {{\"answers\":[\"short answer or null\", ...]}}",
        cards.join("\n---\n")
    )
}

/// Answers from a [`judge_prompt`] response, one per probe. `None` unless the
/// response has exactly `n` entries, so a short reply cannot shift answers
/// onto the wrong questions.
pub fn parse_judge(raw: &str, n: usize) -> Option<Vec<Option<String>>> {
    #[derive(Deserialize)]
    struct Payload {
        answers: Vec<Option<serde_json::Value>>,
    }
    let p: Payload = serde_json::from_str(json_object(raw)?).ok()?;
    if p.answers.len() != n {
        return None;
    }
    Some(
        p.answers
            .into_iter()
            .map(|a| match a {
                Some(serde_json::Value::String(s)) => {
                    let t = s.trim();
                    let refused = t.is_empty()
                        || matches!(
                            t.to_lowercase().as_str(),
                            "null" | "none" | "unknown" | "not stated" | "n/a"
                        );
                    (!refused).then(|| t.to_string())
                }
                Some(serde_json::Value::Number(x)) => Some(x.to_string()),
                _ => None,
            })
            .collect(),
    )
}

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "was", "were", "are", "his", "her", "its",
    "their", "has", "had", "have", "not", "but", "which", "who", "whom", "into", "onto", "upon",
    "about", "after", "before", "also", "than", "then", "there", "they", "them", "she", "him",
    "our", "out", "all", "any", "can", "may", "per",
];

fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `candidate` gives the `reference` answer: every number in the
/// reference appears in the candidate, and at least half of its other content
/// words do. A reference with no content words (an answer like "Yes") must
/// appear whole.
pub fn answer_matches(reference: &str, candidate: &str) -> bool {
    let cand: std::collections::HashSet<String> = tokens(candidate).into_iter().collect();
    if cand.is_empty() {
        return false;
    }
    let reference = tokens(reference);
    let (numbers, words): (Vec<&String>, Vec<&String>) = reference
        .iter()
        .filter(|t| {
            t.chars().any(|c| c.is_ascii_digit())
                || (t.len() >= 3 && !STOPWORDS.contains(&t.as_str()))
        })
        .partition(|t| t.chars().any(|c| c.is_ascii_digit()));
    if numbers.is_empty() && words.is_empty() {
        return !reference.is_empty() && reference.iter().all(|t| cand.contains(t));
    }
    if !numbers.iter().all(|t| cand.contains(*t)) {
        return false;
    }
    let hit = words.iter().filter(|t| cand.contains(**t)).count();
    2 * hit >= words.len()
}

/// Whether every word of `answer` is already in `question`.
fn gives_answer(question: &str, answer: &str) -> bool {
    let q: std::collections::HashSet<String> = tokens(question).into_iter().collect();
    let a = tokens(answer);
    !a.is_empty() && a.iter().all(|t| q.contains(t))
}

/// Probes the graph answered, out of all of them.
pub fn answered(probes: &[Probe], answers: &[Option<String>]) -> usize {
    probes
        .iter()
        .zip(answers)
        .filter(|(p, a)| a.as_deref().is_some_and(|a| answer_matches(&p.answer, a)))
        .count()
}

/// A chunk is captured when the graph answers at least `threshold` of its
/// probes. A chunk with no probes states nothing to lose and counts as captured.
pub fn chunk_captured(probes: usize, answered: usize, threshold: f32) -> bool {
    probes == 0 || answered as f32 >= threshold * probes as f32 - 1e-6
}

/// Whether a cycle's capture errors are too many to be one-off failures.
///
/// A chunk the check could not settle stays unmarked and is checked again next
/// cycle, so an occasional error only delays its mark. An error on more than
/// [`MAX_ERROR_SHARE`] of the chunks points at something systematic — a peer
/// down, a prompt the model cannot follow — and fails the cycle.
pub fn errors_fail_cycle(errors: usize, chunks: usize) -> bool {
    errors as f32 > MAX_ERROR_SHARE * chunks as f32 + 1e-6
}

/// Cards for the judge: each probe's cards in retrieval order, each card once,
/// cut at [`MAX_CARD_CHARS`] on a card boundary.
pub fn judge_cards(per_probe: Vec<Vec<String>>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut chars = 0;
    for card in per_probe.into_iter().flatten() {
        if !seen.insert(card.clone()) {
            continue;
        }
        if chars + card.len() > MAX_CARD_CHARS {
            break;
        }
        chars += card.len();
        out.push(card);
    }
    out
}

/// Write a chunk's probes. `None` when the call failed or returned no usable JSON.
pub async fn generate_probes(chunk_text: &str, url: &str, model: &str) -> Option<Vec<Probe>> {
    let raw =
        crate::dream_tasks::call_llm_at(&probe_prompt(chunk_text), url, model, CHECK_TEMPERATURE)
            .await?;
    parse_probes(&raw)
}

/// Answer the probes from the cards. `None` when the call failed or the reply
/// did not have one answer per probe.
pub async fn judge(
    probes: &[Probe],
    cards: &[String],
    url: &str,
    model: &str,
) -> Option<Vec<Option<String>>> {
    let prompt = judge_prompt(probes, cards);
    for _ in 0..JUDGE_ATTEMPTS {
        let raw = crate::dream_tasks::call_llm_at(&prompt, url, model, CHECK_TEMPERATURE).await;
        if let Some(answers) = raw.and_then(|r| parse_judge(&r, probes.len())) {
            return Some(answers);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(q: &str, a: &str) -> Probe {
        Probe {
            question: q.into(),
            answer: a.into(),
        }
    }

    #[test]
    fn probes_parse_from_fenced_json_and_drop_empty_pairs() {
        let raw = "```json\n{\"probes\":[{\"question\":\"Who?\",\"answer\":\"Ada\"},\
                   {\"question\":\"\",\"answer\":\"x\"},{\"question\":\"When?\",\"answer\":\"1843\"},\
                   {\"question\":\"Where?\",\"answer\":\"London\"},{\"question\":\"Why?\",\"answer\":\"y\"}]}\n```";
        let p = parse_probes(raw).unwrap();
        assert_eq!(p.len(), MAX_PROBES);
        assert_eq!(p[0], probe("Who?", "Ada"));
        assert_eq!(p[1], probe("When?", "1843"));
    }

    /// Regression: two judge replies without a verdict among 63 chunks failed
    /// the whole NIST capture run at cycle 2, and one among Legal's failed it at
    /// cycle 1. A few unsettled chunks only stay unmarked; a cycle fails only when
    /// errors pass the tolerated share.
    #[test]
    fn a_few_capture_errors_do_not_fail_the_cycle() {
        assert!(!errors_fail_cycle(0, 0));
        assert!(!errors_fail_cycle(2, 63));
        assert!(!errors_fail_cycle(6, 63));
        assert!(errors_fail_cycle(7, 63));
        assert!(!errors_fail_cycle(1, 10));
        assert!(errors_fail_cycle(1, 9));
        assert!(errors_fail_cycle(1, 1));
    }

    #[test]
    fn a_probe_whose_question_gives_its_answer_is_dropped() {
        let raw = "{\"probes\":[{\"question\":\"What is the name of the project?\",\"answer\":\"Project\"},\
                   {\"question\":\"Which laboratory wrote the Franck Report?\",\"answer\":\"Metallurgical Laboratory\"}]}";
        assert_eq!(
            parse_probes(raw).unwrap(),
            vec![probe(
                "Which laboratory wrote the Franck Report?",
                "Metallurgical Laboratory"
            )]
        );
    }

    #[test]
    fn an_empty_probe_list_is_an_answer_but_prose_is_not() {
        assert_eq!(parse_probes("{\"probes\":[]}"), Some(vec![]));
        assert_eq!(parse_probes("I cannot find any facts."), None);
    }

    #[test]
    fn judge_answers_need_one_entry_per_probe() {
        assert_eq!(
            parse_judge("{\"answers\":[\"Ada Lovelace\", null, \"null\", 1843]}", 4),
            Some(vec![
                Some("Ada Lovelace".into()),
                None,
                None,
                Some("1843".into())
            ])
        );
        assert_eq!(parse_judge("{\"answers\":[\"Ada\"]}", 2), None);
    }

    #[test]
    fn a_matching_answer_needs_every_number_and_half_the_words() {
        assert!(answer_matches("Ada Lovelace", "It was Lady Ada Lovelace."));
        assert!(answer_matches("the Analytical Engine", "Babbage's engine"));
        assert!(answer_matches("in 1843", "She published the notes in 1843"));
        assert!(!answer_matches(
            "in 1843",
            "She published the notes in 1842"
        ));
        assert!(!answer_matches("12 members", "a committee of members"));
        assert!(!answer_matches("Charles Babbage", "Ada Lovelace"));
        assert!(!answer_matches("Ada Lovelace", ""));
    }

    #[test]
    fn an_answer_of_only_short_words_must_appear_whole() {
        assert!(answer_matches("Yes", "yes, it was"));
        assert!(!answer_matches("No", "yes"));
    }

    #[test]
    fn a_chunk_is_captured_only_at_the_threshold() {
        let probes = [
            probe("Who?", "Ada Lovelace"),
            probe("When?", "1843"),
            probe("Where?", "London"),
        ];
        let answers = [
            Some("Ada Lovelace".to_string()),
            Some("1843".to_string()),
            None,
        ];
        let n = answered(&probes, &answers);
        assert_eq!(n, 2);
        assert!(
            !chunk_captured(3, n, 1.0),
            "one unanswered probe keeps the chunk"
        );
        assert!(chunk_captured(3, n, 2.0 / 3.0));
        assert!(chunk_captured(0, 0, 1.0), "nothing stated, nothing to lose");
        assert!(!chunk_captured(3, 0, 0.5));
    }

    /// One-shot chat-completion endpoint replying with `content`, reporting
    /// `usage`; returns its URL and a handle yielding the request body.
    async fn serve_once(content: &str) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let body = serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": content } }],
            "usage": { "prompt_tokens": 100, "completion_tokens": 7, "total_tokens": 107 }
        })
        .to_string();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let n = socket.read(&mut buf).await.unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (url, handle)
    }

    #[tokio::test]
    async fn probes_are_written_at_temperature_zero_and_metered() {
        use std::sync::atomic::Ordering;
        let (url, request) =
            serve_once("{\"probes\":[{\"question\":\"Who wrote it?\",\"answer\":\"Ada\"}]}").await;
        let meter = std::sync::Arc::new(crate::dream_tasks::LlmMeter::default());
        let probes = crate::dream_tasks::LLM_METER
            .scope(
                meter.clone(),
                generate_probes("Ada wrote the notes.", &url, "m"),
            )
            .await;
        assert_eq!(probes, Some(vec![probe("Who wrote it?", "Ada")]));
        assert_eq!(meter.spent(), 107);
        assert_eq!(meter.calls.load(Ordering::Relaxed), 1);
        let sent = request.await.unwrap();
        assert!(sent.contains("\"temperature\":0.0"), "{sent}");
    }

    #[tokio::test]
    async fn the_judge_sees_the_cards_but_not_the_reference_answers() {
        let (url, request) = serve_once("{\"answers\":[\"Ada Lovelace\"]}").await;
        let probes = [probe("Who wrote the notes?", "Ada Lovelace")];
        let cards = ["[Ada Lovelace] wrote the notes on the Analytical Engine.".to_string()];
        let answers = judge(&probes, &cards, &url, "m").await.unwrap();
        assert_eq!(answered(&probes, &answers), 1);
        let sent = request.await.unwrap();
        assert!(sent.contains("Who wrote the notes?") && sent.contains("Analytical Engine"));
        assert!(
            !sent.contains("\"answer\""),
            "the reference answer must not reach the judge: {sent}"
        );
    }

    #[test]
    fn judge_cards_are_deduplicated_in_order_and_capped() {
        let a = "a".repeat(5_000);
        let b = "b".repeat(5_000);
        let c = "c".repeat(5_000);
        let cards = judge_cards(vec![vec![a.clone(), b.clone()], vec![b.clone(), c]]);
        assert_eq!(cards, vec![a, b], "the third card would pass the cap");
    }
}
