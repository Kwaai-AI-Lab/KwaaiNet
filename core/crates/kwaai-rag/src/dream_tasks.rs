//! Task-specific entity enrichment for Dream RAG.
//!
//! Each task targets a schema.org type and mines the entity's full evidence
//! (all chunk IDs stored in EntityNode.evidence) to extract type-appropriate
//! metadata via LLM, writing back richer descriptions and relations.
//!
//! All tasks share the EntityCompletion output so they slot directly into the
//! existing write-back path in dream.rs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Deserialize;

use crate::dream::EntityCompletion;
use crate::graph::{FieldValue, RELATION_TYPES};

// ── Dream compute ─────────────────────────────────────────────────────────────

/// Output cap on every dream completion call.
pub const DREAM_MAX_TOKENS: u64 = 700;

/// Tokens the dream LLM processed, prompt and generated: the unit a cycle's
/// compute is measured and budgeted in. For a dense model both cost about
/// 2 × parameters FLOPs per token, so their sum is a fair compute proxy, and
/// unlike wall-clock it does not depend on which machine served the call.
#[derive(Debug, Default)]
pub struct LlmMeter {
    pub prompt_tokens: AtomicU64,
    pub completion_tokens: AtomicU64,
    /// Calls that returned a body, parseable or not: the compute was spent.
    pub calls: AtomicU64,
    /// Calls whose response carried no `usage`; counted at their estimate.
    pub calls_without_usage: AtomicU64,
}

impl LlmMeter {
    pub fn spent(&self) -> u64 {
        self.prompt_tokens.load(Ordering::Relaxed) + self.completion_tokens.load(Ordering::Relaxed)
    }

    fn record(&self, response: &serde_json::Value, prompt: &str) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let usage = &response["usage"];
        match (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) {
            (Some(p), Some(c)) => {
                self.prompt_tokens.fetch_add(p, Ordering::Relaxed);
                self.completion_tokens.fetch_add(c, Ordering::Relaxed);
            }
            // Without usage the budget would never bind: count the call at its
            // ceiling and say so in the report.
            _ => {
                self.calls_without_usage.fetch_add(1, Ordering::Relaxed);
                self.prompt_tokens
                    .fetch_add(estimate_prompt_tokens(prompt.len()), Ordering::Relaxed);
                self.completion_tokens
                    .fetch_add(DREAM_MAX_TOKENS, Ordering::Relaxed);
            }
        }
    }
}

/// About four characters per token for English prose under Llama 3's tokenizer.
pub fn estimate_prompt_tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

tokio::task_local! {
    /// The meter of the dream cycle a completion task belongs to.
    pub static LLM_METER: Arc<LlmMeter>;
}

/// Add a completion response's token usage to the current cycle's meter, if
/// the call runs inside one (outside a dream cycle it is not metered).
pub(crate) fn meter_usage(response: &serde_json::Value, prompt: &str) {
    let _ = LLM_METER.try_with(|m| m.record(response, prompt));
}

// ── Task dispatch ─────────────────────────────────────────────────────────────

/// Which dream task to run for an entity, selected by schema.org type.
#[derive(Debug, Clone, PartialEq)]
pub enum DreamTaskKind {
    Biography,    // schema:Person
    Geography,    // schema:Place
    OrgProfile,   // schema:Organization
    EventProfile, // schema:Event
    ConceptDef,   // schema:DefinedTerm — historical/social concepts
    WorkProfile,  // schema:CreativeWork / schema:Product — books, films, objects
    General,      // Unknown / Thing — falls back to general completion
    /// Cross-cutting: selected by relation count (>=1), not schema type. Map-reduce
    /// summarizes every chunk associated with the entity, rather than incrementally
    /// improving the existing description from a capped evidence sample.
    FullSummary,
}

pub fn task_for_schema_type(schema_type: Option<&str>) -> DreamTaskKind {
    match schema_type {
        Some("schema:Person") => DreamTaskKind::Biography,
        Some("schema:Place") => DreamTaskKind::Geography,
        Some("schema:Organization") => DreamTaskKind::OrgProfile,
        Some("schema:Event") => DreamTaskKind::EventProfile,
        Some("schema:DefinedTerm") => DreamTaskKind::ConceptDef,
        Some("schema:CreativeWork") | Some("schema:Product") => DreamTaskKind::WorkProfile,
        _ => DreamTaskKind::General,
    }
}

/// Build a prompt rule string that instructs the LLM not to use source document
/// titles as the target of spatial/employment relations. Returns an empty string
/// when no titles are stored (making the call a no-op in the prompt).
pub fn doc_exclusion_rule(document_titles: &[String]) -> String {
    if document_titles.is_empty() {
        return String::new();
    }
    let titles = document_titles
        .iter()
        .map(|t| format!("\"{}\"", t))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SOURCE DOCUMENT TITLES: {titles} — these are the titles of the works being analysed. \
         They are CreativeWork entities. Do NOT use them as the target of located_in, works_at, \
         part_of, or contains relations. When describing where events took place, use the actual \
         place name, not the title of the work it appears in."
    )
}

/// Dispatch to the right task. General delegates to dream::complete_entity.
#[allow(clippy::too_many_arguments)]
pub async fn run_task(
    kind: DreamTaskKind,
    eid: i64,
    name: &str,
    entity_type: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    mention_count: u32,
    chunk_count: usize,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    match kind {
        DreamTaskKind::Biography => {
            run_biography_task(
                eid,
                name,
                current_description,
                evidence_text,
                url,
                model,
                mention_count,
                chunk_count,
                document_titles,
                evidence_chunks,
                no_relations,
            )
            .await
        }
        DreamTaskKind::Geography => {
            run_geography_task(
                eid,
                name,
                current_description,
                evidence_text,
                url,
                model,
                document_titles,
                evidence_chunks,
                no_relations,
            )
            .await
        }
        DreamTaskKind::OrgProfile => {
            run_org_task(
                eid,
                name,
                current_description,
                evidence_text,
                url,
                model,
                mention_count,
                chunk_count,
                document_titles,
                evidence_chunks,
                no_relations,
            )
            .await
        }
        DreamTaskKind::EventProfile => {
            run_event_task(
                eid,
                name,
                current_description,
                evidence_text,
                url,
                model,
                document_titles,
                evidence_chunks,
                no_relations,
            )
            .await
        }
        DreamTaskKind::ConceptDef => {
            run_concept_task(
                eid,
                name,
                current_description,
                evidence_text,
                url,
                model,
                document_titles,
                evidence_chunks,
                no_relations,
            )
            .await
        }
        DreamTaskKind::WorkProfile => {
            run_work_task(
                eid,
                name,
                current_description,
                evidence_text,
                url,
                model,
                document_titles,
                evidence_chunks,
                no_relations,
            )
            .await
        }
        DreamTaskKind::General => {
            crate::dream::complete_entity(
                eid,
                name,
                entity_type,
                current_description,
                evidence_text,
                url,
                model,
                no_relations,
            )
            .await
        }
        DreamTaskKind::FullSummary => {
            // Not actually dispatched through here — this task needs individual
            // chunk texts (for map-reduce batching), not one joined evidence_text
            // string, so dream.rs calls run_full_summary_task directly for items
            // selected in relation-summary mode. Defensive no-op if ever reached
            // via this path instead.
            empty(eid)
        }
    }
}

