//! Dream RAG Phase 2 — autonomous knowledge graph completion cycle.
//!
//! One dream cycle:
//!   1. Score graph → identify incomplete entities
//!   2. Complete unknown-type entities (type reclassification)
//!   3. Complete thin-summary entities (description enrichment)
//!   4. Complete entities missing expected relations
//!   5. Auto-merge near-duplicates
//!   6. Prune zombie entities
//!   7. Re-score → write DreamReport

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::{mpsc, Semaphore};
use uuid::Uuid;

use crate::embedder::EmbedClient;
use crate::graph::{description_from_fields, GraphStore, RELATION_TYPES};
use crate::meta_store::MetaStore;
use crate::scorer::score_graph;
use std::collections::{HashMap, HashSet};

// ── Config & report ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamConfig {
    /// Seconds between automatic cycles when running in daemon mode.
    pub interval_secs: u64,
    /// Entities with overall score below this are candidates for completion.
    pub completeness_threshold: f32,
    /// Embedding similarity at or above this triggers auto-merge.
    pub dedup_threshold: f32,
    /// Entities with overall score below this AND no chunks AND degree 0 are pruned.
    pub prune_threshold: f32,
    /// Maximum LLM completion calls per cycle (type + summary + relation steps share this budget).
    pub max_completions_per_cycle: usize,
    /// Concurrent completion workers.
    pub workers: usize,
    /// When true, skip relation extraction entirely — only improve schema_type and description.
    /// Prevents the LLM from inventing spurious family/social relations from co-mentions.
    pub no_relations: bool,
    /// When true, replaces the normal score-threshold candidate selection with:
    /// every entity that has >=1 relation (via `neighbors_of`). Each selected
    /// entity's description is replaced by a map-reduce summary of every
    /// associated chunk (`dream_tasks::run_full_summary_task`), but only if the
    /// summary clears the same tier/length improvement gate every other task
    /// uses — there is no "skip seeded entities" selection filter, since
    /// `extraction_confidence` turned out to be the wrong signal for detecting
    /// curated ground truth (it defaults to 1.0 for ordinary confidently-
    /// extracted entities too, not just YAML-seeded ones). Schema_type/
    /// relations/fields are left untouched in this mode.
    #[serde(default)]
    pub relation_summary_mode: bool,
    /// Simulated forgetting: chunks already consolidated by an earlier cycle
    /// (`GraphStore::processed_chunk_ids`) are withheld from evidence, so each
    /// chunk feeds the graph through at most one accepted completion. Marks
    /// are recorded whether or not this is set; it only decides whether they
    /// are honoured.
    #[serde(default)]
    pub forget: bool,
    /// Compute budget for the cycle, in dream-LLM tokens (prompt + generated;
    /// `dream_tasks::LlmMeter`). Completions stop being scheduled once spent
    /// tokens plus the next call's estimate would pass it, so cycles are equal
    /// units of computation rather than equal counts of completions, whose
    /// cost varies with their evidence. A budget an arm cannot spend is left
    /// unspent. `None`: only `max_completions_per_cycle` applies.
    #[serde(default)]
    pub token_budget: Option<u64>,
    /// Capture check (`capture`): a chunk is marked consolidated only when
    /// graph-only retrieval answers at least this share of the questions the
    /// chunk answers. `None` marks every chunk an accepted completion read.
    /// The check's LLM calls are metered apart from `token_budget`, which keeps
    /// buying the same dreaming with the check on or off.
    #[serde(default)]
    pub capture_threshold: Option<f32>,
}

impl Default for DreamConfig {
    fn default() -> Self {
        Self {
            interval_secs: 3600,
            completeness_threshold: 0.6,
            dedup_threshold: 0.92,
            prune_threshold: 0.3,
            max_completions_per_cycle: 50,
            workers: 4,
            no_relations: false,
            relation_summary_mode: false,
            forget: false,
            token_budget: None,
            capture_threshold: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamReport {
    pub timestamp: String,
    pub duration_secs: f64,
    pub entities_type_completed: usize,
    pub entities_summary_completed: usize,
    pub entities_relations_added: usize,
    pub entities_merged: usize,
    pub entities_pruned: usize,
    pub score_before: f32,
    pub score_after: f32,
    /// Non-fatal errors encountered during the cycle.
    pub cycle_errors: Vec<String>,
    /// Which dream cycle this was on this graph (1-based).
    #[serde(default)]
    pub cycle: u32,
    /// Chunks newly consolidated this cycle: the last of their linked entities
    /// was marked.
    #[serde(default)]
    pub chunks_marked: usize,
    /// (chunk, entity) marks newly written this cycle.
    #[serde(default)]
    pub chunk_entity_marks: usize,
    /// Chunks consumed by completions that wrote nothing — not marked.
    #[serde(default)]
    pub chunks_consumed_rejected: usize,
    /// Chunks consolidated after this cycle, all cycles included.
    #[serde(default)]
    pub chunks_processed_total: usize,
    /// Chunks in the KB, processed or not.
    #[serde(default)]
    pub chunks_total: usize,
    /// Work items whose evidence was cut to `EVIDENCE_CHUNK_CAP` chunks.
    #[serde(default)]
    pub entities_evidence_capped: usize,
    /// Candidates skipped because every chunk they had was already consolidated
    /// for them (only under `forget`).
    #[serde(default)]
    pub entities_skipped_forgotten: usize,
    /// Dream-LLM tokens this cycle (`dream_tasks::LlmMeter`): the cycle's compute.
    #[serde(default)]
    pub llm_prompt_tokens: u64,
    #[serde(default)]
    pub llm_completion_tokens: u64,
    #[serde(default)]
    pub llm_calls: u64,
    /// Calls with no `usage` in the response, counted at their estimate. Non-zero
    /// means the token figures above are partly estimated.
    #[serde(default)]
    pub llm_calls_without_usage: u64,
    /// The `token_budget` the cycle ran under, if any.
    #[serde(default)]
    pub token_budget: Option<u64>,
    /// Work items not scheduled because the token budget was reached.
    #[serde(default)]
    pub items_deferred_by_budget: usize,
    /// The capture threshold the cycle ran under, if the check was on.
    #[serde(default)]
    pub capture_threshold: Option<f32>,
    /// Chunks the check reached a verdict on, and those it kept unmarked
    /// because the graph did not answer enough of their probes.
    #[serde(default)]
    pub chunks_capture_checked: usize,
    #[serde(default)]
    pub chunks_capture_failed: usize,
    /// Chunks left unmarked because a check call failed or returned no usable reply.
    #[serde(default)]
    pub chunks_capture_errors: usize,
    /// Probes put to the graph this cycle, and how many it answered.
    #[serde(default)]
    pub capture_probes: usize,
    #[serde(default)]
    pub capture_probes_answered: usize,
    /// The check's own LLM compute, outside `token_budget`.
    #[serde(default)]
    pub capture_prompt_tokens: u64,
    #[serde(default)]
    pub capture_completion_tokens: u64,
    #[serde(default)]
    pub capture_calls: u64,
    /// Check errors under the tolerated share: their chunks stay unmarked and
    /// are checked again next cycle. Above the share they go to `cycle_errors`.
    #[serde(default)]
    pub capture_warnings: Vec<String>,
}

// ── Entity completion ─────────────────────────────────────────────────────────

/// Structured result from one LLM completion call.
#[derive(Debug)]
pub struct EntityCompletion {
    pub entity_id: i64,
    /// Why this completion produced nothing, when the cause was a failure
    /// rather than the model having nothing to add.
    ///
    /// Those two cases were previously indistinguishable: every error path
    /// returned an all-`None` completion, so a cycle against a dead endpoint
    /// reported "no work needed" and went on to dedup and prune. The caller
    /// counts these to decide whether the destructive phase is safe to run.
    pub failure: Option<String>,
    pub schema_type: Option<String>,
    pub description: Option<String>, // None = no improvement (legacy / General task)
    pub relations: Vec<(String, String)>, // (relation_type, target_name)
    /// When true, `description` (if present) is written as-is in Step 5, bypassing
    /// both the normal "must move up a summary tier or be +20 chars" gate and the
    /// field-derived-description precedence — used by the full-chunk-summary task,
    /// whose entire purpose is a comprehensive resummarization grounded in every
    /// associated chunk, not an incremental nudge over the existing text.
    pub force_description: bool,
    /// Structured field updates from task-specific completion; evidence_chunk_ids
    /// are the entity's full evidence set at the time the dream cycle ran.
    pub fields: HashMap<String, crate::graph::FieldValue>,
}

// `null_as_default`: a `null` field must not reject the whole completion.
#[derive(Debug, Deserialize)]
struct CompletionPayload {
    #[serde(default, deserialize_with = "crate::dream_tasks::null_as_default")]
    schema_type: String,
    #[serde(default, deserialize_with = "crate::dream_tasks::null_as_default")]
    description: String,
    #[serde(default, deserialize_with = "crate::dream_tasks::null_as_default")]
    relations: Vec<CompletionRelation>,
}

#[derive(Debug, Deserialize)]
struct CompletionRelation {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "crate::dream_tasks::null_as_default"
    )]
    relation_type: String,
    #[serde(default, deserialize_with = "crate::dream_tasks::null_as_default")]
    target: String,
}

/// The completion's relations the cycle writes: none under `--no-relations`,
/// whichever task produced them. `accepted_relations` covers `complete_entity`, but
/// the typed tasks in dream_tasks.rs parse relations without seeing the flag, and
/// still added about six `located_in` / `part_of` edges per cycle.
fn relations_to_add(no_relations: bool, relations: &[(String, String)]) -> &[(String, String)] {
    if no_relations {
        &[]
    } else {
        relations
    }
}

/// The relations a completion may add: a known type and a non-empty target, and
/// none at all under `--no-relations`. That flag only changes the prompt, and the
/// model sometimes returns relations anyway; they used to be written to the graph,
/// so a "no relations" dream arm still gained a dozen per cycle.
fn accepted_relations(
    proposed: Vec<CompletionRelation>,
    no_relations: bool,
) -> Vec<(String, String)> {
    if no_relations {
        return Vec::new();
    }
    proposed
        .into_iter()
        .filter(|r| {
            !r.target.is_empty()
                && !r.relation_type.is_empty()
                && RELATION_TYPES.contains(&r.relation_type.as_str())
        })
        .map(|r| (r.relation_type, r.target))
        .collect()
}

static VALID_SCHEMA_TYPES: OnceLock<Vec<&'static str>> = OnceLock::new();

fn valid_schema_types() -> &'static [&'static str] {
    VALID_SCHEMA_TYPES.get_or_init(|| {
        vec![
            "schema:Person",
            "schema:Organization",
            "schema:Place",
            "schema:Event",
            "schema:Product",
            "schema:CreativeWork",
            "schema:SoftwareApplication",
            "schema:DefinedTerm",
            "schema:HowTo",
            "schema:Role",
            "schema:QuantitativeValue",
            "schema:Statement",
            "schema:Date",
            "schema:Thing",
        ]
    })
}