// ── Evidence trimming ─────────────────────────────────────────────────────────

/// Cap evidence at ~8 000 chars (~2 000 tokens), breaking at a sentence boundary.
pub fn trim_evidence(text: &str) -> &str {
    const LIMIT: usize = 8_000;
    if text.len() <= LIMIT {
        return text;
    }
    let mut limit = LIMIT;
    while !text.is_char_boundary(limit) {
        limit -= 1;
    }
    text[..limit]
        .rfind(". ")
        .map(|p| &text[..p + 2])
        .unwrap_or(&text[..limit])
}

// ── Shared LLM helpers ────────────────────────────────────────────────────────

/// Read an explicit JSON `null` as the type's default.
///
/// `#[serde(default)]` covers a missing field, not a `null` one, and the model
/// writes `"target": null` often enough to matter: the whole completion was
/// rejected, and once a cycle's work had shrunk to that one entity the cycle
/// failed (forgetting experiment, Manhattan_v3 and D6 at 1%, 2026-10-20).
/// The empty value then meets the same filters an empty string always has.
pub(crate) fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct TaskPayload {
    /// Legacy prose description returned by General task and fallback paths.
    #[serde(default, deserialize_with = "null_as_default")]
    description: String,
    /// Structured fields returned by Biography/Geography/OrgProfile tasks.
    /// A number or boolean reads as its text (`"birthYear": 1945`); a `null`
    /// value is dropped like an empty one.
    #[serde(default, deserialize_with = "crate::graph::field_values_as_text")]
    fields: HashMap<String, String>,
    #[serde(default, deserialize_with = "null_as_default")]
    relations: Vec<TaskRelation>,
}

#[derive(Debug, Deserialize)]
struct TaskRelation {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "crate::graph::text_or_default"
    )]
    relation_type: String,
    #[serde(default, deserialize_with = "crate::graph::text_or_default")]
    target: String,
}

async fn call_llm(prompt: &str, url: &str, model: &str) -> Option<String> {
    call_llm_at(prompt, url, model, 0.25).await
}

/// `call_llm` at a chosen temperature, metered the same way.
pub(crate) async fn call_llm_at(
    prompt: &str,
    url: &str,
    model: &str,
    temperature: f32,
) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()?;

    let full_url = format!("{}/v1/chat/completions", url.trim_end_matches('/'));
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": temperature,
        "max_tokens": DREAM_MAX_TOKENS,
    });

    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        client.post(&full_url).json(&body).send(),
    )
    .await
    .ok()?
    .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let v: serde_json::Value =
        tokio::time::timeout(std::time::Duration::from_secs(120), resp.json())
            .await
            .ok()?
            .ok()?;
    meter_usage(&v, prompt);

    Some(
        v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("{}")
            .to_string(),
    )
}

/// Quick summary score matching scorer.rs tiers (no import needed).
pub fn summary_tier(desc: &str) -> u8 {
    if desc.is_empty() {
        0
    } else if desc.len() < 50 {
        1
    } else if desc.len() < 150 {
        2
    } else {
        let sentences = desc
            .chars()
            .filter(|c| matches!(c, '.' | '?' | '!'))
            .count();
        if sentences >= 2 {
            4 // 1.0
        } else {
            3 // 0.8
        }
    }
}

/// Parse an LLM task response into an `EntityCompletion`.
/// `evidence_chunks` are the entity's evidence chunk IDs — attached to every
/// new field value so provenance is tracked from the dream cycle.
fn parse_result(
    raw: &str,
    eid: i64,
    current_desc: &str,
    evidence_chunks: &[i64],
) -> EntityCompletion {
    parse_result_with(raw, eid, current_desc, evidence_chunks, &|r: &str| {
        RELATION_TYPES.contains(&r).then(|| r.to_string())
    })
}

/// `parse_result` with the relation vocabulary as a parameter: `accept` maps a
/// predicate the model wrote to the canonical one to store, or `None` to drop it.
fn parse_result_with(
    raw: &str,
    eid: i64,
    current_desc: &str,
    evidence_chunks: &[i64],
    accept: &dyn Fn(&str) -> Option<String>,
) -> EntityCompletion {
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let payload: TaskPayload = match serde_json::from_str(cleaned) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(entity = %eid, error = %e, "dream task: parsing completion");
            return EntityCompletion {
                entity_id: eid,
                failure: Some(format!("parse: {e}")),
                schema_type: None,
                description: None,
                relations: vec![],
                force_description: false,
                fields: HashMap::new(),
            };
        }
    };

    // Convert string fields to FieldValues, seeding with all evidence chunks.
    let fields: HashMap<String, FieldValue> = payload
        .fields
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| {
            let mut fv = FieldValue::new(v, *evidence_chunks.first().unwrap_or(&0));
            for &cid in evidence_chunks.iter().skip(1) {
                fv.add_evidence(cid);
            }
            (k, fv)
        })
        .collect();

    // Keep legacy prose description for fallback / General task path.
    let description = if !payload.description.is_empty() {
        let new_tier = summary_tier(&payload.description);
        let old_tier = summary_tier(current_desc);
        if new_tier > old_tier
            || (new_tier == old_tier && payload.description.len() > current_desc.len() + 20)
        {
            Some(payload.description)
        } else {
            None
        }
    } else {
        None
    };

    let relations: Vec<(String, String)> = payload
        .relations
        .into_iter()
        .filter(|r| !r.target.is_empty() && !r.relation_type.is_empty())
        .filter_map(|r| accept(&r.relation_type).map(|t| (t, r.target)))
        .collect();

    EntityCompletion {
        entity_id: eid,
        failure: None,
        schema_type: None,
        description,
        relations,
        force_description: false,
        fields,
    }
}