/// Call the LLM to complete one entity: resolve its schema.org type, generate
/// a substantive description, and surface relations present in the source text.
#[allow(clippy::too_many_arguments)]
pub async fn complete_entity(
    eid: i64,
    name: &str,
    current_type: &str,
    current_description: &str,
    chunk_text: &str,
    inference_url: &str,
    model: &str,
    no_relations: bool,
) -> EntityCompletion {
    let schema_types = valid_schema_types().join(", ");

    let prompt = if no_relations {
        format!(
            "You are completing a knowledge graph entity. \
             Return ONLY valid JSON — no markdown, no explanation.\n\n\
             Entity name: \"{name}\"\n\
             Current type: {current_type}\n\
             Current description: \"{current_description}\"\n\n\
             Source text:\n---\n{chunk_text}\n---\n\n\
             JSON schema:\n\
             {{\"schema_type\":\"<type>\",\
               \"description\":\"<EXACTLY 2-3 sentences (minimum 150 characters) from the text>\",\
               \"relations\":[]}}\n\n\
             Valid schema_type values: {schema_types}\n\n\
             Rules:\n\
             - schema_type must be one of the listed values; use schema:Thing if unsure\n\
             - description MUST be at least 2 full sentences and at least 150 characters\n\
             - description must be derived from the source text, not invented\n\
             - relations must be an empty array []"
        )
    } else {
        let relation_types = RELATION_TYPES.join(", ");
        format!(
            "You are completing a knowledge graph entity. \
             Return ONLY valid JSON — no markdown, no explanation.\n\n\
             Entity name: \"{name}\"\n\
             Current type: {current_type}\n\
             Current description: \"{current_description}\"\n\n\
             Source text:\n---\n{chunk_text}\n---\n\n\
             JSON schema:\n\
             {{\"schema_type\":\"<type>\",\
               \"description\":\"<EXACTLY 2-3 sentences (minimum 150 characters) from the text>\",\
               \"relations\":[{{\"type\":\"<rel>\",\"target\":\"<entity name>\"}}]}}\n\n\
             Valid schema_type values: {schema_types}\n\
             Valid relation types: {relation_types}\n\n\
             Rules:\n\
             - schema_type must be one of the listed values; use schema:Thing if unsure\n\
             - description MUST be at least 2 full sentences and at least 150 characters\n\
             - description must be derived from the source text, not invented\n\
             - only include relations clearly stated in the text\n\
             - only include target entities that appear by name in the text"
        )
    };

    let url = format!(
        "{}/v1/chat/completions",
        inference_url.trim_end_matches('/')
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(entity = %eid, error = %e, "dream: building http client");
            return EntityCompletion {
                entity_id: eid,
                failure: Some("http client build".to_string()),
                schema_type: None,
                description: None,
                relations: vec![],
                force_description: false,
                fields: HashMap::new(),
            };
        }
    };

    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0.25,
        "max_tokens": crate::dream_tasks::DREAM_MAX_TOKENS,
    });

    // 30s was well under what a 700-token completion takes on a remote or busy
    // endpoint, so cycles silently produced nothing. Every failure below still
    // returns an empty completion — indistinguishable from "the model had
    // nothing to add" — so the timeout being too short looked exactly like a
    // graph that needed no work. Overridable for slow peers.
    let request_timeout_secs: u64 = std::env::var("KWAAI_DREAM_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);

    let empty = |reason: &str| {
        tracing::warn!(entity = %eid, reason, "dream completion failed");
        EntityCompletion {
            entity_id: eid,
            failure: Some(reason.to_string()),
            schema_type: None,
            description: None,
            relations: vec![],
            force_description: false,
            fields: HashMap::new(),
        }
    };

    let resp = match tokio::time::timeout(
        std::time::Duration::from_secs(request_timeout_secs),
        client.post(&url).json(&body).send(),
    )
    .await
    {
        Ok(Ok(r)) if r.status().is_success() => r,
        Ok(Ok(r)) => return empty(&format!("http {}", r.status())),
        Ok(Err(e)) => return empty(&format!("request: {e}")),
        Err(_) => return empty(&format!("timeout after {request_timeout_secs}s")),
    };

    let v: serde_json::Value = match tokio::time::timeout(
        std::time::Duration::from_secs(request_timeout_secs),
        resp.json(),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return empty(&format!("decode: {e}")),
        Err(_) => return empty("timeout reading body"),
    };
    crate::dream_tasks::meter_usage(&v, &prompt);

    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("{}");
    let cleaned = content
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let payload: CompletionPayload = match serde_json::from_str(cleaned) {
        Ok(p) => p,
        Err(e) => return empty(&format!("parse: {e}")),
    };

    // Validate schema_type against known list.
    let schema_type = if valid_schema_types().contains(&payload.schema_type.as_str()) {
        Some(payload.schema_type)
    } else {
        None
    };

    // Accept if it moves to a better summary-score tier or is meaningfully
    // longer within the same tier.
    let new_tier = crate::dream_tasks::summary_tier(&payload.description);
    let old_tier = crate::dream_tasks::summary_tier(current_description);
    let description = if new_tier > old_tier
        || (new_tier == old_tier && payload.description.len() > current_description.len() + 20)
    {
        Some(payload.description)
    } else {
        None
    };

    let relations = accepted_relations(payload.relations, no_relations);

    EntityCompletion {
        entity_id: eid,
        failure: None,
        schema_type,
        description,
        relations,
        force_description: false,
        fields: HashMap::new(),
    }
}

// ── Dream cycle ───────────────────────────────────────────────────────────────

struct WorkItem {
    entity_id: i64,
    name: String,
    entity_type: String,
    schema_type: Option<String>,
    description: String,
    evidence_text: String,
    mention_count: u32,
    chunk_count: usize,
    /// Chunk IDs used as evidence; passed to parse_result for field provenance.
    evidence_chunk_ids: Vec<i64>,
    /// The chunks whose text the completion actually sees — `evidence_chunk_ids`
    /// after the cap. These are what an accepted completion marks processed.
    consumed_chunk_ids: Vec<i64>,
    /// Individual chunk texts, uncapped — only populated in `relation_summary_mode`
    /// (for map-reduce batching); empty otherwise, since every other task consumes
    /// the single joined `evidence_text` string.
    chunk_texts: Vec<String>,
    /// True when this item was selected by `relation_summary_mode`'s "has >=1
    /// relation" criterion — routes it to `run_full_summary_task` directly in
    /// the fan-out step instead of the normal schema-type task dispatch.
    is_full_summary: bool,
}

/// Decide what evidence text (if any) a chunk contributes to `entity_id`'s
/// map-reduce summary, given that chunk's `chunk_mentions` data (empty if
/// relation extraction never ran over it) and its raw text as a fallback.
///
/// Three cases:
/// - No mention data for this chunk at all (`mentions` empty) — relation
///   extraction is opt-in and off by default, so this is the common case, not
///   an edge case. Fall back to the whole chunk text rather than starving
///   entities of evidence on any KB that hasn't enabled it.
/// - Mention data exists and at least one sentence has a mention resolving to
///   `entity_id` — return only those sentences, not the whole chunk. This is
///   what prevents fact-blending when the coarse `entity_chunk` link (built
///   from a free-generating per-chunk LLM extraction call with no cross-chunk
///   disambiguation) wired in a chunk that's actually about a different
///   entity sharing the same bare name (e.g. two different "Fatima"s).
/// - Mention data exists but nothing in it resolves to `entity_id` — the
///   coarse link was a false positive. Return `None` so this chunk
///   contributes nothing, rather than risk blending in the wrong entity's
///   facts.
fn entity_evidence_text(
    mentions: &[crate::mentions::SentenceMentions],
    entity_id: i64,
    whole_chunk_text: &str,
) -> Option<String> {
    if mentions.is_empty() {
        return Some(whole_chunk_text.to_string());
    }
    let matching: Vec<&str> = mentions
        .iter()
        .filter(|sm| sm.mentions.iter().any(|m| m.entity_id == entity_id))
        .map(|sm| sm.sentence.as_str())
        .collect();
    if matching.is_empty() {
        return None;
    }
    Some(matching.join(" "))
}

/// Whether merging `new` into `existing` adds anything: a field key the entity
/// lacks, or a value for a field it holds empty. The merge in `run_dream_cycle`
/// keeps existing values, so anything else only adds evidence ids.
fn fields_add_information(
    existing: &HashMap<String, crate::graph::FieldValue>,
    new: &HashMap<String, crate::graph::FieldValue>,
) -> bool {
    new.iter().any(|(k, fv)| {
        !fv.value.is_empty() && existing.get(k).is_none_or(|efv| efv.value.is_empty())
    })
}

/// Most chunks a single completion reads as evidence.
const EVIDENCE_CHUNK_CAP: usize = 20;

/// Prompt tokens a completion carries besides its evidence and the entity's
/// own text: instructions and, with an ontology, its types and predicates.
/// Used only to decide whether the next call fits the token budget; the
/// budget itself is charged the tokens the endpoint reports.
const PROMPT_OVERHEAD_TOKENS: u64 = 1500;

/// Upper estimate of the tokens one work item will cost, made before its
/// prompt is built: evidence and entity text, the fixed overhead, and the full
/// output cap. A map-reduce item (`relation_summary_mode`) makes several calls
/// and is counted as two outputs, so it is underestimated.
/// Whether a call estimated at `estimate` tokens may start, given the tokens
/// already spent or reserved by calls in flight. No budget: always.
fn fits_budget(budget: Option<u64>, committed: u64, estimate: u64) -> bool {
    budget.is_none_or(|b| committed + estimate <= b)
}

/// The estimate a call is scheduled at: once any call this cycle has returned,
/// the cycle's measured mean per call; before that, the item's static upper
/// estimate. The static one charges the full output cap and the full prompt
/// overhead, about 4× a measured NIST call (≈ 660 tokens), and with several
/// calls reserved at once it stopped a 20k budget at 16.6k. The mean keeps a
/// cycle within about one call of its budget either way.
fn call_estimate(spent: u64, calls: u64, static_estimate: u64) -> u64 {
    if calls == 0 {
        static_estimate
    } else {
        spent.div_ceil(calls)
    }
}

fn item_token_estimate(item: &WorkItem) -> u64 {
    let chars = item.evidence_text.len()
        + item.description.len()
        + item.name.len()
        + item.chunk_texts.iter().map(String::len).sum::<usize>();
    let outputs = if item.is_full_summary { 2 } else { 1 };
    crate::dream_tasks::estimate_prompt_tokens(chars)
        + PROMPT_OVERHEAD_TOKENS
        + outputs * crate::dream_tasks::DREAM_MAX_TOKENS
}

/// The chunk ids an entity's completion draws evidence from: its `evidence`
/// field when populated, else the chunk index, with the chunks already
/// consolidated for this entity (`forgotten`) removed
/// from each *before* the choice and before the cap. Filtering after the cap
/// would let an entity whose first 20 chunks were consolidated starve while
/// unread chunks remain. Empty means fall back to name search.
///
/// With nothing forgotten this is exactly the previous selection.
fn evidence_ids(node_evidence: &[i64], index: &[i64], forgotten: &HashSet<i64>) -> Vec<i64> {
    let live = |ids: &[i64]| -> Vec<i64> {
        ids.iter()
            .copied()
            .filter(|c| !forgotten.contains(c))
            .collect()
    };
    let from_evidence = live(node_evidence);
    if !from_evidence.is_empty() {
        return from_evidence;
    }
    live(index)
}

/// The (chunk, entity) pairs the capture check decides: each pair once, and
/// none already marked (a mark is never revisited).
fn capture_candidates(
    pairs: Vec<(i64, i64)>,
    marked: &HashMap<i64, HashSet<i64>>,
) -> Vec<(i64, i64)> {
    let mut seen = HashSet::new();
    pairs
        .into_iter()
        .filter(|&(cid, eid)| {
            !marked.get(&eid).is_some_and(|c| c.contains(&cid)) && seen.insert((cid, eid))
        })
        .collect()
}

/// The chunks behind `pairs`, each once in first-seen order: the check judges
/// a chunk, not a pair, so a chunk read for several entities costs one verdict.
fn judged_chunks(pairs: &[(i64, i64)]) -> Vec<i64> {
    let mut seen = HashSet::new();
    pairs
        .iter()
        .map(|&(cid, _)| cid)
        .filter(|cid| seen.insert(*cid))
        .collect()
}

/// (chunk, entity) pairs grouped by entity, entities in first-seen order, so
/// marks are written in the order the completions came back.
fn by_entity(pairs: Vec<(i64, i64)>) -> Vec<(i64, Vec<i64>)> {
    let mut out: Vec<(i64, Vec<i64>)> = Vec::new();
    for (cid, eid) in pairs {
        match out.iter_mut().find(|(e, _)| *e == eid) {
            Some((_, ids)) => ids.push(cid),
            None => out.push((eid, vec![cid])),
        }
    }
    out
}