/// A completion that carries nothing *because the LLM call failed*.
///
/// `call_llm` collapses every error — connect, timeout, non-2xx, decode — into
/// `None` via `.ok()?`, and the call sites turned that into a plain no-op. The
/// destructive phase then ran as though the graph needed no work. Flagging the
/// failure lets the guard in `dream.rs` tell a dead endpoint from a finished
/// graph.
fn empty_failed(eid: i64) -> EntityCompletion {
    tracing::warn!(entity = %eid, "dream task: llm call returned nothing");
    EntityCompletion {
        failure: Some("llm call returned nothing".to_string()),
        ..empty(eid)
    }
}

/// A completion that carries nothing. Used where the task legitimately has no
/// improvement to offer, so `failure` stays `None` — a genuine no-op must not
/// be counted as an endpoint failure by the destructive-phase guard.
fn empty(eid: i64) -> EntityCompletion {
    EntityCompletion {
        entity_id: eid,
        failure: None,
        schema_type: None,
        description: None,
        relations: vec![],
        force_description: false,
        fields: HashMap::new(),
    }
}

// ── Full-chunk map-reduce summarization ───────────────────────────────────────

/// Batch size (characters) per map-step summarization call — keeps each batch
/// comfortably within a small model's context window alongside prompt overhead.
const SUMMARY_BATCH_CHARS: usize = 6_000;