/// Run the capture check (`crate::capture`) on `candidates` and return the
/// chunks the graph captured. A chunk whose probes or verdict could not be
/// obtained is left out: an unchecked chunk is never forgotten.
#[allow(clippy::too_many_arguments)]
async fn capture_check(
    store: &GraphStore,
    data_dir: &Path,
    tenant_id: Uuid,
    embed: &EmbedClient,
    candidates: &[(i64, i64)],
    threshold: f32,
    urls: &[String],
    model: &str,
    workers: usize,
    report: &mut DreamReport,
    cycle_errors: &mut Vec<String>,
) -> Result<HashSet<i64>> {
    use crate::capture;
    let mut captured = HashSet::new();
    if candidates.is_empty() || urls.is_empty() {
        return Ok(captured);
    }
    let mut errors: Vec<String> = Vec::new();
    let meter = Arc::new(crate::dream_tasks::LlmMeter::default());
    let sem = Arc::new(Semaphore::new(workers.max(1)));
    let ids = judged_chunks(candidates);

    // Probes: cached from an earlier cycle, or written now from the chunk text.
    let mut probes: HashMap<i64, Vec<capture::Probe>> = HashMap::new();
    let mut missing: Vec<(i64, String)> = Vec::new();
    {
        let meta = MetaStore::open(data_dir, tenant_id).context("open meta store for capture")?;
        let chunks = meta.get_chunks(&ids)?;
        for (&cid, chunk) in ids.iter().zip(chunks) {
            let cached = store
                .capture_probes(cid)?
                .and_then(|j| serde_json::from_str::<Vec<capture::Probe>>(&j).ok());
            match (cached, chunk) {
                (Some(p), _) => {
                    probes.insert(cid, p);
                }
                (None, Some(c)) => missing.push((cid, c.text)),
                (None, None) => {
                    report.chunks_capture_errors += 1;
                    errors.push(format!("capture {cid}: chunk text not found"));
                }
            }
        }
    }
    let mut tasks = tokio::task::JoinSet::new();
    for (i, (cid, text)) in missing.into_iter().enumerate() {
        let (sem, meter) = (sem.clone(), meter.clone());
        let (url, model) = (urls[i % urls.len()].clone(), model.to_string());
        tasks.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore closed");
            let p = crate::dream_tasks::LLM_METER
                .scope(meter, capture::generate_probes(&text, &url, &model))
                .await;
            (cid, p)
        });
    }
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((cid, Some(p))) => {
                store.set_capture_probes(cid, &serde_json::to_string(&p)?)?;
                probes.insert(cid, p);
            }
            Ok((cid, None)) => {
                report.chunks_capture_errors += 1;
                errors.push(format!("capture {cid}: no probes written"));
            }
            Err(e) => {
                report.chunks_capture_errors += 1;
                errors.push(format!("capture task: {e}"));
            }
        }
    }

    // Verdicts: each probe's question goes to graph-only retrieval, and the
    // judge answers from those cards alone.
    let rcfg = crate::retriever::RetrieveConfig {
        top_k: capture::CARDS_PER_PROBE,
        ..Default::default()
    };
    let mut judged: Vec<(i64, usize)> = Vec::new(); // (chunk, answered) settled without a call
    let mut tasks = tokio::task::JoinSet::new();
    for (i, &cid) in ids.iter().enumerate() {
        let Some(p) = probes.get(&cid) else {
            continue;
        };
        if p.is_empty() {
            judged.push((cid, 0));
            continue;
        }
        let mut per_probe = Vec::with_capacity(p.len());
        let mut retrieval_failed = false;
        for probe in p {
            match crate::retriever::retrieve_graph_only(&probe.question, &rcfg, embed, store).await
            {
                Ok(cards) => per_probe.push(cards.into_iter().map(|c| c.chunk_meta.text).collect()),
                Err(e) => {
                    errors.push(format!("capture {cid}: retrieval: {e}"));
                    retrieval_failed = true;
                    break;
                }
            }
        }
        if retrieval_failed {
            report.chunks_capture_errors += 1;
            continue;
        }
        let cards = capture::judge_cards(per_probe);
        if cards.is_empty() {
            judged.push((cid, 0));
            continue;
        }
        let (sem, meter, p) = (sem.clone(), meter.clone(), p.clone());
        let (url, model) = (urls[i % urls.len()].clone(), model.to_string());
        tasks.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore closed");
            let answers = crate::dream_tasks::LLM_METER
                .scope(meter, capture::judge(&p, &cards, &url, &model))
                .await;
            (cid, answers.map(|a| capture::answered(&p, &a)))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((cid, Some(n))) => judged.push((cid, n)),
            Ok((cid, None)) => {
                report.chunks_capture_errors += 1;
                errors.push(format!("capture {cid}: no verdict"));
            }
            Err(e) => {
                report.chunks_capture_errors += 1;
                errors.push(format!("capture task: {e}"));
            }
        }
    }
    for (cid, answered) in judged {
        let n = probes.get(&cid).map_or(0, Vec::len);
        report.chunks_capture_checked += 1;
        report.capture_probes += n;
        report.capture_probes_answered += answered;
        store.record_capture(cid, report.cycle, answered)?;
        if capture::chunk_captured(n, answered, threshold) {
            captured.insert(cid);
        } else {
            report.chunks_capture_failed += 1;
        }
    }
    report.capture_prompt_tokens = meter.prompt_tokens.load(Ordering::Relaxed);
    report.capture_completion_tokens = meter.completion_tokens.load(Ordering::Relaxed);
    report.capture_calls = meter.calls.load(Ordering::Relaxed);
    if capture::errors_fail_cycle(errors.len(), ids.len()) {
        cycle_errors.extend(errors);
    } else {
        report.capture_warnings = errors;
    }
    Ok(captured)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_dream_cycle(
    data_dir: &Path,
    tenant_id: Uuid,
    embed: &EmbedClient,
    cfg: &DreamConfig,
    inference_urls: &[String],
    model: &str,
    progress: Option<impl Fn(usize, usize, &str)>,
) -> Result<DreamReport> {
    let started = std::time::Instant::now();
    let mut cycle_errors: Vec<String> = Vec::new();
    let mut report = DreamReport {
        timestamp: chrono::Utc::now().to_rfc3339(),
        duration_secs: 0.0,
        entities_type_completed: 0,
        entities_summary_completed: 0,
        entities_relations_added: 0,
        entities_merged: 0,
        entities_pruned: 0,
        score_before: 0.0,
        score_after: 0.0,
        cycle_errors: vec![],
        cycle: 0,
        chunks_marked: 0,
        chunk_entity_marks: 0,
        chunks_consumed_rejected: 0,
        chunks_processed_total: 0,
        chunks_total: 0,
        entities_evidence_capped: 0,
        entities_skipped_forgotten: 0,
        llm_prompt_tokens: 0,
        llm_completion_tokens: 0,
        llm_calls: 0,
        llm_calls_without_usage: 0,
        token_budget: cfg.token_budget,
        items_deferred_by_budget: 0,
        capture_threshold: cfg.capture_threshold,
        chunks_capture_checked: 0,
        chunks_capture_failed: 0,
        chunks_capture_errors: 0,
        capture_probes: 0,
        capture_probes_answered: 0,
        capture_prompt_tokens: 0,
        capture_completion_tokens: 0,
        capture_calls: 0,
        capture_warnings: vec![],
    };

    // ── Step 1: Score, collect work items ────────────────────────────────────
    let (work_items, document_titles, doc_context_line) = {
        // Open MetaStore inside this block so it is dropped before the LLM
        // fan-out — prevents "Database already open" errors if another command
        // (e.g. alias-scan) runs concurrently against the same KB.
        let meta = MetaStore::open(data_dir, tenant_id).context("open meta store for scoring")?;
        let store = GraphStore::open(data_dir, tenant_id).context("open graph for scoring")?;
        report.cycle = store
            .bump_dream_cycle_count()
            .context("record dream cycle")?;
        // Under `forget`, each entity is denied only the chunks already
        // consolidated for it; a chunk read for one entity stays open to the rest.
        let forgotten_by_entity: HashMap<i64, HashSet<i64>> = if cfg.forget {
            store
                .processed_by_entity()
                .context("read processed marks")?
        } else {
            HashMap::new()
        };
        let no_marks = HashSet::new();
        let document_titles = store.get_document_titles();
        let doc_meta = store.get_doc_metadata();
        let doc_context_line: Option<String> = if doc_meta.is_empty() {
            None
        } else {
            let schema = crate::doc_schema::DocSchema {
                metadata: doc_meta.clone(),
                document_title: document_titles.first().cloned(),
                ..Default::default()
            };
            schema.context_line()
        };
        // Build a set of entity names that have a special document role (author, narrator).
        let doc_role_entities: std::collections::HashMap<String, String> = {
            let mut m = std::collections::HashMap::new();
            if let Some(author) = doc_meta.get("author") {
                m.insert(
                    crate::graph::normalize_name(author),
                    "author of this document".to_string(),
                );
            }
            m
        };
        let health = score_graph(&store);
        report.score_before = health.overall;
        let mut items: Vec<WorkItem> = Vec::new();
        let budget = cfg.max_completions_per_cycle;

        // Build a name-search fallback index: (chunk_id, original_text, lowercase_text).
        // Stores the full text so evidence can be built directly without a second
        // get_chunks() call (which proved unreliable for fallback IDs in testing).
        let fallback_chunks: Vec<(i64, String, String)> = meta
            .all_chunks()
            .unwrap_or_default()
            .into_iter()
            .map(|(id, m)| (id, m.text.clone(), m.text.to_lowercase()))
            .collect();
        report.chunks_total = fallback_chunks.len();

        // Priority order: Unknown type first, then thin summary, then missing relations.
        // In relation_summary_mode this cross-cutting criterion replaces the score
        // threshold entirely: every entity with >=1 relation. No "skip seeded
        // entities" filter here — extraction_confidence turned out to be the wrong
        // signal for that (it defaults to 1.0 for ordinary confidently-extracted
        // entities too — 1462/1536 entities on a real D6 rebuild carried it, vs only
        // 77 actually seeded from the YAML — so filtering on it excluded nearly the
        // whole graph, not just curated ground truth). Protection against
        // overwriting a good existing description instead happens in
        // `dream_tasks::run_full_summary_task`, which only replaces it if the new
        // one clears the same tier/length improvement gate every other task uses.
        // Sorted by relation count descending so the most well-connected entities
        // are covered first within the budget.
        let candidate_ids: Vec<i64> = if cfg.relation_summary_mode {
            let mut ids: Vec<(i64, usize)> = store
                .all_entities()
                .map(|n| (n.id, store.neighbors_of(n.id).len()))
                .filter(|(_, degree)| *degree >= 1)
                .collect();
            ids.sort_by(|a, b| b.1.cmp(&a.1));
            ids.into_iter().map(|(id, _)| id).collect()
        } else {
            let mut scored: Vec<_> = health
                .entity_scores
                .iter()
                .filter(|s| s.overall < cfg.completeness_threshold)
                .collect();
            scored.sort_by(|a, b| a.overall.partial_cmp(&b.overall).unwrap());
            scored.into_iter().map(|s| s.entity_id).collect()
        };

        // The budget counts completions actually dispatched, not candidates
        // looked at. Taking `budget` candidates up front let candidates with no
        // usable evidence spend it — and under `forget`, where the lowest-scoring
        // entities are the first to run out of unread chunks, that would shrink
        // every later cycle for reasons unrelated to what forgetting removes.
        for entity_id in candidate_ids.iter().copied() {
            if items.len() >= budget {
                break;
            }
            let forgotten = forgotten_by_entity.get(&entity_id).unwrap_or(&no_marks);
            let node = match store.get_entity(entity_id) {
                Some(n) => n,
                None => continue,
            };

            if cfg.relation_summary_mode {
                // Map-reduce mode: fetch every associated chunk, uncapped, as
                // individual texts rather than one joined-and-truncated string.
                let all_ids = store.chunks_for_entity(entity_id);
                let ids: Vec<i64> = all_ids
                    .iter()
                    .copied()
                    .filter(|c| !forgotten.contains(c))
                    .collect();
                if ids.is_empty() {
                    if !all_ids.is_empty() {
                        report.entities_skipped_forgotten += 1;
                    }
                    continue; // no text evidence — nothing to summarize
                }
                let chunks = meta.get_chunks(&ids)?;
                // The coarse entity_chunk link ("this chunk mentions this
                // entity") comes straight from the per-chunk LLM extraction
                // call with no cross-chunk disambiguation — two different
                // people sharing a bare first name (e.g. two different
                // "Fatima"s) can both resolve to the same entity_id there,
                // wiring an unrelated chunk into this entity's evidence.
                // Narrow each chunk down using chunk_mentions where available
                // — see entity_evidence_text() for the exact fallback rules.
                let read: Vec<(i64, String)> = ids
                    .iter()
                    .zip(chunks.iter())
                    .filter_map(|(&cid, c)| {
                        let c = c.as_ref()?;
                        let mentions = store.get_chunk_mentions(cid);
                        let text = entity_evidence_text(&mentions, entity_id, &c.text)?;
                        let mut s = String::new();
                        if let Some(ref sec) = c.section_name {
                            s.push_str(&format!("[Section: {sec}]\n"));
                        }
                        if let Some(ref note) = c.section_note {
                            s.push_str(&format!("[Note: {note}]\n"));
                        }
                        s.push_str(&text);
                        Some((cid, s))
                    })
                    .collect();
                let (consumed, chunk_texts): (Vec<i64>, Vec<String>) = read.into_iter().unzip();
                if chunk_texts.is_empty() {
                    continue;
                }
                items.push(WorkItem {
                    entity_id,
                    name: node.name.clone(),
                    entity_type: node.entity_type.clone(),
                    schema_type: node.schema_type.clone(),
                    description: node.description.clone(),
                    evidence_text: String::new(),
                    mention_count: node.mention_count,
                    chunk_count: ids.len(),
                    consumed_chunk_ids: consumed,
                    evidence_chunk_ids: ids,
                    chunk_texts,
                    is_full_summary: true,
                });
                continue;
            }

            // Use evidence field (all known chunks) when populated; fall back to index
            // lookup; then fall back to name-search across all MetaStore chunks.
            // The fallback path builds evidence_text directly from the stored text
            // to avoid a second get_chunks() lookup (which can miss fallback IDs).
            let name_lower_for_fallback = node.name.to_lowercase();
            let ids = evidence_ids(
                &node.evidence,
                store.chunks_for_entity(entity_id),
                forgotten,
            );
            let (chunk_ids, consumed, evidence_text): (Vec<i64>, Vec<i64>, String) = if !ids
                .is_empty()
            {
                let fetch_limit = ids.len().min(EVIDENCE_CHUNK_CAP);
                if ids.len() > EVIDENCE_CHUNK_CAP {
                    report.entities_evidence_capped += 1;
                }
                let chunks = meta.get_chunks(&ids[..fetch_limit])?;
                // Only chunks whose text the completion actually reads can be consolidated.
                let consumed: Vec<i64> = ids[..fetch_limit]
                    .iter()
                    .zip(chunks.iter())
                    .filter(|(_, c)| c.is_some())
                    .map(|(&id, _)| id)
                    .collect();
                let text = chunks
                    .iter()
                    .flatten()
                    .map(|c| {
                        let mut s = String::new();
                        if let Some(ref sec) = c.section_name {
                            s.push_str(&format!("[Section: {sec}]\n"));
                        }
                        if let Some(ref note) = c.section_note {
                            s.push_str(&format!("[Note: {note}]\n"));
                        }
                        s.push_str(&c.text);
                        s
                    })
                    .collect::<Vec<_>>()
                    .join("\n---\n");
                (ids, consumed, text)
            } else {
                // An entity whose linked chunks have all been consolidated for it is done:
                // under `forget` it must not fall through to name search, which
                // retain never uses for linked entities and which can pick up a
                // different entity of the same name.
                if cfg.forget
                    && (!node.evidence.is_empty() || !store.chunks_for_entity(entity_id).is_empty())
                {
                    report.entities_skipped_forgotten += 1;
                    continue;
                }
                // Name-search fallback: find chunks containing the entity name.
                // Text is taken directly from the index to avoid a second DB lookup.
                if name_lower_for_fallback.len() < 4 {
                    continue; // too short to search reliably
                }
                let matches: Vec<&(i64, String, String)> = fallback_chunks
                    .iter()
                    .filter(|(id, _, lower)| {
                        !forgotten.contains(id) && lower.contains(name_lower_for_fallback.as_str())
                    })
                    .take(10)
                    .collect();
                if matches.is_empty() {
                    continue; // zombie — no text evidence anywhere
                }
                let ids: Vec<i64> = matches.iter().map(|(id, _, _)| *id).collect();
                let text = matches
                    .iter()
                    .map(|(_, orig, _)| orig.as_str())
                    .collect::<Vec<_>>()
                    .join("\n---\n");
                (ids.clone(), ids, text)
            };
            if chunk_ids.is_empty() || evidence_text.is_empty() {
                continue;
            }

            // Prepend a document-role note for entities named in doc metadata
            // (e.g. the author) so the LLM knows their significance even when
            // the source text only uses first-person pronouns.
            let norm = crate::graph::normalize_name(&node.name);
            let evidence_text = if let Some(role) = doc_role_entities.get(&norm) {
                let ctx = doc_context_line.as_deref().unwrap_or("");
                format!(
                    "[Document role: This entity is the {role}. Document: {ctx}]\n---\n{evidence_text}"
                )
            } else {
                evidence_text
            };

            items.push(WorkItem {
                entity_id,
                name: node.name.clone(),
                entity_type: node.entity_type.clone(),
                schema_type: node.schema_type.clone(),
                description: node.description.clone(),
                evidence_text,
                mention_count: node.mention_count,
                chunk_count: chunk_ids.len(),
                consumed_chunk_ids: consumed,
                evidence_chunk_ids: chunk_ids,
                chunk_texts: vec![],
                is_full_summary: false,
            });
        }
        (items, document_titles, doc_context_line)
    }; // GraphStore dropped here

    let total = work_items.len();
    if total == 0 {
        // Nothing to do — still score and return.
        let store = GraphStore::open(data_dir, tenant_id).context("open graph for final score")?;
        report.score_after = score_graph(&store).overall;
        report.chunks_processed_total = store.processed_count().unwrap_or(0);
        report.duration_secs = started.elapsed().as_secs_f64();
        return Ok(report);
    }

    let consumed_by_entity: HashMap<i64, Vec<i64>> = work_items
        .iter()
        .map(|w| (w.entity_id, w.consumed_chunk_ids.clone()))
        .collect();

    // ── Step 2–4: Fan-out LLM completions ────────────────────────────────────
    let urls = Arc::new(inference_urls.to_vec());
    let url_counter = Arc::new(AtomicUsize::new(0));
    let sem = Arc::new(Semaphore::new(cfg.workers.max(1)));
    // Channel capacity = total work items so tasks never block on send before the
    // receiver loop starts (bounded smaller capacity → deadlock when channel fills
    // while the spawning loop still holds all semaphore permits).
    let (tx, mut rx) = mpsc::channel::<Result<EntityCompletion>>(total.max(1));
    let model_str = model.to_string();
    let document_titles = Arc::new(document_titles);
    let doc_context_arc = Arc::new(doc_context_line);
    // With an ontology, every entity is completed from it (one prompt built
    // from the KB's types, fields and predicates); without one, the compiled
    // schema-type templates below are used unchanged.
    let ontology = Arc::new(
        GraphStore::open(data_dir, tenant_id)
            .context("open graph for ontology")?
            .ontology()
            .filter(|o| !o.is_empty())
            .cloned(),
    );
    if let Some(o) = ontology.as_ref() {
        tracing::info!(
            "dream completions driven by KB ontology '{}'",
            o.ontology.name
        );
    }

    let no_rel = cfg.no_relations;
    // Compute accounting: every completion task runs inside this meter's scope,
    // and `reserved` holds the estimates of calls in flight. A permit is only
    // granted once an earlier call has finished, so the check below sees that
    // call's actual tokens, not its estimate.
    let meter = Arc::new(crate::dream_tasks::LlmMeter::default());
    let reserved = Arc::new(AtomicU64::new(0));
    let mut scheduled = 0usize;
    for item in work_items {
        let permit = sem.clone().acquire_owned().await.expect("semaphore closed");
        let estimate = call_estimate(
            meter.spent(),
            meter.calls.load(Ordering::Relaxed),
            item_token_estimate(&item),
        );
        if !fits_budget(
            cfg.token_budget,
            meter.spent() + reserved.load(Ordering::Relaxed),
            estimate,
        ) {
            report.items_deferred_by_budget = total - scheduled;
            break;
        }
        scheduled += 1;
        reserved.fetch_add(estimate, Ordering::Relaxed);
        let tx = tx.clone();
        let urls = urls.clone();
        let url_counter = url_counter.clone();
        let model = model_str.clone();
        let doc_titles = document_titles.clone();
        let doc_ctx = doc_context_arc.clone();
        let ontology = ontology.clone();
        let task_meter = meter.clone();
        let task_reserved = reserved.clone();

        let body = async move {
            let idx = url_counter.fetch_add(1, Ordering::Relaxed) % urls.len().max(1);
            let url = &urls[idx % urls.len()];

            if item.is_full_summary {
                // Map-reduce mode: needs individual chunk texts for batching, not
                // one joined-and-truncated evidence_text string, so it bypasses
                // the normal schema-type task dispatch entirely.
                let result = crate::dream_tasks::run_full_summary_task(
                    item.entity_id,
                    &item.name,
                    &item.description,
                    &item.chunk_texts,
                    url,
                    &model,
                )
                .await;
                let _ = tx.send(Ok(result)).await;
                return;
            }

            // Prefer the stored schema_type; fall back to the static map so
            // "Person" entities without a schema_type field still get the
            // Biography task rather than the General task.
            let resolved_st = item
                .schema_type
                .as_deref()
                .or_else(|| crate::scorer::schema_type_for(&item.entity_type));
            let kind = crate::dream_tasks::task_for_schema_type(resolved_st);
            // Prepend document context to every task so the LLM knows what
            // document it is working with (author, subject, year).
            let evidence_with_ctx = match doc_ctx.as_ref() {
                Some(ctx) if !item.evidence_text.starts_with("[Document role:") => {
                    format!("[Document context: {ctx}]\n---\n{}", item.evidence_text)
                }
                _ => item.evidence_text.clone(),
            };
            if let Some(ont) = ontology.as_ref() {
                let result = crate::dream_tasks::run_ontology_task(
                    ont,
                    item.entity_id,
                    &item.name,
                    &item.entity_type,
                    &item.description,
                    &evidence_with_ctx,
                    url,
                    &model,
                    &doc_titles,
                    &item.evidence_chunk_ids,
                    no_rel,
                )
                .await;
                let _ = tx.send(Ok(result)).await;
                return;
            }
            let result = crate::dream_tasks::run_task(
                kind,
                item.entity_id,
                &item.name,
                &item.entity_type,
                &item.description,
                &evidence_with_ctx,
                url,
                &model,
                item.mention_count,
                item.chunk_count,
                &doc_titles,
                &item.evidence_chunk_ids,
                no_rel,
            )
            .await;
            let _ = tx.send(Ok(result)).await;
        };
        tokio::spawn(async move {
            crate::dream_tasks::LLM_METER.scope(task_meter, body).await;
            // Release the estimate before the permit, so the next check sees
            // this call's actual tokens and nothing of its reservation.
            task_reserved.fetch_sub(estimate, Ordering::Relaxed);
            drop(permit);
        });
    }
    drop(tx);

    let mut completions: Vec<EntityCompletion> = Vec::new();
    let mut done = 0usize;
    while let Some(res) = rx.recv().await {
        done += 1;
        if let Some(ref cb) = progress {
            cb(done, scheduled, "completing");
        }
        match res {
            Ok(c) => completions.push(c),
            Err(e) => cycle_errors.push(e.to_string()),
        }
    }
    // Every task has sent its result, so every metered call has been counted.
    report.llm_prompt_tokens = meter.prompt_tokens.load(Ordering::Relaxed);
    report.llm_completion_tokens = meter.completion_tokens.load(Ordering::Relaxed);
    report.llm_calls = meter.calls.load(Ordering::Relaxed);
    report.llm_calls_without_usage = meter.calls_without_usage.load(Ordering::Relaxed);

    // ── Step 5: Write completions to GraphStore ───────────────────────────────
    {
        let mut store = GraphStore::open(data_dir, tenant_id).context("open graph for writes")?;

        let mut accepted: HashSet<i64> = HashSet::new();
        for completion in &completions {
            let eid = completion.entity_id;

            // Type completion
            if let Some(ref st) = completion.schema_type {
                if store
                    .get_entity(eid)
                    .and_then(|n| n.schema_type.as_ref())
                    .is_none()
                {
                    if let Err(e) = store.set_schema_type(eid, st) {
                        cycle_errors.push(format!("set_schema_type {eid}: {e}"));
                    } else {
                        report.entities_type_completed += 1;
                        accepted.insert(eid);
                    }
                }
            }

            // Field completion — merge structured fields, recompute description, re-embed
            let has_new_fields = !completion.fields.is_empty();
            let has_new_desc = completion.description.is_some();
            if has_new_fields || has_new_desc {
                if let Some(mut node) = store.get_entity(eid).cloned() {
                    let fields_add = fields_add_information(&node.fields, &completion.fields);
                    let desc_before = node.description.clone();
                    // Merge new fields into the node, then recompute description.
                    for (key, fv) in &completion.fields {
                        node.fields
                            .entry(key.clone())
                            .and_modify(|efv| {
                                for &cid in &fv.evidence_chunk_ids {
                                    efv.add_evidence(cid);
                                }
                                if efv.value.is_empty() && !fv.value.is_empty() {
                                    efv.value.clone_from(&fv.value);
                                }
                            })
                            .or_insert_with(|| fv.clone());
                    }
                    let computed =
                        description_from_fields(&node.name, &node.entity_type, &node.fields);
                    let new_desc = if completion.force_description {
                        // Full-chunk map-reduce summary: takes precedence over both
                        // the normal field-derived description and the incremental
                        // tier-improvement gate, since the whole point is a
                        // comprehensive resummarization grounded in every chunk.
                        completion
                            .description
                            .clone()
                            .unwrap_or_else(|| node.description.clone())
                    } else if !computed.is_empty() {
                        // Keep the prose, refresh the field summary line.
                        crate::graph::field_completion_description(
                            &node.description,
                            completion.description.as_deref(),
                            &node.name,
                            &computed,
                        )
                    } else if let Some(ref d) = completion.description {
                        d.clone()
                    } else {
                        node.description.clone()
                    };
                    let embed_text = crate::graph::GraphStore::entity_embed_text(
                        &node.name,
                        &node.aliases,
                        &new_desc,
                    );
                    let updated_desc_changed = new_desc != desc_before;
                    match embed.embed_batch(&[embed_text.as_str()]).await {
                        Ok(embs) if !embs.is_empty() => {
                            let updated = crate::graph::EntityNode {
                                description: new_desc,
                                embedding: embs.into_iter().next().unwrap(),
                                schema_type: completion
                                    .schema_type
                                    .clone()
                                    .or(node.schema_type.clone()),
                                ..node
                            };
                            if let Err(e) = store.upsert_entity(updated) {
                                cycle_errors.push(format!("upsert fields {eid}: {e}"));
                            } else {
                                report.entities_summary_completed += 1;
                                // Consolidation means the graph learned something: a
                                // re-statement of fields it already holds marks nothing.
                                if fields_add || updated_desc_changed {
                                    accepted.insert(eid);
                                }
                            }
                        }
                        Err(e) => cycle_errors.push(format!("embed {eid}: {e}")),
                        _ => {}
                    }
                }
            }

            // Relation completion — only add if both endpoints exist in graph. Under
            // --no-relations nothing is added, whichever task produced the completion:
            // the typed tasks in dream_tasks.rs parse relations without seeing the flag.
            for (rel_type, target_name) in relations_to_add(cfg.no_relations, &completion.relations)
            {
                let dst_id = match store
                    .find_by_name(target_name)
                    .or_else(|| store.find_by_name_normalized(target_name))
                {
                    Some(n) => n.id,
                    None => continue, // reject hallucinated targets
                };
                let is_new = !store
                    .neighbors_of(eid)
                    .iter()
                    .any(|(n, t, _)| *n == dst_id && t == rel_type);
                // Use ALL evidence chunks so strength reflects how well-evidenced the entity is.
                // Relations added by dream cycle inherit the entity's text support (not just one chunk).
                let evidence_chunks: Vec<i64> = store.chunks_for_entity(eid).to_vec();
                let chunks_to_use: &[i64] = if evidence_chunks.is_empty() {
                    &[0]
                } else {
                    &evidence_chunks
                };
                let mut upsert_ok = false;
                for &cid in chunks_to_use {
                    match store.upsert_relation(eid, dst_id, rel_type, cid) {
                        Ok(()) => {
                            upsert_ok = true;
                        }
                        Err(e) => {
                            cycle_errors.push(format!("upsert_relation {eid}→{dst_id}: {e}"));
                        }
                    }
                }
                if upsert_ok {
                    report.entities_relations_added += 1;
                    if is_new {
                        accepted.insert(eid);
                    }
                }
            }
        }

        // ── Consolidation marks ──────────────────────────────────────────────
        // A chunk counts as consolidated once a completion that read it wrote
        // something to the graph. Completions that wrote nothing leave their
        // chunks unmarked: nothing was transferred, so nothing may be forgotten.
        // With the capture check on, the graph must also answer what the chunk
        // says before it is marked.
        let mut candidates: Vec<(i64, i64)> = Vec::new();
        for completion in &completions {
            let eid = completion.entity_id;
            let Some(ids) = consumed_by_entity.get(&eid) else {
                continue;
            };
            if accepted.contains(&eid) {
                candidates.extend(ids.iter().map(|&cid| (cid, eid)));
            } else {
                report.chunks_consumed_rejected += ids.len();
            }
        }
        let candidates = match cfg.capture_threshold {
            None => candidates,
            Some(threshold) => {
                let marked = store
                    .processed_by_entity()
                    .context("read processed marks")?;
                let unmarked = capture_candidates(candidates, &marked);
                let captured = capture_check(
                    &store,
                    data_dir,
                    tenant_id,
                    embed,
                    &unmarked,
                    threshold,
                    &urls,
                    &model_str,
                    cfg.workers,
                    &mut report,
                    &mut cycle_errors,
                )
                .await?;
                unmarked
                    .into_iter()
                    .filter(|(cid, _)| captured.contains(cid))
                    .collect()
            }
        };
        let consolidated_before = store.processed_count().unwrap_or(0);
        for (eid, ids) in by_entity(candidates) {
            match store.mark_chunks_processed(&ids, report.cycle, eid) {
                Ok(n) => report.chunk_entity_marks += n,
                Err(e) => cycle_errors.push(format!("mark processed {eid}: {e}")),
            }
        }
        report.chunks_processed_total = store.processed_count().unwrap_or(0);
        report.chunks_marked = report
            .chunks_processed_total
            .saturating_sub(consolidated_before);

        // ── Guard: a cycle that completed nothing must not still mutate ──────
        //
        // Every failure path in `complete_entity` returns an empty completion,
        // so a cycle whose LLM calls all failed looks identical to one where
        // the graph needed no work — and then proceeds to dedup, prune and
        // sanitize anyway. Observed on D6: a cycle that made zero completions
        // (unreachable endpoint) still merged 5 entities and destroyed 14 of
        // 237 relations, 6% of the graph, in 0.4 seconds. Left looping
        // unattended that erases a seeded family tree.
        //
        // Destructive steps are only safe when the cycle actually did
        // something. If nothing completed *and* something failed, stop here
        // and report rather than eroding the graph on a dead endpoint.
        let completed_anything = report.entities_type_completed > 0
            || report.entities_summary_completed > 0
            || report.entities_relations_added > 0;
        // Count completions that failed rather than legitimately had nothing to
        // add. `cycle_errors` alone is not enough: a completion that times out
        // is caught inside `complete_entity` and never reaches it, which is
        // exactly the case this guard exists for.
        let failed: Vec<&str> = completions
            .iter()
            .filter_map(|c| c.failure.as_deref())
            .collect();
        if !completed_anything && (!failed.is_empty() || !cycle_errors.is_empty()) {
            for reason in failed.iter().take(3) {
                tracing::warn!(reason, "dream: completion failure");
            }
            tracing::warn!(
                failed = failed.len(),
                errors = cycle_errors.len(),
                "dream: no completions succeeded — skipping dedup/prune/sanitize \
                 so a dead endpoint cannot erode the graph"
            );
            cycle_errors.extend(failed.iter().map(|r| format!("completion: {r}")));
            report.score_after = report.score_before;
            report.duration_secs = started.elapsed().as_secs_f64();
            report.cycle_errors = cycle_errors;
            return Ok(report);
        }

        // ── Step 6: Auto-merge near-duplicates ────────────────────────────────
        if let Some(ref cb) = progress {
            cb(0, 0, "deduplicating");
        }
        let exact = store.find_dedup_candidates_exact();
        let fuzzy = store.find_dedup_candidates(cfg.dedup_threshold);
        // Tier 3: structural name patterns — auto-merge honorific and subset only;
        // fuzzy (edit-distance) candidates are shown in `graph dedup` for human review.
        // Tier 4 (neighbour containment) is display-only in `graph dedup` — too noisy
        // for unattended auto-merge in memoir-style texts where co-occurrence is high.
        let name_struct = store.find_dedup_candidates_name_structure();
        // Only auto-merge "honorific" candidates from tier 3.
        // "subset" and "fuzzy" require human review in `graph dedup` because subset
        // matches like "Cape Town" → "University of Cape Town" can destroy real entities.
        let merge_pairs: Vec<(i64, i64)> = exact
            .into_iter()
            .chain(fuzzy.into_iter().map(|(a, b, _)| (a, b)))
            .chain(
                name_struct
                    .into_iter()
                    .filter(|(_, _, reason)| *reason == "honorific")
                    .map(|(a, b, _)| (a, b)),
            )
            .collect();

        for (alias_id, canonical_id) in &merge_pairs {
            match store.merge_entity_into(*alias_id, *canonical_id) {
                Ok(_) => report.entities_merged += 1,
                Err(e) => cycle_errors.push(format!("merge {alias_id}→{canonical_id}: {e}")),
            }
        }
        if !merge_pairs.is_empty() {
            store.rebuild_in_memory().ok();
        }

        // ── Step 7: Prune zombies ─────────────────────────────────────────────
        if let Some(ref cb) = progress {
            cb(0, 0, "pruning");
        }
        let zombie_ids: Vec<i64> = store
            .all_entities()
            .filter(|n| {
                n.mention_count <= 1
                    && store.neighbors_of(n.id).is_empty()
                    && store.chunks_for_entity(n.id).is_empty()
                    && {
                        let neighbor_rels: Vec<String> = vec![];
                        crate::scorer::score_entity_with(n, &neighbor_rels, store.ontology())
                            .overall
                            < cfg.prune_threshold
                    }
            })
            .map(|n| n.id)
            .collect();

        for eid in &zombie_ids {
            match store.delete_entity(*eid) {
                Ok(_) => report.entities_pruned += 1,
                Err(e) => cycle_errors.push(format!("delete_entity {eid}: {e}")),
            }
        }
        if !zombie_ids.is_empty() {
            store.rebuild_in_memory().ok();
        }

        // ── Step 8: Relation integrity pass ──────────────────────────────────
        // Runs every cycle to prevent hallucinated relations from accumulating:
        //   - removes familial relations where either endpoint is not a Person
        //   - removes same-gender spouse_of pairs (LLM confuses "associated" with "married")
        //   - adds missing logical inverses (parent_of ↔ child_of)
        //   - recomputes relation strength from shared-evidence-chunk co-occurrence
        if let Some(ref cb) = progress {
            cb(0, 0, "sanitizing relations");
        }
        match store.sanitize_relations() {
            Ok((removed, _added, _recomputed, gendered)) => {
                if removed > 0 || gendered > 0 {
                    tracing::debug!("sanitize: removed={removed} gendered={gendered}");
                }
            }
            Err(e) => cycle_errors.push(format!("sanitize_relations: {e}")),
        }

        // ── Step 9: Final score ───────────────────────────────────────────────
        report.score_after = score_graph(&store).overall;
    }

    report.duration_secs = started.elapsed().as_secs_f64();
    report.cycle_errors = cycle_errors;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mentions::{MentionKind, MentionSpan, SentenceMentions};

    /// Regression: typed dream tasks returned relations under `--no-relations`, and the
    /// cycle wrote them.
    #[test]
    fn cycle_writes_no_relations_under_no_relations() {
        let rels = vec![("located_in".to_string(), "Somewhere".to_string())];
        assert!(relations_to_add(true, &rels).is_empty());
        assert_eq!(relations_to_add(false, &rels), rels.as_slice());
    }

    /// Regression: `--no-relations` changed only the prompt, and relations the model
    /// returned anyway were still added to the graph.
    #[test]
    fn no_relations_drops_proposed_relations() {
        let proposed = || {
            vec![
                CompletionRelation {
                    relation_type: RELATION_TYPES[0].to_string(),
                    target: "Target Entity".to_string(),
                },
                CompletionRelation {
                    relation_type: "not_a_relation_type".to_string(),
                    target: "Target Entity".to_string(),
                },
                CompletionRelation {
                    relation_type: RELATION_TYPES[0].to_string(),
                    target: String::new(),
                },
            ]
        };
        assert!(accepted_relations(proposed(), true).is_empty());
        assert_eq!(
            accepted_relations(proposed(), false),
            vec![(RELATION_TYPES[0].to_string(), "Target Entity".to_string())]
        );
    }

    #[test]
    fn token_budget_admits_calls_until_the_next_would_pass_it() {
        assert!(fits_budget(None, u64::MAX / 2, u64::MAX / 2));
        assert!(fits_budget(Some(10_000), 0, 3_000));
        assert!(fits_budget(Some(10_000), 7_000, 3_000)); // lands exactly on it
        assert!(!fits_budget(Some(10_000), 7_001, 3_000));
        // A single call larger than the whole budget never starts.
        assert!(!fits_budget(Some(1_000), 0, 2_200));
    }

    #[test]
    fn calls_are_estimated_at_the_measured_mean_once_one_has_returned() {
        assert_eq!(call_estimate(0, 0, 2_500), 2_500);
        assert_eq!(call_estimate(16_566, 25, 2_500), 663);
    }

    #[test]
    fn item_estimate_is_evidence_plus_overhead_plus_the_output_cap() {
        let item = WorkItem {
            entity_id: 1,
            name: "abcd".into(),
            entity_type: "Person".into(),
            schema_type: None,
            description: "x".repeat(396),
            evidence_text: "y".repeat(4_000),
            mention_count: 1,
            chunk_count: 1,
            evidence_chunk_ids: vec![1],
            consumed_chunk_ids: vec![1],
            chunk_texts: vec![],
            is_full_summary: false,
        };
        // (4 + 396 + 4000) / 4 = 1100 prompt tokens.
        assert_eq!(
            item_token_estimate(&item),
            1_100 + PROMPT_OVERHEAD_TOKENS + crate::dream_tasks::DREAM_MAX_TOKENS
        );
    }

    /// A `null` field parses as empty instead of rejecting the completion.
    #[test]
    fn completion_payload_reads_null_as_empty() {
        let raw = format!(
            r#"{{"schema_type":null,"description":null,"relations":[
                {{"type":"{rt}","target":null}},
                {{"type":null,"target":"Target Entity"}},
                {{"type":"{rt}","target":"Target Entity"}}]}}"#,
            rt = RELATION_TYPES[0]
        );
        let p: CompletionPayload = serde_json::from_str(&raw).unwrap();
        assert!(p.schema_type.is_empty() && p.description.is_empty());
        assert_eq!(
            accepted_relations(p.relations, false),
            vec![(RELATION_TYPES[0].to_string(), "Target Entity".to_string())]
        );
        let p: CompletionPayload =
            serde_json::from_str(r#"{"schema_type":null,"description":null,"relations":null}"#)
                .unwrap();
        assert!(p.relations.is_empty());
    }

    fn set(ids: &[i64]) -> HashSet<i64> {
        ids.iter().copied().collect()
    }

    /// With nothing forgotten the selection is exactly the pre-forgetting one:
    /// the evidence field when populated, else the chunk index.
    #[test]
    fn capture_candidates_skip_marked_pairs_and_judge_each_chunk_once() {
        let marked: HashMap<i64, HashSet<i64>> = [(10, set(&[2]))].into_iter().collect();
        let pairs = vec![(1, 10), (2, 10), (2, 11), (1, 11), (1, 10)];
        let unmarked = capture_candidates(pairs, &marked);
        assert_eq!(
            unmarked,
            vec![(1, 10), (2, 11), (1, 11)],
            "chunk 2 is marked for entity 10 only; it is still open for entity 11"
        );
        assert_eq!(judged_chunks(&unmarked), vec![1, 2]);
    }

    #[test]
    fn marks_are_grouped_by_entity_in_completion_order() {
        let pairs = vec![(1, 10), (3, 11), (2, 10), (4, 12)];
        assert_eq!(
            by_entity(pairs),
            vec![(10, vec![1, 2]), (11, vec![3]), (12, vec![4])]
        );
    }

    #[test]
    fn evidence_ids_unchanged_when_nothing_forgotten() {
        let none = HashSet::new();
        assert_eq!(evidence_ids(&[1, 2], &[3, 4], &none), vec![1, 2]);
        assert_eq!(evidence_ids(&[], &[3, 4], &none), vec![3, 4]);
        assert!(evidence_ids(&[], &[], &none).is_empty());
    }

    #[test]
    fn evidence_ids_withholds_forgotten_chunks() {
        assert_eq!(evidence_ids(&[1, 2, 3], &[], &set(&[2])), vec![1, 3]);
        // Evidence field fully consolidated: fall through to the index.
        assert_eq!(evidence_ids(&[1, 2], &[2, 5], &set(&[1, 2])), vec![5]);
        // Everything consolidated: empty, so the caller falls back to name search.
        assert!(evidence_ids(&[1], &[1], &set(&[1])).is_empty());
    }

    /// Regression guard for the order of filter and cap: an entity with more
    /// than the cap's worth of chunks whose first `EVIDENCE_CHUNK_CAP` are
    /// consolidated must see the next ones, not nothing.
    #[test]
    fn forgetting_filters_before_the_evidence_cap() {
        let all: Vec<i64> = (0..30).collect();
        let first: Vec<i64> = (0..EVIDENCE_CHUNK_CAP as i64).collect();
        let ids = evidence_ids(&all, &[], &set(&first));
        let consumed = &ids[..ids.len().min(EVIDENCE_CHUNK_CAP)];
        assert_eq!(
            consumed,
            &(EVIDENCE_CHUNK_CAP as i64..30).collect::<Vec<_>>()[..]
        );
    }

    fn fields(pairs: &[(&str, &str)]) -> HashMap<String, crate::graph::FieldValue> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), crate::graph::FieldValue::new(*v, 1)))
            .collect()
    }

    /// Regression (review of the forgetting branch): a completion that restated
    /// fields the entity already held counted as accepted and marked its chunks
    /// consolidated, though the graph learned nothing from them.
    #[test]
    fn restated_fields_add_no_information() {
        let have = fields(&[("birthDate", "1900"), ("birthPlace", "")]);
        assert!(!fields_add_information(
            &have,
            &fields(&[("birthDate", "1900")])
        ));
        // The merge keeps existing values, so a different value adds nothing either.
        assert!(!fields_add_information(
            &have,
            &fields(&[("birthDate", "1901")])
        ));
        assert!(!fields_add_information(
            &have,
            &fields(&[("deathDate", "")])
        ));
        assert!(!fields_add_information(&have, &HashMap::new()));
        assert!(fields_add_information(
            &have,
            &fields(&[("birthPlace", "Cape Town")])
        ));
        assert!(fields_add_information(
            &have,
            &fields(&[("deathDate", "1980")])
        ));
    }

    fn sm(sentence: &str, entity_id: i64) -> SentenceMentions {
        SentenceMentions {
            sentence: sentence.to_string(),
            mentions: vec![MentionSpan {
                entity_id,
                entity_name: String::new(),
                start: 0,
                end: 1,
                kind: MentionKind::Literal,
            }],
        }
    }

    #[test]
    fn entity_evidence_text_falls_back_to_whole_chunk_when_no_mention_data() {
        // Relation extraction is opt-in and off by default — most chunks have
        // no chunk_mentions entry at all. Must not starve evidence in that case.
        assert_eq!(
            entity_evidence_text(&[], 1, "the whole chunk text"),
            Some("the whole chunk text".to_string())
        );
    }

    #[test]
    fn entity_evidence_text_restricts_to_matching_sentences() {
        // Regression for a real graph bug: a chunk with a sentence about
        // Mr Regal's daughter "Fatima" (entity 99) got coarsely linked to a
        // different "Fatima Timmie Gool" (entity 1) via the per-chunk
        // extraction call. chunk_mentions correctly resolves each sentence's
        // "Fatima" independently — evidence for entity 1 must exclude the
        // sentence that actually resolves to entity 99.
        let mentions = vec![
            sm("Fatima Timmie Gool loved ballet as a child.", 1),
            sm(
                "Mr Regal's daughter Fatima was also an aspiring ballet dancer.",
                99,
            ),
        ];
        let text = entity_evidence_text(&mentions, 1, "irrelevant whole-chunk fallback");
        assert_eq!(
            text,
            Some("Fatima Timmie Gool loved ballet as a child.".to_string())
        );
    }

    #[test]
    fn entity_evidence_text_drops_chunk_on_false_positive_link() {
        // The coarse entity_chunk link says this entity is in this chunk, but
        // no sentence's confirmed mention actually resolves to it — a false
        // positive. Must return None (drop), not fall back to the whole
        // chunk (which would just reproduce the fact-blending bug).
        let mentions = vec![sm(
            "Mr Regal's daughter Fatima was also an aspiring ballet dancer.",
            99,
        )];
        assert_eq!(
            entity_evidence_text(&mentions, 1, "irrelevant whole-chunk fallback"),
            None
        );
    }
}