/// Defensive check for synthesis output that ignores the "reply NONE" instruction
/// and instead writes a meta-commentary sentence stating that no information is
/// available — smaller local models don't always follow an exact-sentinel
/// instruction reliably. A real description essentially never legitimately
/// contains these phrases about its own subject, so treating them as "no answer"
/// is safe.
fn looks_like_no_info(s: &str) -> bool {
    let lower = s.to_lowercase();
    const PATTERNS: &[&str] = &[
        "no information",
        "nothing to combine",
        "there is no",
        "not enough information",
        "no known description",
        "cannot provide a description",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// True if `s` is the "NONE" sentinel, allowing for trailing punctuation the
/// model sometimes appends despite the "reply with exactly: NONE" instruction
/// (e.g. "NONE." or "None!") — a bare `eq_ignore_ascii_case("none")` check
/// missed these and let the literal word through as a stored description.
fn is_none_response(s: &str) -> bool {
    s.trim_end_matches(['.', '!', '?'])
        .eq_ignore_ascii_case("none")
}

/// Group chunk texts into batches of at most ~`batch_char_limit` characters each,
/// never splitting a single chunk across batches (a lone chunk larger than the
/// limit gets its own oversized batch rather than being truncated). Pure/testable
/// split of `run_full_summary_task`'s map step.
fn batch_chunk_texts(chunk_texts: &[String], batch_char_limit: usize) -> Vec<Vec<&str>> {
    let mut batches: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut current_len = 0usize;
    for text in chunk_texts {
        if current_len + text.len() > batch_char_limit && !current.is_empty() {
            batches.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current_len += text.len();
        current.push(text.as_str());
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Summarize every chunk associated with an entity via map-reduce, rather than
/// incrementally improving the existing description from a capped evidence
/// sample: chunks are grouped into batches, each batch is summarized down to
/// only the facts about this entity, then a synthesis step combines the batch
/// summaries into one final description — always explicitly instructed to
/// preserve every fact already present in `current_description` (names,
/// dates, nicknames, family relations) rather than just picking whichever
/// text is longer. Earlier iterations skipped synthesis entirely for
/// single-batch entities and treated the map output as final; that silently
/// regressed real facts (e.g. a "born in 1886, m. Cissie Gool, nicknamed
/// Cheops" description losing the birth year, nickname, and marriage once
/// replaced by a memoir-grounded but fact-preservation-blind resummary) since
/// nothing told the LLM those facts existed and mattered. The result only
/// replaces `current_description` if it clears the same tier/length
/// improvement gate every other task in this file uses — see the comment
/// inline below for why this can't be gated on a "was this seeded" heuristic
/// instead. Deliberately description-only: never touches
/// schema_type/relations/fields, since handing a large concatenated blob to
/// the LLM alongside a relations ask is exactly the kind of free-choice-
/// name-list setup that produces hallucinated relations elsewhere in this
/// codebase.
pub async fn run_full_summary_task(
    eid: i64,
    name: &str,
    current_description: &str,
    chunk_texts: &[String],
    url: &str,
    model: &str,
) -> EntityCompletion {
    if chunk_texts.is_empty() {
        return empty(eid);
    }

    // Map: batch chunks into ~SUMMARY_BATCH_CHARS groups, summarize each batch
    // down to only the facts about `name`.
    let batches = batch_chunk_texts(chunk_texts, SUMMARY_BATCH_CHARS);

    let mut batch_summaries: Vec<String> = Vec::with_capacity(batches.len());
    for batch in &batches {
        let joined = batch.join("\n---\n");
        let prompt = format!(
            "Extract only the facts stated about \"{name}\" in the following source text. \
             Write 2-4 sentences, plain prose, no preamble, entirely in third person. If the \
             source text is narrated in first person (uses \"I\"/\"my\"/\"me\") and refers to \
             \"{name}\" only via that first-person narrator (e.g. \"my uncle\", \"my \
             grandfather\") without ever naming the narrator, rewrite the relationship as \"the \
             narrator's uncle\"/\"the narrator's grandfather\" etc. — never leave an unattributed \
             \"my\"/\"I\" in the output. If the text says nothing about \"{name}\", reply with \
             exactly: NONE.\n\n\
             SOURCE TEXT:\n---\n{joined}\n---"
        );
        if let Some(resp) = call_llm(&prompt, url, model).await {
            let cleaned = resp.trim();
            if !cleaned.is_empty() && !is_none_response(cleaned) {
                batch_summaries.push(cleaned.to_string());
            }
        }
    }

    if batch_summaries.is_empty() {
        return empty(eid);
    }

    // Synthesis: always runs (even for a single batch) so the existing
    // description's facts get a chance to be preserved rather than silently
    // dropped. Only included when non-empty — an entity with no prior
    // description has nothing to preserve, and omitting the section avoids
    // the LLM inventing content to fill it.
    let notes = batch_summaries
        .iter()
        .enumerate()
        .map(|(i, s)| format!("[{}] {s}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let known_facts_section = if current_description.is_empty() {
        String::new()
    } else {
        format!(
            "EXISTING KNOWN DESCRIPTION (preserve every fact from this — names, dates, \
             nicknames, family relations — unless the notes below directly contradict it):\n\
             {current_description}\n\n"
        )
    };
    let synthesis_prompt = format!(
        "{known_facts_section}NEW NOTES FROM SOURCE TEXT, drawn from one or more passages about \
         \"{name}\":\n{notes}\n\n\
         Write ONE combined description of \"{name}\", 2-5 sentences, plain prose, no preamble, \
         no numbering, entirely in third person. Preserve every fact from the existing known \
         description above (if any), and integrate any additional relevant details from the new \
         notes. Do not drop a known fact unless the new notes explicitly contradict it. Do not \
         invent facts not present in either the known description or the new notes. If any note \
         above still contains an unattributed \"I\"/\"my\"/\"me\" (a first-person reference to \
         the source's narrator), rewrite it in third person — e.g. \"my uncle\" becomes \"the \
         narrator's uncle\" — rather than repeating it verbatim. If there is genuinely no known \
         description and the new notes contain no real facts about \"{name}\" (e.g. they only say \
         the source text is silent on the topic), reply with exactly: NONE. Never write a \
         sentence merely stating that no information is available — either produce a real \
         description or reply NONE."
    );
    let candidate = match call_llm(&synthesis_prompt, url, model)
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !is_none_response(s) && !looks_like_no_info(s))
    {
        Some(desc) => desc,
        None => return empty(eid),
    };

    // Quality gate: only replace the existing description if this comprehensive
    // resummarization is at least as good, using the exact same tier/length rule
    // every other task in this file applies. This is deliberately NOT gated on
    // any "was this seeded" heuristic — extraction_confidence turned out to be
    // the wrong signal for that (it defaults to 1.0 for ordinary confidently-
    // extracted entities too, not just YAML-seeded ones; see dream.rs's
    // relation_summary_mode selection comment) — so the only reliable protection
    // against clobbering a good hand-curated or previously-enriched description
    // is requiring the replacement to actually be an improvement, exactly like
    // every other dream task already does.
    let new_tier = summary_tier(&candidate);
    let old_tier = summary_tier(current_description);
    if new_tier > old_tier
        || (new_tier == old_tier && candidate.len() > current_description.len() + 20)
    {
        EntityCompletion {
            entity_id: eid,
            failure: None,
            schema_type: None,
            description: Some(candidate),
            relations: vec![],
            force_description: true,
            fields: HashMap::new(),
        }
    } else {
        empty(eid)
    }
}

// ── Task implementations ──────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn run_biography_task(
    eid: i64,
    name: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    mention_count: u32,
    chunk_count: usize,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let text = trim_evidence(evidence_text);

    let thin = text.len() < 600;
    let knowledge_rule = if thin {
        "If this is a well-known public figure (politician, general, author, etc.) you may \
         supplement sparse text with widely-known facts. For private individuals, use only \
         what the text provides."
    } else {
        "Use only facts clearly supported by the source text. Do not invent facts."
    };
    let _ = mention_count;
    let _ = chunk_count;

    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("\n         - {doc_rule}")
    };

    let relations_section = if no_relations {
        "\"relations\":[]"
    } else {
        "\"relations\":[\
           {\"type\":\"located_in\",\"target\":\"<birth place, home city, or country>\"},\
           {\"type\":\"belongs_to\",\"target\":\"<organisation, political party, or group>\"},\
           {\"type\":\"works_at\",\"target\":\"<employer or institution>\"},\
           {\"type\":\"associated_with\",\"target\":\"<key person, event, or movement>\"}\
         ]"
    };
    let relation_rules = if no_relations {
        "- relations must be an empty array []"
    } else {
        "- Omit relations whose target is empty or vague\n\
         - Only include relations clearly stated in the text"
    };

    let prompt = format!(
        "You are building a biography for a person named \"{name}\" from source text.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema (omit any field whose value is not in the text):\n\
         {{\"fields\":{{\
           \"birthDate\":\"date of birth\",\
           \"birthPlace\":\"place of birth\",\
           \"deathDate\":\"date of death if deceased\",\
           \"nationality\":\"nationality or cultural identity\",\
           \"occupation\":\"profession or main occupation\",\
           \"affiliation\":\"organization they belong or belonged to\"\
         }},\
         {relations_section}}}\n\n\
         Rules:\n\
         - Only include fields whose values are determinable from the text\n\
         - {relation_rules}\n\
         - {knowledge_rule}{doc_rule_line}"
    );

    match call_llm(&prompt, url, model).await {
        Some(raw) => parse_result(&raw, eid, current_description, evidence_chunks),
        None => empty_failed(eid),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_geography_task(
    eid: i64,
    name: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let text = trim_evidence(evidence_text);
    let thin = text.len() < 800;
    let knowledge_rule = if thin {
        "You MAY supplement sparse source text with widely-known geographic facts \
         (country, continent, administrative region, key historical or physical feature). \
         For obscure, fictional, or highly local places, use only what the text provides."
    } else {
        "Use the source text as your primary reference for geographic details."
    };
    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("\n         - {doc_rule}")
    };
    let geo_relations = if no_relations {
        "\"relations\":[]"
    } else {
        "\"relations\":[\
           {\"type\":\"located_in\",\"target\":\"<city, region, or country>\"},\
           {\"type\":\"part_of\",\"target\":\"<larger area or district>\"},\
           {\"type\":\"contains\",\"target\":\"<named sub-area or landmark>\"}\
         ]"
    };
    let prompt = format!(
        "You are describing a place named \"{name}\" from source text.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema (omit any field whose value is not in the text):\n\
         {{\"fields\":{{\
           \"addressLocality\":\"city, district or suburb\",\
           \"addressRegion\":\"province or region\",\
           \"addressCountry\":\"country\",\
           \"locationType\":\"type of place (district, city, country, neighbourhood, etc.)\",\
           \"historicalNote\":\"historical or cultural significance\"\
         }},\
         {geo_relations}}}\n\n\
         Rules:\n\
         - Only include fields whose values are determinable from the text\n\
         - Omit any relation whose target is empty or vague\n\
         - {knowledge_rule}{doc_rule_line}"
    );

    match call_llm(&prompt, url, model).await {
        Some(raw) => parse_result(&raw, eid, current_description, evidence_chunks),
        None => empty_failed(eid),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_org_task(
    eid: i64,
    name: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    mention_count: u32,
    chunk_count: usize,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let text = trim_evidence(evidence_text);
    let thin = text.len() < 600;
    let knowledge_rule = if thin {
        "If this is a well-known public organisation (government body, political party, \
         major institution) you may supplement sparse text with widely-known facts about \
         its purpose and location. For obscure or private organisations, use only what the \
         text provides."
    } else {
        "Only include relations where the target is explicitly named in the text."
    };
    let _ = mention_count;
    let _ = chunk_count;

    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("\n         - {doc_rule}")
    };

    let org_relations = if no_relations {
        "\"relations\":[]"
    } else {
        "\"relations\":[\
           {\"type\":\"associated_with\",\"target\":\"<key person associated with it>\"},\
           {\"type\":\"founded\",\"target\":\"<entity this organisation founded>\"},\
           {\"type\":\"located_in\",\"target\":\"<headquarters location>\"},\
           {\"type\":\"part_of\",\"target\":\"<parent organisation>\"},\
           {\"type\":\"contains\",\"target\":\"<named subsidiary or branch>\"},\
           {\"type\":\"belongs_to\",\"target\":\"<federation or body it belongs to>\"}\
         ]"
    };
    let prompt = format!(
        "You are profiling an organisation named \"{name}\" from source text.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema (omit any field whose value is not in the text):\n\
         {{\"fields\":{{\
           \"foundingDate\":\"year or period when founded\",\
           \"dissolutionDate\":\"year or period when dissolved, if applicable\",\
           \"location\":\"city or country of headquarters or main office\",\
           \"founder\":\"founder name\",\
           \"orgType\":\"type of organization (school, mosque, political party, government body, etc.)\"\
         }},\
         {org_relations}}}\n\n\
         Rules:\n\
         - Only include fields whose values are determinable from the text\n\
         - Omit any relation whose target is empty or vague\n\
         - {knowledge_rule}{doc_rule_line}"
    );

    match call_llm(&prompt, url, model).await {
        Some(raw) => parse_result(&raw, eid, current_description, evidence_chunks),
        None => empty_failed(eid),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_event_task(
    eid: i64,
    name: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let text = trim_evidence(evidence_text);
    let thin = text.len() < 600;
    let knowledge_rule = if thin {
        "If this is a well-known historical event (war, political act, battle, legislation) \
         you may supplement sparse text with widely-known facts about its participants, \
         location, or broader context. For obscure or local events, use only what the text provides."
    } else {
        "Include relations clearly supported by the text — explicit or strongly implied by context."
    };
    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("\n         - {doc_rule}")
    };
    let event_relations = if no_relations {
        "\"relations\":[]"
    } else {
        "\"relations\":[\
           {\"type\":\"located_in\",\"target\":\"<location where event took place>\"},\
           {\"type\":\"associated_with\",\"target\":\"<key participant or related event>\"},\
           {\"type\":\"related_to\",\"target\":\"<related organisation or event>\"},\
           {\"type\":\"occurred_on\",\"target\":\"<date or period>\"}\
         ]"
    };
    let prompt = format!(
        "You are describing an event named \"{name}\" from source text.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema:\n\
         {{\"description\":\"<sentence 1: what happened and when or where this event occurred> <sentence 2: its significance, outcome, or key participants>\",\
           {event_relations}}}\n\n\
         Rules:\n\
         - description MUST be at least 2 full sentences and at least 150 characters\n\
         - Omit any relation whose target is empty or vague\n\
         - {knowledge_rule}{doc_rule_line}"
    );

    match call_llm(&prompt, url, model).await {
        Some(raw) => parse_result(&raw, eid, current_description, evidence_chunks),
        None => empty_failed(eid),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_concept_task(
    eid: i64,
    name: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let text = trim_evidence(evidence_text);
    let thin = text.len() < 400;
    let knowledge_rule = if thin {
        "If this is a well-known historical, legal, or social concept you may supplement \
         sparse text with widely-known facts about its meaning or origin. \
         For obscure or highly context-specific terms, use only what the text provides."
    } else {
        "Only include relations where the target is explicitly named in the text."
    };
    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("\n         - {doc_rule}")
    };
    let concept_relations = if no_relations {
        "\"relations\":[]"
    } else {
        "\"relations\":[\
           {\"type\":\"related_to\",\"target\":\"<related person, organisation, event, concept, law, or policy>\"},\
           {\"type\":\"defined_by\",\"target\":\"<organisation or document that defines or governs it>\"},\
           {\"type\":\"subtype_of\",\"target\":\"<broader concept or category>\"}\
         ]"
    };
    let prompt = format!(
        "You are describing the historical or social concept \"{name}\" as used in source text.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema:\n\
         {{\"description\":\"<sentence 1: what this concept means or refers to in general terms> <sentence 2: how it is used or significant in the context of the source text>\",\
           {concept_relations}}}\n\n\
         Rules:\n\
         - description MUST be at least 2 full sentences and at least 150 characters\n\
         - Omit any relation whose target is empty or vague\n\
         - {knowledge_rule}{doc_rule_line}"
    );

    match call_llm(&prompt, url, model).await {
        Some(raw) => parse_result(&raw, eid, current_description, evidence_chunks),
        None => empty_failed(eid),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_work_task(
    eid: i64,
    name: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let text = trim_evidence(evidence_text);
    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("\n         - {doc_rule}")
    };
    let work_relations = if no_relations {
        "\"relations\":[]"
    } else {
        "\"relations\":[\
           {\"type\":\"associated_with\",\"target\":\"<person or organisation associated with it>\"},\
           {\"type\":\"related_to\",\"target\":\"<related item or event>\"},\
           {\"type\":\"described_in\",\"target\":\"<document or source that describes it>\"},\
           {\"type\":\"cites\",\"target\":\"<another work or entity it references>\"},\
           {\"type\":\"located_in\",\"target\":\"<place where it is found or used>\"}\
         ]"
    };
    let prompt = format!(
        "You are describing \"{name}\" — a creative work, publication, or physical object — from source text.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema:\n\
         {{\"description\":\"<sentence 1: what this work or object is — its type and creator or origin> <sentence 2: its significance or how it appears in the source text>\",\
           {work_relations}}}\n\n\
         Rules:\n\
         - description MUST be at least 2 full sentences and at least 150 characters\n\
         - Only include relations where the target is explicitly named in the text{doc_rule_line}"
    );

    match call_llm(&prompt, url, model).await {
        Some(raw) => parse_result(&raw, eid, current_description, evidence_chunks),
        None => empty_failed(eid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_chunk_texts_empty_input_yields_no_batches() {
        let chunks: Vec<String> = vec![];
        assert!(batch_chunk_texts(&chunks, 100).is_empty());
    }

    #[test]
    fn batch_chunk_texts_fits_in_one_batch_when_under_limit() {
        let chunks = vec!["a".repeat(50), "b".repeat(40)];
        let batches = batch_chunk_texts(&chunks, 100);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 2);
    }

    #[test]
    fn batch_chunk_texts_splits_when_limit_exceeded() {
        let chunks = vec!["a".repeat(60), "b".repeat(60), "c".repeat(60)];
        let batches = batch_chunk_texts(&chunks, 100);
        // 60 + 60 > 100 -> splits after the first chunk each time.
        assert_eq!(batches.len(), 3);
        for batch in &batches {
            assert_eq!(batch.len(), 1);
        }
    }

    #[test]
    fn batch_chunk_texts_never_drops_an_oversized_single_chunk() {
        // A single chunk larger than the limit must still get its own batch,
        // not be silently truncated or dropped.
        let chunks = vec!["x".repeat(500)];
        let batches = batch_chunk_texts(&chunks, 100);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0][0].len(), 500);
    }

    #[test]
    fn looks_like_no_info_catches_meta_commentary_disclaimers() {
        // Regression: smaller local models sometimes ignore the "reply NONE"
        // instruction and instead write a sentence stating that no information
        // is available — these must be caught so they never get accepted as a
        // real description over an empty prior one.
        assert!(looks_like_no_info(
            "There is no information about Jane Gool-Tabata, and the new notes contain only a \
             statement that there are no new notes from the source text."
        ));
        assert!(looks_like_no_info(
            "There is no information about Mohamed Saaid Gool from either the known description \
             or the new notes, so there is nothing to combine into a single description."
        ));
    }

    #[test]
    fn looks_like_no_info_does_not_flag_real_descriptions() {
        assert!(!looks_like_no_info(
            "Wahida Gool, also known as Hajima, was married to Joosub Gool after he was \
             confronted by her parental delegation."
        ));
    }

    #[test]
    fn trim_evidence_handles_multibyte_char_at_truncation_boundary() {
        // Regression: the fixed 8_000-byte truncation point used to panic
        // when it landed mid-character (e.g. inside a 3-byte en dash '–').
        let text = format!("{}{}{}", "a".repeat(7999), "\u{2013}", "b".repeat(100));
        let trimmed = trim_evidence(&text);
        assert!(trimmed.len() <= text.len());
    }

    #[test]
    fn is_none_response_tolerates_trailing_punctuation() {
        // Regression: a bare `eq_ignore_ascii_case("none")` check let "NONE."
        // (trailing period, exactly what a real model produced despite the
        // "reply with exactly: NONE" instruction) through as a stored
        // description literally reading "NONE."
        assert!(is_none_response("NONE."));
        assert!(is_none_response("None!"));
        assert!(is_none_response("none"));
        assert!(is_none_response("NONE"));
        assert!(!is_none_response(
            "None of this is confirmed by other sources."
        ));
    }

    #[tokio::test]
    async fn full_summary_dispatched_via_run_task_is_a_safe_noop() {
        // FullSummary is never actually routed through run_task in production
        // (dream.rs calls run_full_summary_task directly, since it needs
        // per-chunk texts rather than one joined evidence_text string) — but if
        // it ever were, this must return an inert completion, not panic.
        let result = run_task(
            DreamTaskKind::FullSummary,
            1,
            "Some Entity",
            "Person",
            "",
            "",
            "http://localhost:1",
            "test-model",
            0,
            0,
            &[],
            &[],
            true,
        )
        .await;
        assert!(result.description.is_none());
        assert!(result.relations.is_empty());
        assert!(!result.force_description);
    }
}

// ── Ontology-driven completion ────────────────────────────────────────────────

/// The predicates an entity of `entity_type` may be the subject of: those whose
/// declared domain admits the type, or that declare no domain.
pub fn applicable_relations<'a>(
    ont: &'a crate::ontology::Ontology,
    entity_type: &str,
) -> Vec<&'a crate::ontology::RelationTypeDef> {
    ont.relation_types
        .iter()
        .filter(|r| {
            r.domain.is_empty() || r.domain.iter().any(|d| d.eq_ignore_ascii_case(entity_type))
        })
        .collect()
}

/// Whether the ontology task for this type asks for a prose description.
///
/// Matches the compiled tasks it replaces: Biography, Geography and OrgProfile
/// (Person, Place, Organization) never asked for one, so their descriptions are
/// built from fields and hand-fixed prose survives. Asking every type let dream
/// replace a Person's description whenever the new one was a tier higher or 20
/// characters longer (review of #248).
pub fn ontology_task_asks_description(ont: &crate::ontology::Ontology, entity_type: &str) -> bool {
    let schema_type = ont
        .entity_type(entity_type)
        .and_then(|e| e.schema_type.clone())
        .or_else(|| crate::scorer::schema_type_for(entity_type).map(String::from));
    !matches!(
        task_for_schema_type(schema_type.as_deref()),
        DreamTaskKind::Biography | DreamTaskKind::Geography | DreamTaskKind::OrgProfile
    )
}

/// The completion prompt for a KB with an ontology. One prompt for every
/// entity type, built from the ontology: the type's description, its fields
/// (ontology first, compiled table as fallback), and the predicates its domain
/// admits with their ranges. The six schema-type templates hard-code
/// `located_in`, `belongs_to`, `works_at` and `associated_with` as examples,
/// and in Eval v2 those four plus `part_of` were ~99% of every non-memoir
/// corpus's dream relations.
#[allow(clippy::too_many_arguments)]
pub fn ontology_task_prompt(
    ont: &crate::ontology::Ontology,
    name: &str,
    entity_type: &str,
    evidence_text: &str,
    document_titles: &[String],
    no_relations: bool,
) -> String {
    let text = trim_evidence(evidence_text);
    let type_desc = ont
        .entity_type(entity_type)
        .map(|e| {
            e.description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|d| !d.is_empty())
        .map(|d| format!(" — {d}"))
        .unwrap_or_default();
    let description_schema = if ontology_task_asks_description(ont, entity_type) {
        format!("\"description\":\"2-4 sentences from the text on what {name} is and why it matters here\",")
    } else {
        String::new()
    };
    let fields = crate::graph::expected_fields_for(entity_type, Some(ont));
    let fields_json = fields
        .iter()
        .map(|(k, d)| format!("\"{k}\":\"{}\"", d.replace('"', "'")))
        .collect::<Vec<_>>()
        .join(",");
    let rels = if no_relations {
        vec![]
    } else {
        applicable_relations(ont, entity_type)
    };
    let (relations_schema, relation_block) = if rels.is_empty() {
        (
            "\"relations\":[]".to_string(),
            "- relations must be an empty array []\n".to_string(),
        )
    } else {
        let lines = rels
            .iter()
            .map(|r| {
                let range = if r.range.is_empty() {
                    "any entity".to_string()
                } else {
                    r.range.join(" or ")
                };
                format!("  - {} → {range}", r.name)
            })
            .collect::<Vec<_>>()
            .join("\n");
        let fallback = match &ont.fallback_predicate {
            Some(f) => format!("If no listed type fits, use `{f}` at most, or omit the relation."),
            None => "If no listed type fits, omit the relation.".to_string(),
        };
        (
            "\"relations\":[{\"type\":\"<one of the relation types below>\",\"target\":\"<exact name of the related entity>\"}]"
                .to_string(),
            format!(
                "Relation types for a {entity_type} (type → what the target is):\n{lines}\n\
                 - Only include relations the source text states, with {name} as the subject.\n\
                 - A relation's target must be a specific named entity mentioned in the text.\n\
                 - {fallback}\n{}",
                ont.relation_rules.iter().map(|r| format!("- {r}\n")).collect::<String>()
            ),
        )
    };
    let doc_rule = doc_exclusion_rule(document_titles);
    let doc_rule_line = if doc_rule.is_empty() {
        String::new()
    } else {
        format!("- {doc_rule}\n")
    };
    format!(
        "You are completing a knowledge-graph entry for \"{name}\", a {entity_type}{type_desc}.\n\
         Return ONLY valid JSON — no markdown, no explanation.\n\n\
         Source text:\n---\n{text}\n---\n\n\
         JSON schema (omit any field or relation the text does not support):\n\
         {{{description_schema}\"fields\":{{{fields_json}}},{relations_schema}}}\n\n\
         Rules:\n\
         - Use only facts stated in the source text. Do not use background knowledge.\n\
         {relation_block}{doc_rule_line}"
    )
}

/// Complete one entity with the KB's ontology (see `ontology_task_prompt`).
#[allow(clippy::too_many_arguments)]
pub async fn run_ontology_task(
    ont: &crate::ontology::Ontology,
    eid: i64,
    name: &str,
    entity_type: &str,
    current_description: &str,
    evidence_text: &str,
    url: &str,
    model: &str,
    document_titles: &[String],
    evidence_chunks: &[i64],
    no_relations: bool,
) -> EntityCompletion {
    let prompt = ontology_task_prompt(
        ont,
        name,
        entity_type,
        evidence_text,
        document_titles,
        no_relations,
    );
    match call_llm(&prompt, url, model).await {
        Some(raw) => {
            let mut c = parse_result_with(
                &raw,
                eid,
                current_description,
                evidence_chunks,
                &|r: &str| ont.declared_relation(r),
            );
            if c.failure.is_none() {
                c.schema_type = ont
                    .entity_type(entity_type)
                    .and_then(|e| e.schema_type.clone());
            }
            if !ontology_task_asks_description(ont, entity_type) {
                c.description = None; // returned unasked: never replaces prose
            }
            c
        }
        None => empty_failed(eid),
    }
}

#[cfg(test)]
mod ontology_task_tests {
    use super::*;
    use crate::ontology::Ontology;

    /// Regression (review of #248): every ontology task asked for a prose
    /// description, so dream replaced Person descriptions that the compiled
    /// Biography task never touched.
    #[test]
    fn person_place_and_organization_tasks_ask_for_no_description() {
        let ont = Ontology::from_yaml(
            "ontology: { name: t }\n\
             entity_types:\n  \
             - { name: Person, schema_type: \"schema:Person\" }\n  \
             - { name: Committee, schema_type: \"schema:Organization\" }\n  \
             - { name: Test, schema_type: \"schema:Event\" }\n",
        )
        .unwrap();
        for (ty, asks) in [("Person", false), ("Committee", false), ("Test", true)] {
            assert_eq!(ontology_task_asks_description(&ont, ty), asks, "{ty}");
            let p = ontology_task_prompt(&ont, "X", ty, "text", &[], true);
            assert_eq!(p.contains("\"description\""), asks, "{ty}: {p}");
        }
    }

    fn shipped(kb: &str) -> Ontology {
        let p = format!(
            "{}/../../../tests/kwaai-knowledge/ontologies/{kb}.yaml",
            env!("CARGO_MANIFEST_DIR")
        );
        Ontology::from_yaml(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    /// Eval v2's arm B, as a test: dream offered every corpus the same four
    /// generic predicates. A Legal case must be offered Legal's.
    #[test]
    fn a_case_is_offered_legal_predicates_not_the_template_examples() {
        let p = ontology_task_prompt(
            &shipped("Legal"),
            "Roe v. Wade",
            "Case",
            "Roe v. Wade was decided...",
            &[],
            false,
        );
        for want in ["cites", "overrules", "decided_by"] {
            assert!(p.contains(&format!("- {want} → ")), "{want} missing:\n{p}");
        }
        for banned in [
            "located_in",
            "works_at",
            "belongs_to",
            "associated_with",
            "spouse_of",
        ] {
            assert!(!p.contains(banned), "`{banned}` offered to a Case:\n{p}");
        }
        assert!(
            p.contains("omit the relation"),
            "Legal declares no fallback"
        );
    }

    #[test]
    fn only_predicates_whose_domain_admits_the_type_are_offered() {
        let m = shipped("Manhattan");
        let doc = ontology_task_prompt(&m, "Franck Report", "Document", "...", &[], false);
        assert!(doc.contains("- addressed_to → ") && doc.contains("- recommends → "));
        assert!(
            !doc.contains("- worked_at → "),
            "a Document does not work anywhere"
        );
    }

    #[test]
    fn no_relations_offers_none() {
        let p = ontology_task_prompt(&shipped("Legal"), "Roe v. Wade", "Case", "...", &[], true);
        assert!(p.contains("relations must be an empty array"));
        assert!(!p.contains("- cites → "));
    }

    #[test]
    fn invented_predicates_are_dropped_and_aliases_canonicalised() {
        let m = shipped("Manhattan");
        let raw = r#"{"description":"","fields":{},"relations":[
            {"type":"wrote","target":"Franck Report"},
            {"type":"associated_with","target":"Chicago"},
            {"type":"sibling_of","target":"Teller"}]}"#;
        let c = parse_result_with(raw, 1, "", &[1], &|r: &str| m.declared_relation(r));
        assert_eq!(
            c.relations,
            vec![("authored".to_string(), "Franck Report".to_string())]
        );
    }

    /// Regression: one `null` used to reject the whole completion, and a cycle
    /// left with only that entity failed (Manhattan_v3 and D6, 1% stage).
    #[test]
    fn null_fields_are_read_as_empty_not_a_parse_failure() {
        let m = shipped("Manhattan");
        let raw = r#"{"description":null,
            "fields":{"birthDate":null,"role":"physicist"},
            "relations":[
            {"type":"authored","target":null},
            {"type":null,"target":"Chicago"},
            {"type":"wrote","target":"Franck Report"}]}"#;
        let c = parse_result_with(raw, 1, "", &[1], &|r: &str| m.declared_relation(r));
        assert_eq!(c.failure, None);
        assert_eq!(c.description, None);
        assert_eq!(
            c.relations,
            vec![("authored".to_string(), "Franck Report".to_string())]
        );
        assert_eq!(c.fields.keys().collect::<Vec<_>>(), vec!["role"]);

        let all_null = r#"{"description":null,"fields":null,"relations":null}"#;
        let c = parse_result_with(all_null, 1, "", &[1], &|r: &str| m.declared_relation(r));
        assert_eq!(c.failure, None);
        assert!(c.relations.is_empty() && c.fields.is_empty());
    }

    /// A number where text was expected reads as its text, as extraction now
    /// reads it, rather than rejecting the whole completion.
    #[test]
    fn numeric_fields_and_targets_are_read_as_text() {
        let m = shipped("Manhattan");
        let raw = r#"{"description":"",
            "fields":{"birthYear":1898,"role":"physicist","alive":false},
            "relations":[{"type":"wrote","target":1945}]}"#;
        let c = parse_result_with(raw, 1, "", &[1], &|r: &str| m.declared_relation(r));
        assert_eq!(c.failure, None);
        let year = c.fields.get("birthYear").map(|f| f.value.as_str());
        assert_eq!(year, Some("1898"));
        assert_eq!(c.fields.len(), 3);
        assert_eq!(c.relations.len(), 1);
        assert_eq!(c.relations[0].1, "1945");
    }

    #[test]
    fn an_explicit_fallback_is_kept_where_the_ontology_declares_one() {
        // narrative-history declares `associated_with`; an ontology can drop it with
        // `fallback_predicate: null`.
        let nh =
            Ontology::from_yaml("ontology: { name: m, extends: narrative-history }\n").unwrap();
        assert_eq!(
            nh.declared_relation("associated_with").as_deref(),
            Some("associated_with")
        );
        assert_eq!(nh.declared_relation("frobnicates"), None);
        assert_eq!(
            crate::ontology::test_memoir().declared_relation("associated_with"),
            None,
            "an explicit null fallback is kept"
        );
    }
}

#[cfg(test)]
mod meter_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One-shot HTTP server answering a chat completion with `body`.
    async fn serve_once(body: serde_json::Value) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = socket.read(&mut buf).await;
            let body = body.to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });
        url
    }

    fn completion(usage: Option<(u64, u64)>) -> serde_json::Value {
        let mut v = serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": "{}" } }]
        });
        if let Some((p, c)) = usage {
            v["usage"] = serde_json::json!({
                "prompt_tokens": p, "completion_tokens": c, "total_tokens": p + c
            });
        }
        v
    }

    #[tokio::test]
    async fn a_metered_call_charges_the_tokens_the_endpoint_reports() {
        let url = serve_once(completion(Some((1_234, 56)))).await;
        let meter = Arc::new(LlmMeter::default());
        let out = LLM_METER
            .scope(meter.clone(), call_llm("prompt", &url, "m"))
            .await;
        assert_eq!(out.as_deref(), Some("{}"));
        assert_eq!(meter.prompt_tokens.load(Ordering::Relaxed), 1_234);
        assert_eq!(meter.completion_tokens.load(Ordering::Relaxed), 56);
        assert_eq!(meter.calls.load(Ordering::Relaxed), 1);
        assert_eq!(meter.calls_without_usage.load(Ordering::Relaxed), 0);
        assert_eq!(meter.spent(), 1_290);
    }

    #[tokio::test]
    async fn a_response_without_usage_is_charged_its_ceiling_and_flagged() {
        let url = serve_once(completion(None)).await;
        let meter = Arc::new(LlmMeter::default());
        let prompt = "p".repeat(4_000);
        LLM_METER
            .scope(meter.clone(), call_llm(&prompt, &url, "m"))
            .await;
        assert_eq!(meter.calls_without_usage.load(Ordering::Relaxed), 1);
        assert_eq!(meter.spent(), 1_000 + DREAM_MAX_TOKENS);
    }

    #[tokio::test]
    async fn a_call_outside_a_dream_cycle_is_not_metered_and_does_not_panic() {
        let url = serve_once(completion(Some((10, 10)))).await;
        assert_eq!(call_llm("prompt", &url, "m").await.as_deref(), Some("{}"));
    }
}
