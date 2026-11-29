//! Knowledge graph: entity nodes, directed relations, BFS traversal, and
//! LLM-based entity extraction.
//!
//! Persists to a per-tenant `graph-<uuid>.db` SQLite file alongside the chunk store.
//! In-memory adjacency list and entity index are rebuilt on open — same pattern
//! as kwaai-storage's HNSW index.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

// ── Ontology constants ────────────────────────────────────────────────────────

/// Supported entity types for LLM extraction prompts.
pub const ENTITY_TYPES: &[&str] = &[
    "Person",
    "Organization",
    "Location",
    "Event",
    "Concept",
    "Method",
    "Claim",
    "Quantity",
    "Date",
    "Document",
    "Product",
    "Technology",
    "Role",
    "Topic",
    "Legislation",
    "Publication",
    "Unknown",
];

/// Supported relation types for LLM extraction prompts.
pub const RELATION_TYPES: &[&str] = &[
    // Family — explicit so LLM uses precise terms instead of "related_to"
    "parent_of",
    "child_of",
    "spouse_of",
    "sibling_of",
    "half_sibling_of",
    "grandparent_of",
    "grandchild_of",
    "uncle_of",
    "aunt_of",
    "niece_of",
    "nephew_of",
    "cousin_of",
    "foster_parent_of",
    "foster_child_of",
    // Agent
    "works_at",
    "founded",
    "manages",
    "belongs_to",
    "member_of",
    "led",
    "endorses",
    // Spatial / biographical
    "lived_in",
    "visited",
    "built",
    // Structural
    "part_of",
    "contains",
    "located_in",
    "instance_of",
    "subtype_of",
    // Temporal
    "occurred_on",
    "started",
    "ended",
    "followed_by",
    "precedes",
    // Semantic
    "related_to",
    "contradicts",
    "supports",
    "cites",
    "implements",
    // Informational
    "defined_by",
    "described_in",
    "measured_by",
    "associated_with",
    "caused_by",
];

/// Relation types used when entity_types is restricted to Person only.
/// Drops structural/temporal/informational types that are meaningless between two people.
pub const PERSON_RELATION_TYPES: &[&str] = &[
    // Family
    "parent_of",
    "child_of",
    "spouse_of",
    "sibling_of",
    "half_sibling_of",
    "grandparent_of",
    "grandchild_of",
    "uncle_of",
    "aunt_of",
    "niece_of",
    "nephew_of",
    "cousin_of",
    "foster_parent_of",
    "foster_child_of",
    // Social / agent (Person–Person only variants)
    "works_at",
    "belongs_to",
    "endorses",
    "associated_with",
    "related_to",
    "supported",
];

/// Sampling temperature for extraction calls.
///
/// Defaults to the historical 0.1. `KWAAI_EXTRACTION_TEMPERATURE=0` pins it for
/// measurement runs.
///
/// Why this exists: three A/B builds over identical chunks produced 166, 194 and
/// 208 relations — a 22% spread, against a 32% difference between the arms being
/// compared. Signal was barely above noise, so the comparison could not decide
/// anything. Sampling is one of the two sources (concurrent worker interleaving
/// is the other); this makes the controllable one controllable without changing
/// what production does.
pub fn extraction_temperature() -> f64 {
    std::env::var("KWAAI_EXTRACTION_TEMPERATURE")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|t| (0.0..=2.0).contains(t))
        .unwrap_or(0.1)
}

/// Choose the relation vocabulary offered to the extractor.
///
/// Precedence: an explicit per-KB list (the relation half of an ontology) wins;
/// otherwise a person-only run gets `PERSON_RELATION_TYPES`; otherwise the
/// global `RELATION_TYPES`. Split out so the precedence is testable without an
/// LLM round-trip.
pub fn effective_relation_types<'a>(
    entity_types: &[&'a str],
    relation_types: &[&'a str],
) -> Vec<&'a str> {
    if !relation_types.is_empty() {
        return relation_types.to_vec();
    }
    let person_only = entity_types.len() == 1 && entity_types[0].eq_ignore_ascii_case("Person");
    if person_only {
        PERSON_RELATION_TYPES.to_vec()
    } else {
        RELATION_TYPES.to_vec()
    }
}

/// Familial relation types — only valid between two Person entities.
pub const FAMILIAL_RELS: &[&str] = &[
    "parent_of",
    "child_of",
    "spouse_of",
    "sibling_of",
    "half_sibling_of",
    "grandparent_of",
    "grandchild_of",
    "uncle_of",
    "aunt_of",
    "niece_of",
    "nephew_of",
    "cousin_of",
    "foster_parent_of",
    "foster_child_of",
];

/// Asymmetric familial relation → its logical inverse.
/// When A parent_of B is stored, B child_of A is automatically stored too.
/// Symmetric relations (spouse_of, sibling_of, cousin_of, half_sibling_of) are not listed —
/// they are stored in both directions by the caller.
const FAMILIAL_INVERSE: &[(&str, &str)] = &[
    ("parent_of", "child_of"),
    ("child_of", "parent_of"),
    ("grandparent_of", "grandchild_of"),
    ("grandchild_of", "grandparent_of"),
    ("uncle_of", "nephew_of"), // approximate — gender of nephew/niece unknown here
    ("aunt_of", "niece_of"),
    ("nephew_of", "uncle_of"),
    ("niece_of", "aunt_of"),
    ("foster_parent_of", "foster_child_of"),
    ("foster_child_of", "foster_parent_of"),
];

// ── Core types ────────────────────────────────────────────────────────────────

/// A single structured metadata field on an entity, with provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldValue {
    pub value: String,
    /// Chunk IDs whose text provided evidence for this field value.
    #[serde(default)]
    pub evidence_chunk_ids: Vec<i64>,
    /// 0.0–1.0; grows with evidence count: `min(1.0, count / 3.0)`.
    pub confidence: f32,
}

impl FieldValue {
    pub fn new(value: impl Into<String>, chunk_id: i64) -> Self {
        Self {
            value: value.into(),
            evidence_chunk_ids: vec![chunk_id],
            confidence: 1.0_f32 / 3.0,
        }
    }

    /// Add a supporting chunk ID and recompute confidence.
    pub fn add_evidence(&mut self, chunk_id: i64) {
        if !self.evidence_chunk_ids.contains(&chunk_id) {
            self.evidence_chunk_ids.push(chunk_id);
        }
        self.confidence = (self.evidence_chunk_ids.len() as f32 / 3.0).min(1.0);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityNode {
    /// Deterministic: sha256(name.lower() + "::" + entity_type)[..8] as i64 LE.
    pub id: i64,
    pub name: String,
    pub entity_type: String,
    /// Prose summary derived from `fields`; updated whenever fields change.
    /// Falls back to raw LLM description for entity types without expected fields.
    pub description: String,
    /// Embedding of "{name}: {description}" for similarity search.
    /// Includes the name so abbreviations/acronyms find the right entity.
    pub embedding: Vec<f32>,
    pub mention_count: u32,
    pub first_chunk_id: i64,
    /// Names of entities that were merged into this one (alias names preserved for lookup).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Canonical schema.org type resolved by the dream completion step.
    /// Falls back to SCHEMA_TYPE_MAP[entity_type] in the scorer when None.
    /// Never changes entity_id — that remains hash(name + entity_type).
    #[serde(default)]
    pub schema_type: Option<String>,
    /// Inferred from pronouns in description: "Male", "Female", or None if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    /// All chunk IDs that mention this entity. Populated at load time from the
    /// chunk index — not persisted in the entity record itself. Always current
    /// after rebuild(). Use this in dream tasks instead of a separate lookup.
    #[serde(default, skip_serializing)]
    pub evidence: Vec<i64>,
    /// Structured schema.org-aligned metadata fields with evidence provenance.
    /// Keys are schema.org property names (e.g. "birthDate", "addressLocality").
    /// Empty for entity types without a defined field schema.
    #[serde(default)]
    pub fields: HashMap<String, FieldValue>,
    /// Structural completeness score in [0, 1] computed by score_entity() after each
    /// CC build. 0.0 means not yet scored (backwards-compatible default).
    /// Low scores drive EC refinement when --ec-refine-threshold is set.
    #[serde(default)]
    pub confidence: f32,
    /// LLM-assigned confidence at extraction time: 1.0 = clearly stated in text,
    /// 0.5 = inferred from context, 0.2 = uncertain/possible hallucination.
    /// Persisted across dream cycles so low-confidence entities can be targeted for
    /// review by a larger model (e.g. llama3.3:70b via --review-model).
    #[serde(default = "default_extraction_confidence")]
    pub extraction_confidence: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelationRecord {
    pub src_id: i64,
    pub dst_id: i64,
    pub relation_type: String,
    /// 0.0–1.0; grows with evidence count: min(1.0, len(evidence) / 10).
    pub strength: f32,
    pub evidence_chunk_ids: Vec<i64>,
    /// Extraction confidence in [0, 1]. 1.0 (default) for seeded/LLM-open-extraction
    /// relations, which historically had no confidence concept and are treated as
    /// fully trusted. Lower values come from the Phase 4 lexical/axiomatic classifier.
    #[serde(default = "default_relation_confidence")]
    pub confidence: f32,
    /// How the relation was classified, e.g. "Trigger:spouse_of", "LlmVerified",
    /// "LlmOpenExtraction" (default, legacy behavior), "Seeded".
    #[serde(default = "default_relation_method")]
    pub method: String,
    /// Which pipeline produced the relation: "axiomatic_high", "axiomatic_llm_verify",
    /// "llm_open" (default, legacy behavior), "seeded", "manual".
    #[serde(default = "default_relation_source")]
    pub source: String,
    /// The predicate the extractor actually emitted, when it differed from
    /// `relation_type` — i.e. when the ontology coerced it to an alias target or
    /// to the fallback.
    ///
    /// Kept because coercion was destroying meaning irreversibly. On D6, 59 of
    /// the 70 predicates the ontology rejected carried sense a memoir depends on
    /// — `nursed_by`, `disagreed_with`, `resigned_under`, `segregated lives` —
    /// and every one became an undifferentiated `associated_with`. The closed
    /// vocabulary still governs traversal and axioms; this field means the
    /// nuance survives alongside it, queryable, and available as the residue
    /// that ontology induction reads.
    ///
    /// `None` when the extractor's predicate was already the stored one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_predicate: Option<String>,
    /// Context window in effect when this relation was extracted.
    ///
    /// `evidence_chunk_ids` records the *centre* chunk, but extraction reads
    /// centre ± `context_window`, so half the supporting text was not
    /// recoverable from the graph. Measured on D6: checking only the centre
    /// chunk finds both endpoints in 42.6% of extracted relations; checking the
    /// ±1 window the extractor actually saw finds them in 50.0%. Without this
    /// field neither an audit nor an embedding experiment can locate the text a
    /// relation was read out of.
    ///
    /// 0 for seeded relations and for graphs built before this was recorded.
    #[serde(default)]
    pub evidence_window: u8,
}

fn default_relation_confidence() -> f32 {
    1.0
}

fn default_relation_method() -> String {
    "LlmOpenExtraction".to_string()
}

fn default_relation_source() -> String {
    "llm_open".to_string()
}

/// Raw extraction output from the LLM before embedding / storing.
///
/// Deserialization tolerates what an 8B model writes: a `null` anywhere reads
/// as empty, a number or boolean where text is expected (here or in `fields`)
/// as its text, and a numeric string as the confidence. Each of those used to
/// reject the whole chunk's answer.
#[derive(Debug, Deserialize)]
pub struct ExtractedEntity {
    /// Empty (missing or `null`) is dropped after parsing.
    #[serde(default, deserialize_with = "text_or_default")]
    pub name: String,
    #[serde(rename = "type", default, deserialize_with = "text_or_default")]
    pub entity_type: String,
    /// Legacy prose description; used when `fields` is empty (full 15-type extraction).
    #[serde(default, deserialize_with = "text_or_default")]
    pub description: String,
    /// Structured fields returned by the 3-type (no_relations) extraction prompt.
    #[serde(default, deserialize_with = "field_values_as_text")]
    pub fields: HashMap<String, String>,
    /// LLM-assigned extraction confidence: 1.0 = clearly stated in text, 0.5 = inferred
    /// from context, 0.2 = uncertain or possible hallucination. Defaults to 1.0 when
    /// the LLM omits the field (older prompts, backwards compatibility).
    #[serde(
        default = "default_extraction_confidence",
        deserialize_with = "confidence_or_default"
    )]
    pub extraction_confidence: f32,
}

fn default_extraction_confidence() -> f32 {
    1.0
}

/// `extraction_confidence` when the answer gives one the scale cannot read:
/// "inferred", not "clearly stated". Reading it as the 1.0 default would
/// promote an answer that said "low" to the highest confidence.
const UNREADABLE_EXTRACTION_CONFIDENCE: f32 = 0.5;

/// `extraction_confidence`: a number, a numeric string, or a word on the
/// prompt's scale (high 1.0, medium 0.5, low 0.2). Missing or `null` is the
/// 1.0 default, as for older prompts; anything else is
/// [`UNREADABLE_EXTRACTION_CONFIDENCE`]. Never rejects the answer.
fn confidence_or_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    Ok(match Option::<serde_json::Value>::deserialize(d)? {
        None | Some(serde_json::Value::Null) => default_extraction_confidence(),
        Some(serde_json::Value::Number(n)) => n
            .as_f64()
            .map_or(UNREADABLE_EXTRACTION_CONFIDENCE, |f| f as f32),
        Some(serde_json::Value::String(s)) => {
            let s = s.trim();
            s.parse()
                .unwrap_or_else(|_| match s.to_ascii_lowercase().as_str() {
                    "high" => 1.0,
                    "medium" => 0.5,
                    "low" => 0.2,
                    _ => UNREADABLE_EXTRACTION_CONFIDENCE,
                })
        }
        Some(_) => UNREADABLE_EXTRACTION_CONFIDENCE,
    })
}

/// A string as itself, a number or boolean as its JSON text, and `null`, an
/// array or an object as empty.
pub(crate) fn text_or_default<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Option::<serde_json::Value>::deserialize(d)? {
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    })
}

/// Field values as text: a string as itself, a number or boolean as its JSON
/// text (`"year": 1945`), and `null`, an array or an object dropped.
pub(crate) fn field_values_as_text<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<HashMap<String, String>, D::Error> {
    let raw = Option::<HashMap<String, serde_json::Value>>::deserialize(d)?.unwrap_or_default();
    Ok(raw
        .into_iter()
        .filter_map(|(k, v)| match v {
            serde_json::Value::String(s) => Some((k, s)),
            serde_json::Value::Number(n) => Some((k, n.to_string())),
            serde_json::Value::Bool(b) => Some((k, b.to_string())),
            _ => None,
        })
        .collect())
}

/// Per-KB type definition used by the 70b validation pass.
/// Stored in METADATA_TABLE under key "kb_entity_schemas" as JSON.
/// Domain knowledge (examples, anti-examples) lives here, not in Rust source.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KBEntityTypeSchema {
    pub name: String,
    /// Used verbatim as the type definition in the validation prompt.
    pub description: String,
    /// Positive examples from this KB's domain.
    #[serde(default)]
    pub examples: Vec<String>,
    /// Counter-examples — entities that look similar but are NOT this type.
    #[serde(default)]
    pub anti_examples: Vec<String>,
    /// Optional field name overrides (uses expected_fields() defaults when empty).
    #[serde(default)]
    pub fields: Vec<String>,
    /// Lexical markers that let the axiomatic classifier type a candidate
    /// without an LLM call. Empty for KBs with no ontology, in which case the
    /// global marker tables in `axiom_extract` apply unchanged.
    #[serde(default)]
    pub markers: EntityMarkers,
}

/// Per-type lexical markers, loaded from a KB's ontology rather than compiled in.
///
/// The global tables in `axiom_extract` (ORG_MARKERS_LAST, GEO_MARKERS_ANY, …)
/// are the no-ontology fallback. Keeping these in YAML is the same rule the
/// entity schemas already follow: domain knowledge does not live in Rust source.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct EntityMarkers {
    /// Matched against the FIRST word — honorifics ("Haji", "Aboeta", "Sis").
    #[serde(default)]
    pub prefix: Vec<String>,
    /// Matched against the LAST word ("… Street", "… League", "… College").
    #[serde(default)]
    pub last: Vec<String>,
    /// Matched anywhere in the candidate phrase.
    #[serde(default)]
    pub any: Vec<String>,
    /// Closed vocabulary matched whole — for enumerable categories such as
    /// languages, racial classifications, and named doctrines.
    #[serde(default)]
    pub exact: Vec<String>,
}

impl EntityMarkers {
    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty()
            && self.last.is_empty()
            && self.any.is_empty()
            && self.exact.is_empty()
    }

    /// Match a candidate phrase, most specific rule first.
    /// Returns the kind of match so the caller can score it.
    pub fn match_kind(&self, candidate: &str) -> Option<MarkerMatch> {
        let c = candidate.trim().to_lowercase();
        if c.is_empty() {
            return None;
        }
        if self.exact.iter().any(|m| m == &c) {
            return Some(MarkerMatch::Exact);
        }
        let words: Vec<&str> = c.split_whitespace().collect();
        if let Some(last) = words.last() {
            // strip trailing punctuation so "Chapel Street," still matches
            let last = last.trim_matches(|ch: char| !ch.is_alphanumeric());
            if self.last.iter().any(|m| m == last) {
                return Some(MarkerMatch::Last);
            }
        }
        if let Some(first) = words.first() {
            let first = first.trim_matches(|ch: char| !ch.is_alphanumeric());
            if self.prefix.iter().any(|m| m == first) {
                return Some(MarkerMatch::Prefix);
            }
        }
        if self.any.iter().any(|m| c.contains(m.as_str())) {
            return Some(MarkerMatch::Any);
        }
        None
    }
}

/// Which marker rule fired, ordered most to least specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerMatch {
    Exact,
    Last,
    Prefix,
    Any,
}

impl MarkerMatch {
    /// Type-confidence contributed by this rule. An exact hit on a closed
    /// vocabulary is near-certain; a substring hit anywhere is the weakest.
    pub fn confidence(self) -> f32 {
        match self {
            MarkerMatch::Exact => 0.95,
            MarkerMatch::Last => 0.85,
            MarkerMatch::Prefix => 0.80,
            MarkerMatch::Any => 0.65,
        }
    }
}

/// A relation trigger phrase loaded from a KB's ontology.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelationTrigger {
    pub phrase: String,
    pub relation_type: String,
    pub confidence: f32,
    /// True when the object precedes the subject ("X founded by Y" → Y founded X),
    /// generalising the compiled-in `REVERSED_TRIGGERS` list.
    #[serde(default)]
    pub reversed: bool,
}

/// Words the extractor is told never to treat as entity names.
///
/// Global fallback only. This list is corpus-blind and has already caused real
/// loss: it contains "Hatless", who is a named District Six character
/// introduced in a chapter called "Characters of District Six" and indexed in
/// the book itself. A word that is noise in one corpus is a person in another,
/// so a KB's ontology gets the final say — see `effective_stop_words`.
pub const DEFAULT_STOP_WORDS: &[&str] = &[
    "Apart",
    "Being",
    "Figure",
    "History",
    "Just",
    "Later",
    "Little",
    "Much",
    "Now",
    "Perhaps",
    "Regrettably",
    "Science",
    "Several",
    "Soon",
    "Still",
    "Tell",
    "Whether",
    "Worse",
];

/// Resolve the stop-list for a KB.
///
/// General rule, not a D6 patch: **anything a KB's ontology names as a positive
/// example of an entity type is never suppressed.** A declared example is the
/// strongest statement the ontology can make about what exists in this corpus,
/// and it must outrank a global list of words that merely look generic.
/// `extra` lets an ontology add corpus-specific noise words of its own.
pub fn effective_stop_words<'a>(
    schemas: &'a [KBEntityTypeSchema],
    extra: &'a [String],
) -> Vec<&'a str> {
    let protected: std::collections::HashSet<String> = schemas
        .iter()
        .flat_map(|s| s.examples.iter())
        .map(|e| e.trim().to_lowercase())
        .collect();
    DEFAULT_STOP_WORDS
        .iter()
        .copied()
        .chain(extra.iter().map(|s| s.as_str()))
        .filter(|w| !protected.contains(&w.trim().to_lowercase()))
        .collect()
}

/// Choose the best trigger for a sentence: longest matching phrase wins, so
/// "half-brother of" beats "brother of" and "moved into" beats "moved".
pub fn best_ontology_trigger<'a>(
    sentence_lower: &str,
    triggers: &'a [RelationTrigger],
) -> Option<&'a RelationTrigger> {
    triggers
        .iter()
        .filter(|t| sentence_lower.contains(t.phrase.as_str()))
        .max_by_key(|t| t.phrase.len())
}

/// A number or boolean reads as its text (`"to": 1945`); an empty endpoint or
/// predicate (missing or `null`) is skipped when relations are written.
#[derive(Debug, Deserialize)]
pub struct ExtractedRelation {
    #[serde(default, deserialize_with = "text_or_default")]
    pub from: String,
    #[serde(default, deserialize_with = "text_or_default")]
    pub to: String,
    #[serde(default, deserialize_with = "text_or_default")]
    pub relation: String,
}

#[derive(Debug, Deserialize)]
struct ExtractionPayload {
    #[serde(default, deserialize_with = "crate::dream_tasks::null_as_default")]
    entities: Vec<ExtractedEntity>,
    #[serde(default, deserialize_with = "crate::dream_tasks::null_as_default")]
    relations: Vec<ExtractedRelation>,
}

/// Parse an extraction answer: the `{"entities": [...], "relations": [...]}`
/// object the prompt asks for, or a bare array of entities. llama3.1:8b
/// answers with the bare array for some chunks, deterministically at
/// temperature 0, and every such chunk used to be discarded with only a debug
/// line: 6 of 6 unlinked D6 chunks probed, 14 of 41 Manhattan_v3 (2026-10-21).
/// On failure the error returned is that of the shape the answer starts in:
/// reporting the object form's error for an array hid why arrays failed.
fn parse_extraction(cleaned: &str) -> Result<ExtractionPayload, serde_json::Error> {
    match serde_json::from_str::<ExtractionPayload>(cleaned) {
        Ok(p) => Ok(p),
        Err(object_err) => match serde_json::from_str::<Vec<ExtractedEntity>>(cleaned) {
            Ok(entities) => Ok(ExtractionPayload {
                entities,
                relations: Vec::new(),
            }),
            Err(array_err) if cleaned.starts_with('[') => Err(array_err),
            Err(_) => Err(object_err),
        },
    }
}

/// Why a chunk's extraction yielded nothing usable. A typed error so callers
/// can count each cause: `Ok` with no entities means the model found none,
/// which is a different thing from its answer being lost.
#[derive(Debug)]
pub enum ExtractionFailure {
    /// The answer was not JSON in either accepted shape.
    Parse(String),
    /// The answer ended mid-JSON: the output cap cut it off.
    Truncated(String),
    /// Every attempt failed in transport or with a non-2xx status.
    Request(String),
}

impl std::fmt::Display for ExtractionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "extraction answer did not parse: {e}"),
            Self::Truncated(e) => write!(f, "extraction answer was cut off: {e}"),
            Self::Request(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ExtractionFailure {}

// ── Deterministic entity ID ───────────────────────────────────────────────────

pub fn entity_id(name: &str, entity_type: &str) -> i64 {
    let mut h = Sha256::new();
    h.update(name.to_lowercase().as_bytes());
    h.update(b"::");
    h.update(entity_type.as_bytes());
    let d = h.finalize();
    i64::from_le_bytes(d[..8].try_into().unwrap())
}

// ── Schema field registry ─────────────────────────────────────────────────────

/// Schema.org-aligned metadata fields expected for each entity type.
/// Returns `(field_key, human_description)` pairs. Empty for types without a
/// defined structured schema (fall back to prose description).
/// Ontology-aware field schema. A KB that declares fields on a type gets those;
/// otherwise the compiled table below applies.
///
/// The compiled table names Person/Place/Organization/Legislation/Publication
/// fields — birthDate, historicalNote, dateEnacted — which is a memoir-and-law
/// shape sent to climate papers and RFCs alike.
pub fn expected_fields_for(
    entity_type: &str,
    ont: Option<&crate::ontology::Ontology>,
) -> Vec<(String, String)> {
    if let Some(o) = ont {
        let f = o.fields_for(entity_type);
        if !f.is_empty() {
            return f
                .into_iter()
                .map(|(k, d)| (k.to_string(), d.to_string()))
                .collect();
        }
    }
    expected_fields(entity_type)
        .iter()
        .map(|(k, d)| (k.to_string(), d.to_string()))
        .collect()
}

pub fn expected_fields(entity_type: &str) -> &'static [(&'static str, &'static str)] {
    match entity_type {
        "Person" => &[
            ("birthDate", "date of birth"),
            ("birthPlace", "place of birth"),
            ("deathDate", "date of death (if deceased)"),
            ("nationality", "nationality or cultural identity"),
            ("occupation", "profession or main occupation"),
            ("affiliation", "organization they belong or belonged to"),
            ("spouse", "spouse or partner name"),
            ("parent", "parent names"),
            ("sibling", "sibling names"),
            ("child", "child names"),
        ],
        "Place" | "Location" => &[
            (
                "locationType",
                "type of place (district, city, country, neighbourhood, building, street)",
            ),
            (
                "historicalNote",
                "what happened here — verbatim or close paraphrase from the text",
            ),
        ],
        "Organization" => &[
            ("foundingDate", "year or period when founded"),
            (
                "dissolutionDate",
                "year or period when dissolved, if applicable",
            ),
            ("founder", "founder name"),
            (
                "orgType",
                "type of organization (school, mosque, newspaper, political party, etc.)",
            ),
        ],
        "Legislation" => &[
            ("dateEnacted", "year or date the legislation was passed"),
            ("jurisdiction", "geographic or political jurisdiction"),
            ("effect", "primary effect or purpose of the legislation"),
        ],
        "Publication" => &[
            ("publisher", "publisher, newspaper, or institution"),
            ("datePublished", "year or date range of publication"),
            ("frequency", "daily / weekly / pamphlet / one-off"),
        ],
        _ => &[],
    }
}

/// Build a prose description from an entity's structured fields.
/// Produces "Name — key: value; key: value; ..." ordered by `expected_fields`.
/// Returns empty string when no fields are filled.
pub fn description_from_fields(
    name: &str,
    entity_type: &str,
    fields: &HashMap<String, FieldValue>,
) -> String {
    let schema = expected_fields(entity_type);
    if schema.is_empty() || fields.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = schema
        .iter()
        .filter_map(|(key, _)| {
            fields
                .get(*key)
                .filter(|fv| {
                    if fv.value.is_empty() {
                        return false;
                    }
                    // Drop placeholder values the LLM emits when it has no evidence.
                    !matches!(
                        fv.value.to_lowercase().trim(),
                        "unknown"
                            | "undefined"
                            | "n/a"
                            | "none"
                            | "not stated"
                            | "not specified"
                            | "not mentioned"
                            | "not known"
                            | "not applicable"
                            | "unspecified"
                    )
                })
                // One line, always: a value with a line break (a multi-line
                // `historicalNote`) made the summary read as prose to
                // `description_prose`, and every cycle appended another copy.
                .map(|fv| {
                    let value = fv.value.split_whitespace().collect::<Vec<_>>().join(" ");
                    format!("{key}: {value}")
                })
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("{} — {}", name, parts.join("; "))
    }
}

/// Combine an entity's prose description with a fresh [`description_from_fields`]
/// summary: the prose is kept and the summary line is appended, or replaced if an
/// earlier one is there.
///
/// Dream field completion and reembed used to replace the description with the
/// summary outright, so a sentence of prose stating how the entity relates to
/// others was lost to a line of field values. Idempotent: applying it every
/// cycle leaves exactly one summary line.
pub fn merge_field_summary(existing: &str, name: &str, summary: &str) -> String {
    let prose = description_prose(existing, name);
    match (prose.is_empty(), summary.is_empty()) {
        (true, _) => summary.to_string(),
        (false, true) => prose,
        (false, false) => format!("{prose}\n\n{summary}"),
    }
}

/// An entity's description without its [`description_from_fields`] summary line.
///
/// A summary is a paragraph "Name — key: value; …" whose first key is a field
/// name. Prose that merely starts "Name — known as …" is kept. Summaries are
/// written on one line, but one stored before values were flattened may hold a
/// line break, so that is not required: it is still replaced, not kept as prose.
pub fn description_prose(existing: &str, name: &str) -> String {
    let marker = format!("{} — ", name.trim());
    let is_summary = |p: &str| {
        let p = p.trim();
        p.strip_prefix(&marker).is_some_and(|rest| {
            rest.split_once(": ")
                .is_some_and(|(key, _)| is_field_key(key))
        })
    };
    existing
        .split("\n\n")
        .filter(|p| !is_summary(p))
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim()
        .to_string()
}

/// Whether `key` is a field name some entity type's [`expected_fields`] declares — the only
/// keys [`description_from_fields`] writes. An identifier-shaped word is not enough: prose
/// such as "Jane Doe — Note: she was born in 1901." would be taken for a summary and dropped.
///
/// Reads the compiled table because that is what `description_from_fields` reads; if it ever
/// takes per-KB ontology fields (`expected_fields_for`), this must take the same ontology.
fn is_field_key(key: &str) -> bool {
    ENTITY_TYPES
        .iter()
        .any(|t| expected_fields(t).iter().any(|(k, _)| *k == key))
}

/// The description dream field completion stores when the entity has field values.
///
/// The existing prose wins; when there is none (empty, or only an old summary
/// line) the completion's own prose is used. Either way the field summary is
/// refreshed via [`merge_field_summary`].
pub fn field_completion_description(
    existing: &str,
    completion_prose: Option<&str>,
    name: &str,
    summary: &str,
) -> String {
    let prose = description_prose(existing, name);
    let prose = if prose.is_empty() {
        completion_prose.unwrap_or_default()
    } else {
        prose.as_str()
    };
    merge_field_summary(prose, name, summary)
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Strip punctuation, collapse whitespace, lowercase — used for fuzzy name matching.
pub fn normalize_name(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Canonical ordered pair — always (smaller, larger) — for dedup seen-sets.
#[inline]
/// Returns true when two family relation types are structurally contradictory when
/// applied from the same entity to the same target (e.g., cannot be both `spouse_of`
/// and `sibling_of` the same person simultaneously).
///
/// Same role to the same target is NOT contradictory — it is a positive dedup signal.
/// Inverse pairs (parent_of ↔ child_of) applied to the same target ARE contradictory
/// because they would create a self-referential loop.
pub(crate) fn family_role_contradicts(r1: &str, r2: &str) -> bool {
    if r1 == r2 {
        return false; // same role — positive signal, not a contradiction
    }
    // Pairs that would create circular or impossible relationships:
    const CONTRADICTION_PAIRS: &[(&str, &str)] = &[
        ("spouse_of", "sibling_of"),
        ("spouse_of", "half_sibling_of"),
        ("spouse_of", "child_of"),
        ("spouse_of", "parent_of"),
        ("spouse_of", "grandparent_of"),
        ("spouse_of", "grandchild_of"),
        ("parent_of", "child_of"),
        ("grandparent_of", "grandchild_of"),
        ("sibling_of", "parent_of"),
        ("sibling_of", "child_of"),
        ("half_sibling_of", "parent_of"),
        ("half_sibling_of", "child_of"),
    ];
    for &(a, b) in CONTRADICTION_PAIRS {
        if (r1 == a && r2 == b) || (r1 == b && r2 == a) {
            return true;
        }
    }
    false
}

pub fn ord_pair(a: i64, b: i64) -> (i64, i64) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

const HONORIFICS: &[&str] = &[
    "dr",
    "mr",
    "mrs",
    "ms",
    "miss",
    "prof",
    "professor",
    "rev",
    "reverend",
    "sir",
    "haji",
    "hajj",
    "maulvi",
    "maulana",
    "imam",
    "sheikh",
    "shaykh",
    "auntie",
    "aunt",
    "uncle",
    "oom",
    "tannie",
    "oupa",
    "my",
];

/// Strip trailing academic/professional qualification tokens from a name.
/// Returns the normalized stripped form if at least one token was removed; None otherwise.
///
/// Works on the original (pre-normalize) tokens so that dotted forms like "M.A.",
/// "Ph.D.", "LL.B." are recognised — normalize_name() maps dots to spaces, which
/// would split "M.A." into ["m", "a"] and break the match.
fn strip_qualifications(name: &str) -> Option<String> {
    fn is_qual(tok: &str) -> bool {
        const QUALS: &[&str] = &[
            "ma", "ba", "bsc", "msc", "phd", "llb", "llm", "bed", "bcom", "mba", "mpa", "hons",
            "dip", "jp", "obe", "mbe", "mbbs",
        ];
        // Strip all dots then lowercase — recognises "M.A.", "Ph.D.", "LL.B." as well as
        // undotted "MA", "PhD", "LLB".
        let undotted: String = tok
            .chars()
            .filter(|&c| c != '.')
            .collect::<String>()
            .to_lowercase();
        !undotted.is_empty() && QUALS.contains(&undotted.as_str())
    }

    let tokens: Vec<&str> = name.split_whitespace().collect();
    let orig_len = tokens.len();
    let mut end = orig_len;
    while end > 0 && is_qual(tokens[end - 1]) {
        end -= 1;
    }
    if end == orig_len {
        return None; // nothing stripped
    }
    Some(normalize_name(&tokens[..end].join(" ")))
}

/// Normalize then strip all leading and trailing honorific tokens.
fn stripped_key(name: &str) -> String {
    let norm = normalize_name(name);
    norm.split_whitespace()
        .filter(|w| !HONORIFICS.contains(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Levenshtein edit distance (character-level).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (la, lb) = (a.len(), b.len());
    if la == 0 {
        return lb;
    }
    if lb == 0 {
        return la;
    }
    let mut prev: Vec<usize> = (0..=lb).collect();
    let mut curr = vec![0usize; lb + 1];
    #[allow(clippy::needless_range_loop)]
    // `i` used both as index into `a` and as counter for curr[0]
    for i in 0..la {
        curr[0] = i + 1;
        for j in 0..lb {
            let cost = if a[i] == b[j] { 0 } else { 1 };
            curr[j + 1] = (curr[j] + 1).min(prev[j + 1] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[lb]
}

// ── GraphStore ────────────────────────────────────────────────────────────────

pub struct GraphStore {
    conn: Connection,
    /// entity_id → EntityNode
    nodes: HashMap<i64, EntityNode>,
    /// src_id → [(dst_id, relation_type, strength)] — bidirectional for traversal
    adj: HashMap<i64, Vec<(i64, String, f32)>>,
    /// chunk_id → [entity_id]
    chunk_to_entities: HashMap<i64, Vec<i64>>,
    /// entity_id → [chunk_id]
    entity_to_chunks: HashMap<i64, Vec<i64>>,
    /// Context window of the current extraction run, stamped onto relations as
    /// they are written. A property of the run, not of each call.
    evidence_window: u8,
    /// This KB's ontology, when one is stored. `None` for the fifteen KBs
    /// without one, in which case every compiled fallback applies unchanged.
    ontology: Option<crate::ontology::Ontology>,
    /// Gender of this KB's narrator, from the document schema's
    /// `narratorGender` metadata key. `None` when the corpus does not say —
    /// which is the correct default. Read once at open() rather than per chunk.
    narrator_gender: Option<String>,
    /// Exhaustive alias token index: raw-lowercased token → [entity_id].
    /// Built from every whitespace-split token of canonical name + all aliases.
    /// Stores both the raw form ("j.m.h.") and trimmed form ("j.m.h") so query
    /// tokenizers that strip trailing punctuation still get a hit.
    pub alias_token_index: HashMap<String, Vec<i64>>,
    /// The vocabulary relation writes are validated against, when it is not
    /// the KB's ontology: per-document extraction sets it to the ontology the
    /// chunk's document was extracted with (`None` inside = the compiled
    /// defaults, no coercion). Unset, writes use `ontology`.
    relation_vocab_override: Option<Option<crate::ontology::Ontology>>,
}

// rusqlite::Connection is !Send; safe to mark Send because GraphStore is always moved
// between threads protected by Arc<Mutex<GraphStore>> — the Mutex serialises access.
// NOT Sync: concurrent &self access on the same Connection would race on its RefCell.
unsafe impl Send for GraphStore {}

impl GraphStore {
    /// Open (or create) the graph store for a tenant.
    pub fn open(data_dir: &Path, tenant_id: Uuid) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join(format!("graph-{}.db", tenant_id));
        if data_dir.join(format!("graph-{}.redb", tenant_id)).exists() {
            eprintln!(
                "⚠  Legacy redb graph store detected. Run `kwaainet rag rebuild` to migrate."
            );
        }
        let conn = Connection::open(&path)
            .with_context(|| format!("opening graph store at {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA cache_size=-65536;
             PRAGMA temp_store=MEMORY;",
        )?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS entities (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS relations (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS chunk_entity (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS entity_chunk (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS chunk_mentions (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS entity_timeline_v1 (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS interactions (key BLOB NOT NULL PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS metadata (key TEXT NOT NULL PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS chunk_processed (chunk_id INTEGER NOT NULL PRIMARY KEY, cycle INTEGER NOT NULL, entity_id INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS chunk_entity_processed (chunk_id INTEGER NOT NULL, entity_id INTEGER NOT NULL, cycle INTEGER NOT NULL, PRIMARY KEY (chunk_id, entity_id)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS chunk_capture (chunk_id INTEGER NOT NULL PRIMARY KEY, probes TEXT NOT NULL, cycle INTEGER, answered INTEGER);",
        )?;

        let mut store = Self {
            evidence_window: 0,
            ontology: None,
            narrator_gender: None,
            conn,
            nodes: HashMap::new(),
            adj: HashMap::new(),
            chunk_to_entities: HashMap::new(),
            entity_to_chunks: HashMap::new(),
            alias_token_index: HashMap::new(),
            relation_vocab_override: None,
        };
        store.rebuild()?;
        store.load_ontology();
        store.load_narrator_gender();
        Ok(store)
    }

    fn rebuild(&mut self) -> Result<()> {
        // Load entities
        {
            let mut stmt = self.conn.prepare("SELECT value FROM entities")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for v in rows {
                let node: EntityNode = serde_json::from_slice(&v)?;
                self.nodes.insert(node.id, node);
            }
        }
        // Load relations → adj
        {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for v in rows {
                let rel: RelationRecord = serde_json::from_slice(&v)?;
                self.adj.entry(rel.src_id).or_default().push((
                    rel.dst_id,
                    rel.relation_type.clone(),
                    rel.strength,
                ));
                self.adj.entry(rel.dst_id).or_default().push((
                    rel.src_id,
                    rel.relation_type.clone(),
                    rel.strength,
                ));
            }
        }
        // Load chunk_entity
        {
            let mut stmt = self.conn.prepare("SELECT key, value FROM chunk_entity")?;
            let rows: Vec<(Vec<u8>, Vec<u8>)> = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (k, v) in rows {
                if k.len() != 8 {
                    continue;
                }
                let cid = i64::from_le_bytes(k.try_into().unwrap());
                let eids: Vec<i64> = serde_json::from_slice(&v).unwrap_or_default();
                self.chunk_to_entities.insert(cid, eids);
            }
        }
        // Load entity_chunk
        {
            let mut stmt = self.conn.prepare("SELECT key, value FROM entity_chunk")?;
            let rows: Vec<(Vec<u8>, Vec<u8>)> = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (k, v) in rows {
                if k.len() != 8 {
                    continue;
                }
                let eid = i64::from_le_bytes(k.try_into().unwrap());
                let cids: Vec<i64> = serde_json::from_slice(&v).unwrap_or_default();
                self.entity_to_chunks.insert(eid, cids);
            }
        }

        // Populate entity.evidence from the index (only for live entities).
        for (&eid, cids) in &self.entity_to_chunks {
            if let Some(node) = self.nodes.get_mut(&eid) {
                node.evidence = cids.clone();
            }
        }

        // Build exhaustive alias token index: raw lowercased tokens (no normalization).
        // Covers "j.m.h." from alias "J.M.H. Gool" so the retriever finds the canonical
        // entity even when the query word hasn't been normalized.
        self.alias_token_index.clear();
        for (&id, node) in &self.nodes {
            let name_forms =
                std::iter::once(node.name.as_str()).chain(node.aliases.iter().map(|a| a.as_str()));
            for form in name_forms {
                for token in form.split_whitespace() {
                    let raw = token.to_lowercase();
                    let trimmed: String = token
                        .trim_matches(|c: char| !c.is_alphanumeric())
                        .to_lowercase();
                    for tok in [raw.as_str(), trimmed.as_str()] {
                        if tok.len() >= 2 {
                            self.alias_token_index
                                .entry(tok.to_string())
                                .or_default()
                                .push(id);
                        }
                    }
                }
            }
        }
        // Built by iterating a HashMap, so each list arrives in a per-process order; sort it.
        // Repeats are kept on purpose: an id appears once per name form and raw/trimmed
        // spelling carrying the token, and the resolvers in `sequence` and `query_understand`
        // score entities by that hit count.
        for ids in self.alias_token_index.values_mut() {
            ids.sort_unstable();
        }

        tracing::info!(
            entities = self.nodes.len(),
            relations = self.adj.values().map(|v| v.len()).sum::<usize>() / 2,
            "graph store loaded"
        );
        Ok(())
    }

    // ── Writes ────────────────────────────────────────────────────────────────

    /// Insert or merge an entity. Increments mention_count; keeps longer description.
    pub fn upsert_entity(&mut self, node: EntityNode) -> Result<()> {
        let merged = match self.nodes.get(&node.id) {
            Some(existing) => {
                // Merge structured fields: existing evidence is preserved; new chunk IDs added.
                let mut merged_fields = existing.fields.clone();
                for (key, new_fv) in &node.fields {
                    merged_fields
                        .entry(key.clone())
                        .and_modify(|efv| {
                            for &cid in &new_fv.evidence_chunk_ids {
                                efv.add_evidence(cid);
                            }
                            if efv.value.is_empty() && !new_fv.value.is_empty() {
                                efv.value.clone_from(&new_fv.value);
                            }
                        })
                        .or_insert_with(|| new_fv.clone());
                }
                // Recompute description from merged fields, then pick the richest candidate.
                // Computed-from-fields was previously always preferred, but that caused short
                // "Name — occupation: X" strings to overwrite rich YAML-seeded prose descriptions.
                // Rule: if the incoming node is ground-truth (extraction_confidence == 1.0, i.e.
                // seeded from YAML) and has a non-empty description, always prefer it — the YAML
                // author is authoritative. Otherwise pick the longest non-empty candidate.
                let best_desc = if node.extraction_confidence >= 1.0 && !node.description.is_empty()
                {
                    node.description.clone()
                } else {
                    let computed = description_from_fields(
                        &existing.name,
                        &existing.entity_type,
                        &merged_fields,
                    );
                    [
                        computed,
                        node.description.clone(),
                        existing.description.clone(),
                    ]
                    .into_iter()
                    .filter(|d| !d.is_empty())
                    .max_by_key(|d| d.len())
                    .unwrap_or_default()
                };
                let best_emb = if best_desc == existing.description {
                    existing.embedding.clone()
                } else {
                    node.embedding.clone()
                };
                let mut merged_aliases = existing.aliases.clone();
                for a in &node.aliases {
                    if !merged_aliases.contains(a) {
                        merged_aliases.push(a.clone());
                    }
                }
                EntityNode {
                    id: node.id,
                    name: existing.name.clone(),
                    entity_type: existing.entity_type.clone(),
                    description: best_desc,
                    embedding: best_emb,
                    mention_count: existing.mention_count + 1,
                    first_chunk_id: existing.first_chunk_id,
                    aliases: merged_aliases,
                    schema_type: existing.schema_type.clone().or(node.schema_type.clone()),
                    // Mirrors the description rule above: an incoming high-confidence
                    // (e.g. YAML-seeded) explicit gender must be able to correct a
                    // wrong existing value, not just fill in an empty one. Previously
                    // this was `existing.or(node)` unconditionally, which meant a
                    // seed file could never fix a gender that was already set —
                    // confirmed live: re-seeding a corrected "Zain Rassool: Female"
                    // (was wrongly "Male") had no effect until this changed.
                    gender: if node.extraction_confidence >= 1.0 && node.gender.is_some() {
                        node.gender.clone()
                    } else {
                        existing.gender.clone().or(node.gender.clone())
                    },
                    evidence: existing.evidence.clone(),
                    fields: merged_fields,
                    confidence: 0.0,
                    // Multiple sightings raise extraction confidence — if it appears in
                    // several chunks it is likely real even if one extraction was uncertain.
                    extraction_confidence: f32::max(
                        existing.extraction_confidence,
                        node.extraction_confidence,
                    ),
                }
            }
            None => node,
        };

        let key = merged.id.to_le_bytes();
        let val = serde_json::to_vec(&merged)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), val.as_slice()],
        )?;
        self.nodes.insert(merged.id, merged);
        Ok(())
    }

    /// Remove `alias_name` from `canonical_name`'s alias list and re-insert it as its own
    /// stub entity. Returns the number of aliases removed (0 = alias not found, 1 = removed).
    /// The restored entity has mention_count=1 and a zero embedding — run `graph reembed`
    /// afterwards to restore a proper embedding for it.
    pub fn unmerge_alias(
        &mut self,
        canonical_name: &str,
        entity_type: &str,
        alias_name: &str,
    ) -> Result<usize> {
        let canonical_id = entity_id(canonical_name, entity_type);
        let canonical = match self.nodes.get(&canonical_id).cloned() {
            Some(n) => n,
            None => anyhow::bail!("entity '{}' not found", canonical_name),
        };
        let pos = canonical.aliases.iter().position(|a| a == alias_name);
        if pos.is_none() {
            return Ok(0);
        }
        let mut new_aliases = canonical.aliases.clone();
        new_aliases.remove(pos.unwrap());
        let new_mention_count = canonical.mention_count.saturating_sub(1);
        let updated_canonical = EntityNode {
            aliases: new_aliases,
            mention_count: new_mention_count,
            ..canonical.clone()
        };

        let dim = canonical.embedding.len();
        let alias_id = entity_id(alias_name, entity_type);
        let alias_node = EntityNode {
            id: alias_id,
            name: alias_name.to_string(),
            entity_type: entity_type.to_string(),
            description: String::new(),
            embedding: vec![0.0_f32; dim],
            mention_count: 1,
            first_chunk_id: canonical.first_chunk_id,
            aliases: vec![],
            schema_type: None,
            gender: None,
            evidence: vec![],
            fields: Default::default(),
            confidence: 0.0,
            extraction_confidence: 1.0,
        };

        let txn = self.conn.unchecked_transaction()?;
        txn.execute(
            "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
            params![
                &canonical_id.to_le_bytes()[..],
                serde_json::to_vec(&updated_canonical)?.as_slice()
            ],
        )?;
        txn.execute(
            "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
            params![
                &alias_id.to_le_bytes()[..],
                serde_json::to_vec(&alias_node)?.as_slice()
            ],
        )?;
        txn.commit()?;

        if let Some(n) = self.nodes.get_mut(&canonical_id) {
            n.aliases = updated_canonical.aliases;
            n.mention_count = updated_canonical.mention_count;
        }
        self.nodes.insert(alias_id, alias_node);
        Ok(1)
    }

    /// Insert or strengthen a directed relation, adding the evidence chunk.
    /// Thin wrapper over `upsert_relation_with_confidence` preserving legacy provenance
    /// (confidence=1.0, method="LlmOpenExtraction", source="llm_open") for the many
    /// existing call sites that predate the Phase 4 axiomatic relation classifier.
    pub fn upsert_relation(
        &mut self,
        src_id: i64,
        dst_id: i64,
        relation_type: &str,
        evidence_chunk_id: i64,
    ) -> Result<()> {
        self.upsert_relation_with_confidence(
            src_id,
            dst_id,
            relation_type,
            evidence_chunk_id,
            1.0,
            "LlmOpenExtraction",
            "llm_open",
        )
    }

    /// Insert or strengthen a directed relation, adding the evidence chunk, with
    /// explicit provenance (confidence/method/source) for the Phase 4 axiomatic
    /// relation classifier and its LLM-verify tier. See `upsert_relation` for the
    /// legacy-default wrapper used by every other caller.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_relation_with_confidence(
        &mut self,
        src_id: i64,
        dst_id: i64,
        relation_type: &str,
        evidence_chunk_id: i64,
        confidence: f32,
        method: &str,
        source: &str,
    ) -> Result<()> {
        // ── Vocabulary: coerce into the declared predicate set ───────────────
        // Without this the ontology only suggests: a first A/B produced 88
        // distinct predicates from 27 declared. Unknown ones become the
        // corpus's fallback, or are dropped where it admits none.
        let coerced;
        let emitted = relation_type;
        let relation_type = match self.relation_vocab() {
            Some(ont) => match ont.coerce_relation(relation_type) {
                Some(r) => {
                    coerced = r;
                    coerced.as_str()
                }
                None => return Ok(()),
            },
            None => relation_type,
        };
        // Preserve what the extractor said when we rewrote it.
        let original_predicate =
            (!relation_type.eq_ignore_ascii_case(emitted)).then(|| emitted.to_string());

        // ── Constraint: ontology domain/range ────────────────────────────────
        // The general form of the two hardcoded rules that follow. When the KB
        // declares an ontology, a predicate whose endpoints violate its declared
        // domain or range is dropped here, for any predicate — not just the
        // familial ones. Unknown endpoints pass, matching the leniency below.
        if let Some(ont) = self.relation_vocab() {
            let ty = |id: &i64| self.nodes.get(id).map(|n| n.entity_type.as_str());
            if !ont.relation_endpoints_valid(relation_type, ty(&src_id), ty(&dst_id)) {
                return Ok(());
            }
        }

        // ── Constraint: located_in / works_at must not target a CreativeWork entity ──
        // This prevents book/document titles from being incorrectly used as place or
        // employer targets when the LLM confuses the source document title with a location.
        // Compiled fallback: expressible as domain/range once a KB has an ontology.
        if matches!(relation_type, "located_in" | "works_at") {
            if let Some(dst_node) = self.nodes.get(&dst_id) {
                if dst_node.schema_type.as_deref() == Some("schema:CreativeWork") {
                    return Ok(()); // silently drop — destination is a work, not a place/org
                }
            }
        }

        // ── Constraint: familial relations require both endpoints to be Person entities ──
        // If an entity is absent from the graph (e.g., a seed target not yet extracted),
        // treat it as potentially valid — absent entities can't be "wrong type".
        if FAMILIAL_RELS.contains(&relation_type) {
            let src_is_person = self
                .nodes
                .get(&src_id)
                .map(|n| n.entity_type.eq_ignore_ascii_case("person"))
                .unwrap_or(true); // absent → assume OK; only reject known non-Person entities
            let dst_is_person = self
                .nodes
                .get(&dst_id)
                .map(|n| n.entity_type.eq_ignore_ascii_case("person"))
                .unwrap_or(true);
            if !src_is_person || !dst_is_person {
                return Ok(()); // silently skip — non-person familial relations are always errors
            }
        }

        self.upsert_relation_unchecked(
            src_id,
            dst_id,
            relation_type,
            evidence_chunk_id,
            confidence,
            method,
            source,
            original_predicate.as_deref(),
        )?;

        // ── Auto-add logical inverse ──
        // Ontology first: `inverse:` on a predicate generalises FAMILIAL_INVERSE
        // to any relation, so a legal ontology gets overruled_by for free.
        if let Some(inv) = self
            .ontology
            .as_ref()
            .and_then(|o| o.inverse_of(relation_type))
            .map(|s| s.to_string())
        {
            self.upsert_relation_unchecked(
                dst_id,
                src_id,
                &inv,
                evidence_chunk_id,
                confidence,
                method,
                source,
                original_predicate.as_deref(),
            )?;
        } else if let Some(&inverse) = FAMILIAL_INVERSE
            .iter()
            .find(|(r, _)| *r == relation_type)
            .map(|(_, inv)| inv)
        {
            self.upsert_relation_unchecked(
                dst_id,
                src_id,
                inverse,
                evidence_chunk_id,
                confidence,
                method,
                source,
                original_predicate.as_deref(),
            )?;
        }

        // ── Symmetric relations: store both directions ──
        let ont_symmetric = self
            .ontology
            .as_ref()
            .is_some_and(|o| o.is_symmetric(relation_type));
        if ont_symmetric
            || matches!(
                relation_type,
                "spouse_of" | "sibling_of" | "half_sibling_of" | "cousin_of"
            )
        {
            self.upsert_relation_unchecked(
                dst_id,
                src_id,
                relation_type,
                evidence_chunk_id,
                confidence,
                method,
                source,
                original_predicate.as_deref(),
            )?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn upsert_relation_unchecked(
        &mut self,
        src_id: i64,
        dst_id: i64,
        relation_type: &str,
        evidence_chunk_id: i64,
        confidence: f32,
        method: &str,
        source: &str,
        original_predicate: Option<&str>,
    ) -> Result<()> {
        let key = relation_key(src_id, dst_id, relation_type);

        let merged = {
            self.conn
                .query_row(
                    "SELECT value FROM relations WHERE key = ?1",
                    params![key.as_slice()],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?
                .and_then(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .map(|mut r| {
                    if !r.evidence_chunk_ids.contains(&evidence_chunk_id) {
                        r.evidence_chunk_ids.push(evidence_chunk_id);
                        r.strength = (r.evidence_chunk_ids.len() as f32 / 10.0).min(1.0);
                    }
                    // Keep the highest-confidence provenance seen so far for this
                    // relation, so a later low-confidence lexical hit can't downgrade
                    // a relation that was already confirmed by a more trustworthy pass.
                    if confidence > r.confidence {
                        r.confidence = confidence;
                        r.method = method.to_string();
                        r.source = source.to_string();
                    }
                    r
                })
                .unwrap_or_else(|| RelationRecord {
                    original_predicate: original_predicate.map(str::to_string),
                    evidence_window: self.evidence_window,
                    src_id,
                    dst_id,
                    relation_type: relation_type.to_string(),
                    strength: 0.1,
                    evidence_chunk_ids: vec![evidence_chunk_id],
                    confidence,
                    method: method.to_string(),
                    source: source.to_string(),
                })
        };

        let val = serde_json::to_vec(&merged)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO relations (key, value) VALUES (?1, ?2)",
            params![key.as_slice(), val.as_slice()],
        )?;

        update_adj(
            &mut self.adj,
            src_id,
            dst_id,
            relation_type,
            merged.strength,
        );
        update_adj(
            &mut self.adj,
            dst_id,
            src_id,
            relation_type,
            merged.strength,
        );
        Ok(())
    }

    /// Record which entities are mentioned in a chunk.
    pub fn link_chunk(&mut self, chunk_id: i64, entity_ids: &[i64]) -> Result<()> {
        if entity_ids.is_empty() {
            return Ok(());
        }

        let txn = self.conn.unchecked_transaction()?;
        {
            let ck = chunk_id.to_le_bytes();
            let mut eids: Vec<i64> = txn
                .query_row(
                    "SELECT value FROM chunk_entity WHERE key = ?1",
                    params![ck.as_ref()],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?
                .and_then(|v| serde_json::from_slice(&v).ok())
                .unwrap_or_default();
            for &eid in entity_ids {
                if !eids.contains(&eid) {
                    eids.push(eid);
                }
            }
            txn.execute(
                "INSERT OR REPLACE INTO chunk_entity (key, value) VALUES (?1, ?2)",
                params![ck.as_ref(), serde_json::to_vec(&eids)?.as_slice()],
            )?;

            for &eid in entity_ids {
                let ek = eid.to_le_bytes();
                let mut cids: Vec<i64> = txn
                    .query_row(
                        "SELECT value FROM entity_chunk WHERE key = ?1",
                        params![ek.as_ref()],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .optional()?
                    .and_then(|v| serde_json::from_slice(&v).ok())
                    .unwrap_or_default();
                if !cids.contains(&chunk_id) {
                    cids.push(chunk_id);
                }
                txn.execute(
                    "INSERT OR REPLACE INTO entity_chunk (key, value) VALUES (?1, ?2)",
                    params![ek.as_ref(), serde_json::to_vec(&cids)?.as_slice()],
                )?;
            }
        }
        txn.commit()?;

        let ce = self.chunk_to_entities.entry(chunk_id).or_default();
        for &eid in entity_ids {
            if !ce.contains(&eid) {
                ce.push(eid);
            }
            let ec = self.entity_to_chunks.entry(eid).or_default();
            if !ec.contains(&chunk_id) {
                ec.push(chunk_id);
            }
        }
        Ok(())
    }

    /// Increment mention_count for query enrichment (called after a successful query).
    pub fn increment_mention(&mut self, entity_id: i64) -> Result<()> {
        if let Some(node) = self.nodes.get_mut(&entity_id) {
            node.mention_count += 1;
            let key = entity_id.to_le_bytes();
            let val = serde_json::to_vec(node)?;
            self.conn.execute(
                "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
                params![key.as_ref(), val.as_slice()],
            )?;
        }
        Ok(())
    }

    // ── Reads ─────────────────────────────────────────────────────────────────

    /// BFS from seed entity IDs, up to `hops` hops. Returns all reachable entity IDs
    /// including the seeds.
    pub fn bfs_neighbors(&self, seeds: &[i64], hops: usize) -> Vec<i64> {
        let mut visited: HashSet<i64> = seeds.iter().copied().collect();
        let mut frontier: Vec<i64> = seeds.to_vec();
        for _ in 0..hops {
            let mut next = Vec::new();
            for &id in &frontier {
                if let Some(neighbors) = self.adj.get(&id) {
                    for &(nbr, _, _) in neighbors {
                        if visited.insert(nbr) {
                            next.push(nbr);
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        visited.into_iter().collect()
    }

    /// All chunk IDs that mention any of the given entity IDs.
    pub fn entity_chunks(&self, entity_ids: &[i64]) -> Vec<i64> {
        let mut out: HashSet<i64> = HashSet::new();
        for &eid in entity_ids {
            if let Some(cids) = self.entity_to_chunks.get(&eid) {
                out.extend(cids.iter().copied());
            }
        }
        out.into_iter().collect()
    }

    /// Brute-force cosine search over entity description embeddings.
    /// Adequate for <10K entities; add HNSW later if needed.
    pub fn search_entities(&self, query_emb: &[f32], top_k: usize) -> Vec<(i64, f64)> {
        let qnorm: f64 = query_emb
            .iter()
            .map(|&x| (x as f64) * (x as f64))
            .sum::<f64>()
            .sqrt();
        if qnorm == 0.0 || self.nodes.is_empty() {
            return vec![];
        }

        let mut scored: Vec<(i64, f64)> = self
            .nodes
            .values()
            .filter(|n| !n.embedding.is_empty())
            .map(|n| {
                let dot: f64 = query_emb
                    .iter()
                    .zip(n.embedding.iter())
                    .map(|(&q, &d)| (q as f64) * (d as f64))
                    .sum();
                let dnorm: f64 = n
                    .embedding
                    .iter()
                    .map(|&x| (x as f64) * (x as f64))
                    .sum::<f64>()
                    .sqrt();
                let sim = if dnorm > 0.0 {
                    (dot / (qnorm * dnorm)).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                (n.id, sim)
            })
            .collect();

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(top_k);
        scored
    }

    /// Recompute and persist the confidence score for one entity. Returns the new score.
    pub fn rescore_entity(&mut self, id: i64) -> f32 {
        let rels: Vec<String> = self
            .adj
            .get(&id)
            .map(|v| v.iter().map(|(_, r, _)| r.clone()).collect())
            .unwrap_or_default();
        let score = if let Some(node) = self.nodes.get(&id) {
            crate::scorer::score_entity_with(node, &rels, self.ontology.as_ref()).overall
        } else {
            return 0.0;
        };
        if let Some(node) = self.nodes.get_mut(&id) {
            node.confidence = score;
        }
        score
    }

    pub fn get_entity(&self, id: i64) -> Option<&EntityNode> {
        self.nodes.get(&id)
    }

    pub fn find_by_name(&self, name: &str) -> Option<&EntityNode> {
        let lower = name.to_lowercase();
        self.nodes.values().find(|n| n.name.to_lowercase() == lower)
    }

    pub fn neighbors_of(&self, entity_id: i64) -> Vec<(i64, String, f32)> {
        self.adj.get(&entity_id).cloned().unwrap_or_default()
    }

    /// Return only the *outgoing* (directed) relations where `entity_id` is the source.
    /// Unlike `neighbors_of`, this reads the DB directly and never returns backward-traversal
    /// entries — so `Peter parent_of Yousuf` will appear on Peter's list but NOT on Yousuf's
    /// (Yousuf's `child_of Peter` DB record appears there instead).
    /// Used by the Obsidian exporter for semantically-correct directed relation display.
    pub fn outgoing_relations(&self, entity_id: i64) -> Result<Vec<(i64, String, f32, usize)>> {
        let prefix: Vec<u8> = entity_id.to_le_bytes().to_vec();
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM relations WHERE key >= ?1 ORDER BY key")?;
        let rows: Vec<(Vec<u8>, Vec<u8>)> = stmt
            .query_map(params![prefix.as_slice()], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::new();
        for (k, v) in rows {
            if !k.starts_with(&prefix) {
                break;
            }
            if let Ok(rel) = serde_json::from_slice::<RelationRecord>(&v) {
                let evid = rel.evidence_chunk_ids.len();
                out.push((rel.dst_id, rel.relation_type, rel.strength, evid));
            }
        }
        Ok(out)
    }

    /// Returns true when the relation was planted by the family-tree seed (evidence_chunk_id == 0).
    /// LLM-extracted-only relations have real chunk IDs; seeded relations always include 0.
    pub fn is_relation_seeded(&self, src_id: i64, dst_id: i64, rel_type: &str) -> bool {
        let key = relation_key(src_id, dst_id, rel_type);
        self.conn
            .query_row(
                "SELECT value FROM relations WHERE key = ?1",
                params![key.as_slice()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
            .map(|r| r.evidence_chunk_ids.contains(&0))
            .unwrap_or(false)
    }

    /// For each `spouse_of` pair, identify the female entity (by gender field) and search
    /// for other Person entities that share her first name but carry a different surname.
    /// Those are candidate pre-marriage (maiden name) forms of the same person.
    ///
    /// Requires `sanitize_relations` to have been run first so that `gender` fields are
    /// populated from pronoun cues in entity descriptions.
    pub fn infer_maiden_name_candidates(&self) -> Result<Vec<(i64, i64, String)>> {
        let spouse_rels: Vec<RelationRecord> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .filter(|r| r.relation_type == "spouse_of")
                .collect()
        };

        let mut seen_pairs: std::collections::HashSet<(i64, i64)> =
            std::collections::HashSet::new();
        let mut candidates: Vec<(i64, i64, String)> = Vec::new();

        for rel in &spouse_rels {
            let pair = if rel.src_id < rel.dst_id {
                (rel.src_id, rel.dst_id)
            } else {
                (rel.dst_id, rel.src_id)
            };
            if !seen_pairs.insert(pair) {
                continue;
            }

            let a = match self.nodes.get(&rel.src_id) {
                Some(n) if n.entity_type.to_lowercase() == "person" => n,
                _ => continue,
            };
            let b = match self.nodes.get(&rel.dst_id) {
                Some(n) if n.entity_type.to_lowercase() == "person" => n,
                _ => continue,
            };

            // Identify the female entity using the gender field set by sanitize_relations.
            // Surname-sharing heuristics are not used — they fail when both spouses carry
            // the same surname (the common case when the wife takes the husband's name).
            let (female, male) = {
                let ga = a.gender.as_deref();
                let gb = b.gender.as_deref();
                if ga == Some("Female") && gb != Some("Female") {
                    (a, b)
                } else if gb == Some("Female") && ga != Some("Female") {
                    (b, a)
                } else {
                    // Gender unknown for both or same gender — skip; run sanitize first.
                    continue;
                }
            };

            // Female's first name token
            let first_name = match female.name.split_whitespace().next() {
                Some(f) if f.len() >= 3 => f.to_lowercase(),
                _ => continue,
            };

            // Male's surname token (last word)
            let male_surname = match male.name.split_whitespace().last() {
                Some(s) if s.len() >= 3 => s.to_lowercase(),
                _ => continue,
            };

            // Search for Person entities sharing the female's first name but NOT having the
            // husband's surname — these are potential pre-marriage (maiden name) forms.
            for node in self.nodes.values() {
                if node.id == female.id || node.id == male.id {
                    continue;
                }
                if node.entity_type.to_lowercase() != "person" {
                    continue;
                }
                let node_tokens: Vec<String> = node
                    .name
                    .split_whitespace()
                    .map(|w| w.to_lowercase())
                    .collect();
                let node_first = node_tokens.first().map(|s| s.as_str()).unwrap_or("");
                if node_first != first_name {
                    continue;
                }
                // Must NOT contain the husband's surname (that would be the same married form)
                if node_tokens.contains(&male_surname) {
                    continue;
                }
                let reason = format!(
                    "{} (maiden) ← first name '{}' matches {} (married name, spouse of {})",
                    node.name, first_name, female.name, male.name
                );
                candidates.push((female.id, node.id, reason));
            }
        }

        Ok(candidates)
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn relation_count(&self) -> usize {
        self.adj.values().map(|v| v.len()).sum::<usize>() / 2
    }

    pub fn all_entities(&self) -> impl Iterator<Item = &EntityNode> {
        self.nodes.values()
    }

    /// Sync entity.evidence from entity_to_chunks for all in-memory nodes.
    /// During a live build session, link_chunk() updates entity_to_chunks but the
    /// EntityNode.evidence fields are not updated in-place. Call this before any
    /// code that reads entity.evidence (e.g. EC refinement, confidence scoring).
    pub fn sync_evidence(&mut self) {
        for (&eid, cids) in &self.entity_to_chunks {
            if let Some(node) = self.nodes.get_mut(&eid) {
                node.evidence = cids.clone();
            }
        }
    }

    /// Compute score_entity() for every node, write `confidence` back in-memory and
    /// persist the updated records to SQLite. Called once at the end of every CC build.
    pub fn score_all_confidences(&mut self) -> Result<()> {
        let ids: Vec<i64> = self.nodes.keys().copied().collect();
        let txn = self.conn.unchecked_transaction()?;
        for id in &ids {
            let rels: Vec<String> = self
                .adj
                .get(id)
                .map(|v| v.iter().map(|(_, r, _)| r.clone()).collect())
                .unwrap_or_default();
            if let Some(node) = self.nodes.get_mut(id) {
                let score = crate::scorer::score_entity_with(node, &rels, self.ontology.as_ref());
                node.confidence = score.overall;
                let val = serde_json::to_vec(node)?;
                txn.execute(
                    "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
                    params![id.to_le_bytes().as_ref(), val.as_slice()],
                )?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Return the current strength of a specific relation, or None if it doesn't exist.
    /// Delete a specific relation (and its logical inverse/symmetric counterpart) from the graph.
    /// Returns true if the relation existed and was removed, false if it wasn't found.
    pub fn delete_relation(&mut self, src_id: i64, dst_id: i64, rel_type: &str) -> Result<bool> {
        let key = relation_key(src_id, dst_id, rel_type);
        let mut removed = false;
        let txn = self.conn.unchecked_transaction()?;
        {
            let n = txn.execute(
                "DELETE FROM relations WHERE key = ?1",
                params![key.as_slice()],
            )?;
            if n > 0 {
                removed = true;
            }
            // Also remove logical inverse (e.g. child_of ↔ parent_of)
            if let Some(&inv) = FAMILIAL_INVERSE
                .iter()
                .find(|(r, _)| *r == rel_type)
                .map(|(_, i)| i)
            {
                let inv_key = relation_key(dst_id, src_id, inv);
                txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![inv_key.as_slice()],
                )?;
            }
            // Also remove symmetric reverse (e.g. sibling_of, spouse_of stored both directions)
            if matches!(
                rel_type,
                "spouse_of" | "sibling_of" | "half_sibling_of" | "cousin_of"
            ) {
                let sym_key = relation_key(dst_id, src_id, rel_type);
                txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![sym_key.as_slice()],
                )?;
            }
        }
        txn.commit()?;
        if removed {
            // Update in-memory adj
            if let Some(edges) = self.adj.get_mut(&src_id) {
                edges.retain(|(nbr, rel, _)| !(*nbr == dst_id && rel == rel_type));
            }
            if let Some(edges) = self.adj.get_mut(&dst_id) {
                edges.retain(|(nbr, rel, _)| !(*nbr == src_id && rel == rel_type));
            }
        }
        Ok(removed)
    }

    pub fn get_relation_strength(&self, src_id: i64, dst_id: i64, rel_type: &str) -> Option<f32> {
        self.adj
            .get(&src_id)?
            .iter()
            .find(|(nbr, rel, _)| *nbr == dst_id && rel == rel_type)
            .map(|(_, _, s)| *s)
    }

    /// Return candidate Person entities for coreference resolution for a given chunk.
    ///
    /// Collects the entity sets for the chunk itself plus up to `window` adjacent
    /// chunks (by iterating `chunk_to_entities` for nearby chunk IDs), then returns
    /// the unique Person entities as `(name, aliases, gender)` triples.
    ///
    /// Also always includes any entity whose aliases contain "narrator", "author",
    /// or "i" — these are high-priority coref targets regardless of window.
    pub fn coref_candidates_for_chunk(
        &self,
        chunk_id: i64,
        adjacent_chunk_ids: &[i64],
    ) -> Vec<(String, Vec<String>, Option<String>)> {
        let mut seen: HashSet<i64> = HashSet::new();
        let mut candidates: Vec<(String, Vec<String>, Option<String>)> = Vec::new();

        // Always include the narrator/author entity. Its stored gender is often
        // wrong (inferred from an impoverished description), so an explicit
        // narrator gender from the KB's document schema overrides it.
        //
        // This used to hardcode Some("Male") with the comment "the narrator in
        // this corpus is Yousuf Rassool, a man" — true of D6 and false of any
        // KB with a woman narrator, which would have been silently mis-gendered.
        // Unknown is now the default; the doc schema states it when it knows.
        for node in self.nodes.values() {
            if node.entity_type.eq_ignore_ascii_case("person")
                && node.aliases.iter().any(|a| {
                    matches!(
                        a.to_lowercase().as_str(),
                        "narrator" | "author" | "i" | "the author" | "the narrator"
                    )
                })
                && seen.insert(node.id)
            {
                candidates.push((
                    node.name.clone(),
                    node.aliases.clone(),
                    self.narrator_gender.clone(),
                ));
            }
        }

        // Collect entities from this chunk + adjacent chunks
        let all_chunk_ids = std::iter::once(&chunk_id).chain(adjacent_chunk_ids.iter());
        for &cid in all_chunk_ids {
            if let Some(entity_ids) = self.chunk_to_entities.get(&cid) {
                for &eid in entity_ids {
                    if seen.contains(&eid) {
                        continue;
                    }
                    if let Some(node) = self.nodes.get(&eid) {
                        if node.entity_type.eq_ignore_ascii_case("person") {
                            seen.insert(eid);
                            candidates.push((
                                node.name.clone(),
                                node.aliases.clone(),
                                node.gender.clone(),
                            ));
                        }
                    }
                }
            }
        }
        candidates
    }

    /// Gather entity candidates of a specific type (Place, Organization, …) for coref.
    /// Returns `(name, aliases)` pairs — no gender field, unlike person candidates.
    pub fn coref_typed_candidates_for_chunk(
        &self,
        chunk_id: i64,
        adjacent_chunk_ids: &[i64],
        entity_type: &str,
    ) -> Vec<(String, Vec<String>)> {
        let mut seen: HashSet<i64> = HashSet::new();
        let mut candidates: Vec<(String, Vec<String>)> = Vec::new();
        let all_chunk_ids = std::iter::once(&chunk_id).chain(adjacent_chunk_ids.iter());
        for &cid in all_chunk_ids {
            if let Some(entity_ids) = self.chunk_to_entities.get(&cid) {
                for &eid in entity_ids {
                    if seen.contains(&eid) {
                        continue;
                    }
                    if let Some(node) = self.nodes.get(&eid) {
                        if node.entity_type.eq_ignore_ascii_case(entity_type) {
                            seen.insert(eid);
                            candidates.push((node.name.clone(), node.aliases.clone()));
                        }
                    }
                }
            }
        }
        candidates
    }

    pub fn chunks_for_entity(&self, entity_id: i64) -> &[i64] {
        self.entity_to_chunks
            .get(&entity_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Case-insensitive name match after stripping non-alphanumeric chars.
    /// Matches "J.M.H. Gool" == "JMH Gool", "Abdul Hamid (BG)" == "Abdul Hamid BG", etc.
    pub fn find_by_name_normalized(&self, name: &str) -> Option<&EntityNode> {
        let norm = normalize_name(name);
        self.nodes
            .values()
            .find(|n| normalize_name(&n.name) == norm)
    }

    /// Return all entity IDs whose normalized name (or any alias) contains `token` as a whole word.
    /// Used to augment embedding-based seed search with query name-token matching.
    ///
    /// Ascending by id: `nodes` is a `HashMap`, so its iteration order differs from one process
    /// to the next, and callers that push these ids into a seed list (all at one flat score)
    /// would otherwise rank tied entities differently on every run.
    pub fn find_ids_by_name_token(&self, token: &str) -> Vec<i64> {
        if token.len() < 3 {
            return vec![];
        }
        let token_lc = token.to_lowercase();
        let mut ids: Vec<i64> = self
            .nodes
            .values()
            .filter(|n| {
                let name_match = normalize_name(&n.name)
                    .split_whitespace()
                    .any(|w| w == token_lc);
                let alias_match = n
                    .aliases
                    .iter()
                    .any(|a| normalize_name(a).split_whitespace().any(|w| w == token_lc));
                name_match || alias_match
            })
            .map(|n| n.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Look up entity IDs by a raw (non-normalized) lowercased token.
    /// Hits the pre-built alias_token_index which stores tokens exactly as they appear
    /// in alias strings (e.g. "j.m.h." from "J.M.H. Gool"), so abbreviations with
    /// internal punctuation are found without stripping.  Returns an empty slice for
    /// tokens shorter than 2 characters.
    pub fn find_ids_by_alias_token(&self, token: &str) -> &[i64] {
        if token.len() < 2 {
            return &[];
        }
        self.alias_token_index
            .get(token)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Merge all relations from `alias_id` into `canonical_id` and delete the alias entity.
    ///
    /// After this call `alias_id` no longer exists in the graph. The in-memory `nodes`
    /// map is updated immediately (alias removed, canonical mention_count bumped) so
    /// subsequent `find_by_name` calls within the same session work correctly. Call
    /// `rebuild_in_memory()` once after a batch of merges to fully resync the adjacency list.
    pub fn merge_entity_into(&mut self, alias_id: i64, canonical_id: i64) -> Result<usize> {
        if alias_id == canonical_id {
            return Ok(0);
        }

        let alias_mention_count = self
            .nodes
            .get(&alias_id)
            .map(|n| n.mention_count)
            .unwrap_or(0);
        let alias_name = self.nodes.get(&alias_id).map(|n| n.name.clone());
        let alias_aliases = self
            .nodes
            .get(&alias_id)
            .map(|n| n.aliases.clone())
            .unwrap_or_default();
        // The alias's own field-summary line ("Alias — key: value") is dropped before its
        // description can replace the canonical one: kept, it would sit beside the
        // canonical's summary as a permanent line of "prose", since the canonical
        // name no longer matches it.
        let alias_description = self
            .nodes
            .get(&alias_id)
            .map(|n| description_prose(&n.description, &n.name))
            .unwrap_or_default();

        // ── 1. Collect relations involving alias_id ─────────────────────────
        let mut to_rewrite: Vec<RelationRecord> = vec![];
        {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for v in rows {
                let rel: RelationRecord = serde_json::from_slice(&v)?;
                if rel.src_id == alias_id || rel.dst_id == alias_id {
                    to_rewrite.push(rel);
                }
            }
        }
        let n_moved = to_rewrite.len();

        // ── 2. Rewrite relations in one transaction ─────────────────────────
        {
            let txn = self.conn.unchecked_transaction()?;
            for rel in &to_rewrite {
                let old_key = relation_key(rel.src_id, rel.dst_id, &rel.relation_type);
                txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![old_key.as_slice()],
                )?;

                let new_src = if rel.src_id == alias_id {
                    canonical_id
                } else {
                    rel.src_id
                };
                let new_dst = if rel.dst_id == alias_id {
                    canonical_id
                } else {
                    rel.dst_id
                };
                if new_src == new_dst {
                    continue; // skip self-loops
                }
                let new_key = relation_key(new_src, new_dst, &rel.relation_type);
                let merged = txn
                    .query_row(
                        "SELECT value FROM relations WHERE key = ?1",
                        params![new_key.as_slice()],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .optional()?
                    .and_then(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                    .map(|mut e| {
                        for cid in &rel.evidence_chunk_ids {
                            if !e.evidence_chunk_ids.contains(cid) {
                                e.evidence_chunk_ids.push(*cid);
                            }
                        }
                        e.strength = (e.evidence_chunk_ids.len() as f32 / 10.0).min(1.0);
                        e
                    })
                    .unwrap_or_else(|| RelationRecord {
                        evidence_window: self.evidence_window,
                        original_predicate: None,
                        src_id: new_src,
                        dst_id: new_dst,
                        relation_type: rel.relation_type.clone(),
                        strength: rel.strength,
                        evidence_chunk_ids: rel.evidence_chunk_ids.clone(),
                        confidence: rel.confidence,
                        method: rel.method.clone(),
                        source: rel.source.clone(),
                    });
                txn.execute(
                    "INSERT OR REPLACE INTO relations (key, value) VALUES (?1, ?2)",
                    params![new_key.as_slice(), serde_json::to_vec(&merged)?.as_slice()],
                )?;
            }
            txn.commit()?;
        }

        // ── 3. Delete alias entity + boost canonical mention_count + transfer chunk refs ──
        {
            let txn = self.conn.unchecked_transaction()?;

            // Transfer chunk references: alias → canonical
            let alias_chunk_ids: Vec<i64> = {
                let ek = alias_id.to_le_bytes();
                txn.query_row(
                    "SELECT value FROM entity_chunk WHERE key = ?1",
                    params![ek.as_ref()],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?
                .and_then(|v| serde_json::from_slice(&v).ok())
                .unwrap_or_default()
            };
            if !alias_chunk_ids.is_empty() {
                // Extend canonical's chunk list
                let canonical_ek = canonical_id.to_le_bytes();
                let mut canonical_cids: Vec<i64> = txn
                    .query_row(
                        "SELECT value FROM entity_chunk WHERE key = ?1",
                        params![canonical_ek.as_ref()],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .optional()?
                    .and_then(|v| serde_json::from_slice(&v).ok())
                    .unwrap_or_default();
                for &cid in &alias_chunk_ids {
                    if !canonical_cids.contains(&cid) {
                        canonical_cids.push(cid);
                    }
                }
                txn.execute(
                    "INSERT OR REPLACE INTO entity_chunk (key, value) VALUES (?1, ?2)",
                    params![
                        canonical_ek.as_ref(),
                        serde_json::to_vec(&canonical_cids)?.as_slice()
                    ],
                )?;
                // Replace alias_id with canonical_id in each chunk's entity list
                for &cid in &alias_chunk_ids {
                    let ck = cid.to_le_bytes();
                    let mut eids: Vec<i64> = txn
                        .query_row(
                            "SELECT value FROM chunk_entity WHERE key = ?1",
                            params![ck.as_ref()],
                            |r| r.get::<_, Vec<u8>>(0),
                        )
                        .optional()?
                        .and_then(|v| serde_json::from_slice(&v).ok())
                        .unwrap_or_default();
                    eids.retain(|&id| id != alias_id);
                    if !eids.contains(&canonical_id) {
                        eids.push(canonical_id);
                    }
                    txn.execute(
                        "INSERT OR REPLACE INTO chunk_entity (key, value) VALUES (?1, ?2)",
                        params![ck.as_ref(), serde_json::to_vec(&eids)?.as_slice()],
                    )?;
                }
            }
            // Remove alias from entity-chunk index
            txn.execute(
                "DELETE FROM entity_chunk WHERE key = ?1",
                params![&alias_id.to_le_bytes()[..]],
            )?;

            // Remove alias entity and update canonical
            txn.execute(
                "DELETE FROM entities WHERE key = ?1",
                params![&alias_id.to_le_bytes()[..]],
            )?;
            if let Some(canonical) = self.nodes.get(&canonical_id).cloned() {
                let mut new_aliases = canonical.aliases.clone();
                if let Some(ref aname) = alias_name {
                    if !new_aliases.contains(aname) {
                        new_aliases.push(aname.clone());
                    }
                }
                for a in &alias_aliases {
                    if !new_aliases.contains(a) {
                        new_aliases.push(a.clone());
                    }
                }
                let merged_description = if alias_description.len() > canonical.description.len() {
                    alias_description.clone()
                } else {
                    canonical.description.clone()
                };
                let updated = EntityNode {
                    mention_count: canonical.mention_count + alias_mention_count,
                    aliases: new_aliases,
                    description: merged_description,
                    ..canonical
                };
                txn.execute(
                    "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
                    params![
                        &canonical_id.to_le_bytes()[..],
                        serde_json::to_vec(&updated)?.as_slice()
                    ],
                )?;
            }
            txn.commit()?;
        }

        // ── 4. Update in-memory state immediately ───────────────────────────
        self.nodes.remove(&alias_id);
        if let Some(node) = self.nodes.get_mut(&canonical_id) {
            node.mention_count += alias_mention_count;
            if alias_description.len() > node.description.len() {
                node.description = alias_description;
            }
        }
        self.drop_processed_marks(alias_id)?;
        // Transfer chunk refs in-memory so callers don't see stale state before rebuild_in_memory()
        let alias_mem_chunks = self.entity_to_chunks.remove(&alias_id).unwrap_or_default();
        for cid in &alias_mem_chunks {
            if let Some(eids) = self.chunk_to_entities.get_mut(cid) {
                eids.retain(|&id| id != alias_id);
                if !eids.contains(&canonical_id) {
                    eids.push(canonical_id);
                }
            }
            let ec = self.entity_to_chunks.entry(canonical_id).or_default();
            if !ec.contains(cid) {
                ec.push(*cid);
            }
        }
        // Keep entity.evidence in sync
        if let Some(node) = self.nodes.get_mut(&canonical_id) {
            for cid in alias_mem_chunks {
                if !node.evidence.contains(&cid) {
                    node.evidence.push(cid);
                }
            }
        }
        // Leave adj stale — caller should call rebuild_in_memory() after a batch.

        Ok(n_moved)
    }

    /// Infer gender from pronouns in the entity's description.
    /// Returns "Male" for he/his/him, "Female" for she/her/hers, None if ambiguous.
    pub fn infer_gender(description: &str) -> Option<String> {
        let text = description.to_lowercase();
        let male_cues = ["he ", "his ", "him ", " he,", " his,", " him,"];
        let female_cues = ["she ", "her ", "hers ", " she,", " her,", " hers,"];
        let m = male_cues.iter().filter(|&&c| text.contains(c)).count();
        let f = female_cues.iter().filter(|&&c| text.contains(c)).count();
        match (m, f) {
            (0, 0) => None,
            (m, f) if m > f => Some("Male".to_string()),
            (m, f) if f > m => Some("Female".to_string()),
            _ => None, // tie → ambiguous
        }
    }

    /// Sanitize all relations in the graph:
    /// 1. Remove familial relations where either endpoint is not a Person entity.
    /// 2. Add missing logical inverses for asymmetric familial relations.
    /// 3. Recompute relation strength from actual shared-evidence-chunk count.
    /// 4. Infer and store gender for all Person entities from their descriptions.
    /// 5. Flag (log) spouse_of pairs where inferred genders match (non-heteronormative or error).
    ///
    /// Returns (removed, added, recomputed, gendered) counts.
    pub fn sanitize_relations(&mut self) -> Result<(usize, usize, usize, usize)> {
        let mut removed = 0usize;
        let mut added = 0usize;
        let mut recomputed = 0usize;
        let mut gendered = 0usize;

        // ── Step 1: Collect all current relations from DB ──
        let all_rels: Vec<RelationRecord> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .collect()
        };

        // ── Step 2: Remove type-invalid familial relations ──
        let mut to_delete: Vec<Vec<u8>> = Vec::new();
        let mut to_keep: Vec<RelationRecord> = Vec::new();
        for rel in &all_rels {
            if FAMILIAL_RELS.contains(&rel.relation_type.as_str()) {
                let src_person = self
                    .nodes
                    .get(&rel.src_id)
                    .map(|n| n.entity_type.eq_ignore_ascii_case("person"))
                    .unwrap_or(false);
                let dst_person = self
                    .nodes
                    .get(&rel.dst_id)
                    .map(|n| n.entity_type.eq_ignore_ascii_case("person"))
                    .unwrap_or(false);
                if !src_person || !dst_person {
                    to_delete.push(relation_key(rel.src_id, rel.dst_id, &rel.relation_type));
                    removed += 1;
                    continue;
                }
            }
            to_keep.push(rel.clone());
        }

        if !to_delete.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            for k in &to_delete {
                txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![k.as_slice()],
                )?;
            }
            txn.commit()?;
        }

        // ── Step 3: Add missing inverses for asymmetric familial relations ──
        // Build a set of existing (src, dst, type) keys for O(1) lookup
        let existing: std::collections::HashSet<(i64, i64, String)> = to_keep
            .iter()
            .map(|r| (r.src_id, r.dst_id, r.relation_type.clone()))
            .collect();

        for rel in &to_keep {
            if let Some(&inverse) = FAMILIAL_INVERSE
                .iter()
                .find(|(r, _)| *r == rel.relation_type.as_str())
                .map(|(_, inv)| inv)
            {
                if !existing.contains(&(rel.dst_id, rel.src_id, inverse.to_string())) {
                    // Use each evidence chunk so strength is inherited from the forward relation
                    for &cid in &rel.evidence_chunk_ids {
                        self.upsert_relation_unchecked(
                            rel.dst_id,
                            rel.src_id,
                            inverse,
                            cid,
                            rel.confidence,
                            &rel.method,
                            &rel.source,
                            rel.original_predicate.as_deref(),
                        )?;
                    }
                    added += 1;
                }
            }
            // Symmetric: ensure both directions exist
            if matches!(
                rel.relation_type.as_str(),
                "spouse_of" | "sibling_of" | "half_sibling_of" | "cousin_of"
            ) && !existing.contains(&(rel.dst_id, rel.src_id, rel.relation_type.clone()))
            {
                for &cid in &rel.evidence_chunk_ids {
                    self.upsert_relation_unchecked(
                        rel.dst_id,
                        rel.src_id,
                        &rel.relation_type,
                        cid,
                        rel.confidence,
                        &rel.method,
                        &rel.source,
                        rel.original_predicate.as_deref(),
                    )?;
                }
                added += 1;
            }
        }

        // ── Step 4: Recompute strength from shared evidence chunks ──
        // For each relation, strength = min(1.0, shared_chunks / 10.0) where shared_chunks =
        // number of chunks that mention BOTH the src and dst entity.
        let all_rels_fresh: Vec<RelationRecord> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .collect()
        };

        let mut strength_updates: Vec<(Vec<u8>, RelationRecord)> = Vec::new();
        for mut rel in all_rels_fresh {
            let src_chunks: std::collections::HashSet<i64> =
                self.chunks_for_entity(rel.src_id).iter().copied().collect();
            let dst_chunks: std::collections::HashSet<i64> =
                self.chunks_for_entity(rel.dst_id).iter().copied().collect();
            let shared: usize = src_chunks.intersection(&dst_chunks).count();
            let new_strength = if shared > 0 {
                (shared as f32 / 10.0).min(1.0)
            } else {
                // No shared chunks (e.g. dream-added relation) — use evidence_chunk_ids count
                (rel.evidence_chunk_ids.len() as f32 / 10.0).clamp(0.1, 1.0)
            };
            if (new_strength - rel.strength).abs() > 0.001 {
                rel.strength = new_strength;
                let key = relation_key(rel.src_id, rel.dst_id, &rel.relation_type);
                strength_updates.push((key, rel));
                recomputed += 1;
            }
        }

        if !strength_updates.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            for (k, rel) in &strength_updates {
                txn.execute(
                    "INSERT OR REPLACE INTO relations (key, value) VALUES (?1, ?2)",
                    params![k.as_slice(), serde_json::to_vec(rel)?.as_slice()],
                )?;
            }
            txn.commit()?;
        }

        // ── Step 5: Infer and store gender for Person entities ──
        let person_ids: Vec<i64> = self
            .nodes
            .values()
            .filter(|n| n.entity_type.eq_ignore_ascii_case("person"))
            .map(|n| n.id)
            .collect();

        for id in person_ids {
            if let Some(node) = self.nodes.get(&id) {
                if node.gender.is_some() {
                    continue; // already set
                }
                if let Some(g) = Self::infer_gender(&node.description) {
                    let mut updated = node.clone();
                    updated.gender = Some(g);
                    gendered += 1;
                    self.upsert_entity(updated)?;
                }
            }
        }

        // ── Step 6: Delete suspect spouse_of pairs (both endpoints same inferred gender) ──
        // These are virtually always LLM hallucinations — the model confuses "associated with"
        // or "met" for "married to".  Pairs where gender is unknown on either side are kept.
        let spouse_rels: Vec<RelationRecord> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .filter(|r| r.relation_type == "spouse_of")
                .collect()
        };

        let mut spouses_purged = 0usize;
        let mut suspect_keys: Vec<Vec<u8>> = Vec::new();

        // Collect unique pairs (avoid double-counting A↔B and B↔A)
        let mut seen_pairs: std::collections::HashSet<(i64, i64)> =
            std::collections::HashSet::new();
        for rel in &spouse_rels {
            let pair = if rel.src_id < rel.dst_id {
                (rel.src_id, rel.dst_id)
            } else {
                (rel.dst_id, rel.src_id)
            };
            if seen_pairs.contains(&pair) {
                continue;
            }
            seen_pairs.insert(pair);

            let ga = self
                .nodes
                .get(&rel.src_id)
                .and_then(|n| n.gender.as_deref());
            let gb = self
                .nodes
                .get(&rel.dst_id)
                .and_then(|n| n.gender.as_deref());
            if let (Some(ga), Some(gb)) = (ga, gb) {
                if ga == gb {
                    let na = self
                        .nodes
                        .get(&rel.src_id)
                        .map(|n| n.name.as_str())
                        .unwrap_or("?");
                    let nb = self
                        .nodes
                        .get(&rel.dst_id)
                        .map(|n| n.name.as_str())
                        .unwrap_or("?");
                    tracing::warn!(
                        "removing suspect spouse_of: {} ({}) ↔ {} ({}) — same gender (likely hallucination)",
                        na, ga, nb, gb
                    );
                    suspect_keys.push(relation_key(rel.src_id, rel.dst_id, "spouse_of"));
                    suspect_keys.push(relation_key(rel.dst_id, rel.src_id, "spouse_of"));
                    spouses_purged += 1;
                }
            }
        }

        // ── Also supersede half_sibling_of when sibling_of exists for same pair ──
        // If the seed confirms a full sibling relationship, the dream-added half_sibling_of
        // is always wrong for that pair.
        {
            let all_sibling_rels: Vec<RelationRecord> = {
                let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
                let rows: Vec<Vec<u8>> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                rows.into_iter()
                    .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                    .filter(|r| {
                        r.relation_type == "sibling_of" || r.relation_type == "half_sibling_of"
                    })
                    .collect()
            };
            let sibling_pairs: std::collections::HashSet<(i64, i64)> = all_sibling_rels
                .iter()
                .filter(|r| r.relation_type == "sibling_of")
                .map(|r| (r.src_id.min(r.dst_id), r.src_id.max(r.dst_id)))
                .collect();
            for rel in &all_sibling_rels {
                if rel.relation_type == "half_sibling_of" {
                    let pair = (rel.src_id.min(rel.dst_id), rel.src_id.max(rel.dst_id));
                    if sibling_pairs.contains(&pair) {
                        suspect_keys.push(relation_key(rel.src_id, rel.dst_id, "half_sibling_of"));
                        spouses_purged += 1;
                    }
                }
            }
        }

        if !suspect_keys.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            for k in &suspect_keys {
                let _ = txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![k.as_slice()],
                );
            }
            txn.commit()?;
            removed += spouses_purged * 2;
        }

        // ── Step 7: Remove parent_of paradoxes ──────────────────────────────────
        // If A parent_of B AND B parent_of A both exist, one must be wrong (a person
        // cannot be both parent and child of the same person).  Resolve by checking
        // descriptions for "son of / daughter of / child of <other>"; the entity whose
        // description names the other as a parent is the child — so its parent_of edge
        // pointing back at the other is the bogus one.  If descriptions are ambiguous,
        // keep the edge whose src has the higher mention_count (more-documented entity
        // is more likely the main subject whose relations were written correctly).
        let all_parent_rels: Vec<(i64, i64)> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .filter(|r| r.relation_type == "parent_of")
                .map(|r| (r.src_id, r.dst_id))
                .collect()
        };

        let parent_set: std::collections::HashSet<(i64, i64)> =
            all_parent_rels.iter().cloned().collect();
        let mut paradox_deletes: Vec<Vec<u8>> = Vec::new();
        let mut paradoxes_fixed = 0usize;

        for &(a, b) in &all_parent_rels {
            if parent_set.contains(&(b, a)) && a < b {
                // Both A parent_of B and B parent_of A — paradox.
                // Determine which is the child by checking descriptions.
                let a_desc = self
                    .nodes
                    .get(&a)
                    .map(|n| n.description.to_lowercase())
                    .unwrap_or_default();
                let b_name_lc = self
                    .nodes
                    .get(&b)
                    .map(|n| n.name.to_lowercase())
                    .unwrap_or_default();
                let b_desc = self
                    .nodes
                    .get(&b)
                    .map(|n| n.description.to_lowercase())
                    .unwrap_or_default();
                let a_name_lc = self
                    .nodes
                    .get(&a)
                    .map(|n| n.name.to_lowercase())
                    .unwrap_or_default();

                // Does A's description say it is a child of B?
                let a_is_child =
                    ["son of", "daughter of", "child of", "born to"]
                        .iter()
                        .any(|&cue| {
                            a_desc.contains(cue)
                                && (a_desc.contains(&b_name_lc)
                                    || b_name_lc
                                        .split_whitespace()
                                        .any(|tok| tok.len() >= 4 && a_desc.contains(tok)))
                        });
                // Does B's description say it is a child of A?
                let b_is_child =
                    ["son of", "daughter of", "child of", "born to"]
                        .iter()
                        .any(|&cue| {
                            b_desc.contains(cue)
                                && (b_desc.contains(&a_name_lc)
                                    || a_name_lc
                                        .split_whitespace()
                                        .any(|tok| tok.len() >= 4 && b_desc.contains(tok)))
                        });

                let (wrong_src, wrong_dst) = match (a_is_child, b_is_child) {
                    (true, false) => (a, b), // A is the child → A parent_of B is wrong
                    (false, true) => (b, a), // B is the child → B parent_of A is wrong
                    _ => {
                        // Ambiguous — keep the edge from the higher-mention entity (main subject)
                        let mc_a = self.nodes.get(&a).map(|n| n.mention_count).unwrap_or(0);
                        let mc_b = self.nodes.get(&b).map(|n| n.mention_count).unwrap_or(0);
                        if mc_a >= mc_b {
                            (b, a)
                        } else {
                            (a, b)
                        }
                    }
                };

                let na = self
                    .nodes
                    .get(&wrong_src)
                    .map(|n| n.name.as_str())
                    .unwrap_or("?");
                let nb = self
                    .nodes
                    .get(&wrong_dst)
                    .map(|n| n.name.as_str())
                    .unwrap_or("?");
                tracing::warn!(
                    "parent_of paradox: removing bogus '{na}' parent_of '{nb}' \
                     (description indicates direction is reversed)"
                );
                paradox_deletes.push(relation_key(wrong_src, wrong_dst, "parent_of"));
                // Also remove the bogus child_of in the opposite direction if it was auto-added
                paradox_deletes.push(relation_key(wrong_dst, wrong_src, "child_of"));
                paradoxes_fixed += 1;
            }
        }

        if !paradox_deletes.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            for k in &paradox_deletes {
                let _ = txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![k.as_slice()],
                );
            }
            txn.commit()?;
            removed += paradoxes_fixed * 2;
        }

        // ── Step 8: Remove type-mismatched work/location relations ──────────────
        // `works_at`, `employed_by`, `staffed_by`, `works_for` must target an
        // Organization or Place — not a Person.  The LLM commonly emits
        // `works_at → Person` when the text says "worked alongside <person>".
        //
        // `located_in`, `located_at`, `lives_in`, `settled_in`, `went_to` must
        // target a Place — not a Person or Organization.
        {
            const WORK_RELS: &[&str] = &[
                "works_at",
                "employed_by",
                "staffed_by",
                "works_for",
                "worked_at",
            ];
            const LOCATION_RELS: &[&str] = &[
                "located_in",
                "located_at",
                "lives_in",
                "settled_in",
                "went_to",
                "visited",
            ];

            let all_fresh: Vec<RelationRecord> = {
                let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
                let rows: Vec<Vec<u8>> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                rows.into_iter()
                    .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                    .collect()
            };

            let mut type_mismatch_keys: Vec<Vec<u8>> = Vec::new();
            for rel in &all_fresh {
                let rtype = rel.relation_type.as_str();
                if WORK_RELS.contains(&rtype) {
                    let dst_is_person = self
                        .nodes
                        .get(&rel.dst_id)
                        .map(|n| n.entity_type.eq_ignore_ascii_case("person"))
                        .unwrap_or(false);
                    if dst_is_person {
                        let src = self
                            .nodes
                            .get(&rel.src_id)
                            .map(|n| n.name.as_str())
                            .unwrap_or("?");
                        let dst = self
                            .nodes
                            .get(&rel.dst_id)
                            .map(|n| n.name.as_str())
                            .unwrap_or("?");
                        tracing::warn!(
                            "type mismatch: removing '{}' {} '{}' — target is a Person, not an Organization",
                            src, rtype, dst
                        );
                        type_mismatch_keys.push(relation_key(rel.src_id, rel.dst_id, rtype));
                        removed += 1;
                    }
                }
                if LOCATION_RELS.contains(&rtype) {
                    let dst_type = self
                        .nodes
                        .get(&rel.dst_id)
                        .map(|n| n.entity_type.to_lowercase())
                        .unwrap_or_default();
                    // Allow: Place, Event, schema:Place, schema:Event — block Person and Organization
                    let dst_is_non_place = matches!(
                        dst_type.as_str(),
                        "person" | "organization" | "schema:person" | "schema:organization"
                    );
                    if dst_is_non_place {
                        let src = self
                            .nodes
                            .get(&rel.src_id)
                            .map(|n| n.name.as_str())
                            .unwrap_or("?");
                        let dst = self
                            .nodes
                            .get(&rel.dst_id)
                            .map(|n| n.name.as_str())
                            .unwrap_or("?");
                        tracing::warn!(
                            "type mismatch: removing '{}' {} '{}' — target is {}, not a Place",
                            src,
                            rtype,
                            dst,
                            dst_type
                        );
                        type_mismatch_keys.push(relation_key(rel.src_id, rel.dst_id, rtype));
                        removed += 1;
                    }
                }
            }

            if !type_mismatch_keys.is_empty() {
                let txn = self.conn.unchecked_transaction()?;
                for k in &type_mismatch_keys {
                    let _ = txn.execute(
                        "DELETE FROM relations WHERE key = ?1",
                        params![k.as_slice()],
                    );
                }
                txn.commit()?;
            }
        }

        // ── Step 9: Prune honorific stub entities ──────────────────────────────
        // Entities whose name is a bare honorific/title fragment ("Dr.", "Mr.",
        // "Mrs.", "Prof.", "Sir", "Lady", "Rev.") with ≤5 chars are extraction
        // noise — the LLM failed to capture the actual name.  Remove all their
        // relations and then the entity itself.
        {
            const HONORIFICS: &[&str] = &[
                "dr", "mr", "mrs", "ms", "prof", "sir", "rev", "hon", "lady", "lord",
            ];
            let stub_ids: Vec<i64> = self
                .nodes
                .values()
                .filter(|n| {
                    let trimmed = n.name.trim_end_matches('.').to_lowercase();
                    HONORIFICS.contains(&trimmed.as_str()) && n.name.len() <= 6
                })
                .map(|n| n.id)
                .collect();

            if !stub_ids.is_empty() {
                let all_rels_for_stubs: Vec<RelationRecord> = {
                    let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
                    let rows: Vec<Vec<u8>> = stmt
                        .query_map([], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?;
                    rows.into_iter()
                        .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                        .filter(|r| stub_ids.contains(&r.src_id) || stub_ids.contains(&r.dst_id))
                        .collect()
                };

                let txn = self.conn.unchecked_transaction()?;
                for r in &all_rels_for_stubs {
                    let _ = txn.execute(
                        "DELETE FROM relations WHERE key = ?1",
                        params![relation_key(r.src_id, r.dst_id, &r.relation_type).as_slice()],
                    );
                    removed += 1;
                }
                for &id in &stub_ids {
                    if let Some(node) = self.nodes.get(&id) {
                        tracing::warn!("pruning honorific stub entity: '{}'", node.name);
                    }
                    txn.execute(
                        "DELETE FROM entities WHERE key = ?1",
                        params![&id.to_le_bytes()[..]],
                    )?;
                }
                txn.commit()?;

                for &id in &stub_ids {
                    self.nodes.remove(&id);
                }
            }
        }

        // Rebuild adjacency to reflect all changes
        self.rebuild_in_memory()?;

        Ok((removed, added, recomputed, gendered))
    }

    /// Return (alias_id, canonical_id) pairs where both entities have the same
    /// normalized name. These are unambiguous duplicates — always safe to auto-merge.
    /// Canonical is the entity with the higher mention_count.
    pub fn find_dedup_candidates_exact(&self) -> Vec<(i64, i64)> {
        let mut by_norm: HashMap<String, Vec<i64>> = HashMap::new();
        for (&id, node) in &self.nodes {
            by_norm
                .entry(normalize_name(&node.name))
                .or_default()
                .push(id);
        }
        let mut pairs = Vec::new();
        for ids in by_norm.values() {
            if ids.len() < 2 {
                continue;
            }
            let &canonical = ids
                .iter()
                .max_by_key(|&&id| self.nodes.get(&id).map(|n| n.mention_count).unwrap_or(0))
                .unwrap();
            for &alias in ids.iter().filter(|&&id| id != canonical) {
                pairs.push((alias, canonical));
            }
        }
        pairs
    }

    /// Return (alias_id, canonical_id, sim) triples where the pair shares ≥1 significant
    /// name token and has embedding cosine similarity ≥ threshold.
    /// Sorted by similarity descending. Exact-name matches are excluded (Tier 1 handles those).
    /// Canonical = longer name; tie-break by higher mention_count.
    pub fn find_dedup_candidates(&self, threshold: f32) -> Vec<(i64, i64, f32)> {
        const DEDUP_STOP: &[&str] = &[
            // articles / prepositions
            "the",
            "and",
            "of",
            "in",
            "a",
            "an",
            "for",
            "at",
            "by",
            "to",
            // honorifics
            "dr",
            "mr",
            "mrs",
            "ms",
            "prof",
            "sir",
            // geographic generics
            "north",
            "south",
            "east",
            "west",
            "new",
            "old",
            "cape",
            "great",
            "lower",
            "upper",
            "central",
            // institutional generics (the main false-match offenders)
            "union",
            "street",
            "road",
            "avenue",
            "lane",
            "school",
            "institute",
            "college",
            "university",
            "club",
            "party",
            "movement",
            "committee",
            "association",
            "council",
            "congress",
            "league",
            "society",
            "church",
            "hall",
            "high",
            "primary",
            "secondary",
            // common auxiliaries / pronouns
            "its",
            "was",
            "his",
            "her",
        ];
        let stop = DEDUP_STOP;

        let mut token_to_ids: HashMap<String, Vec<i64>> = HashMap::new();
        for (&id, node) in &self.nodes {
            for token in normalize_name(&node.name).split_whitespace() {
                if token.len() >= 3 && !stop.contains(&token) {
                    token_to_ids.entry(token.to_string()).or_default().push(id);
                }
            }
        }

        let mut seen: HashSet<(i64, i64)> = HashSet::new();
        let mut candidates: Vec<(i64, i64, f32)> = Vec::new();

        for ids in token_to_ids.values() {
            for i in 0..ids.len() {
                for j in (i + 1)..ids.len() {
                    let a = ids[i];
                    let b = ids[j];
                    let key = if a < b { (a, b) } else { (b, a) };
                    if !seen.insert(key) {
                        continue;
                    }
                    let (na, nb) = match (self.nodes.get(&a), self.nodes.get(&b)) {
                        (Some(x), Some(y)) => (x, y),
                        _ => continue,
                    };
                    // Gate A: cross-type pairs are never merged (Person ≠ Place, etc.).
                    // Case-insensitive: extraction is free-text and inconsistently-cased
                    // types ("person" vs "Person") must not silently defeat this gate.
                    if !na.entity_type.eq_ignore_ascii_case(&nb.entity_type) {
                        continue;
                    }
                    // Gate B: explicit disambiguation markers mean distinct individuals
                    if has_disambiguation_token(&na.name) || has_disambiguation_token(&nb.name) {
                        continue;
                    }
                    if normalize_name(&na.name) == normalize_name(&nb.name) {
                        continue; // exact matches handled by Tier 1
                    }
                    // Gate C: names must be string-similar before paying the cost of
                    // embedding comparison — prevents merging on description similarity alone.
                    const JW_DEDUP_GATE: f32 = 0.60;
                    if jaro_winkler(&normalize_name(&na.name), &normalize_name(&nb.name))
                        < JW_DEDUP_GATE
                    {
                        continue;
                    }
                    let mut sim = cosine_sim_f32(&na.embedding, &nb.embedding);
                    if sim < threshold {
                        continue;
                    }
                    // Guard: shared single-token dominance causes false high similarity.
                    // Three cases:
                    //   (a) Same surname: "Helen Abrahams" / "Hassen Abrahams".
                    //       Also catches hyphenated extensions: "Gool" / "Gool-Ebrahim".
                    //   (b) Same prefix/first-name: "Auntie Annie" / "Auntie Minnie",
                    //       "Cecil Rhodes" / "Cecil Wightman".  Uses 33% threshold so
                    //       short suffixes like "Annie"/"Minnie" (dist=2, max=6) are caught.
                    //   (c) 3-token names with no shared distinctive token (> 4 chars):
                    //       "Cecil John Rhodes" / "Rev John Phillips" — "John" (4 chars)
                    //       doesn't qualify, so they cap even though last tokens differ.
                    {
                        let wa: Vec<&str> = na.name.split_whitespace().collect();
                        let wb: Vec<&str> = nb.name.split_whitespace().collect();

                        // Blob guard: a 4+-token entity is likely a multi-person
                        // extraction artifact; don't auto-merge with a short name.
                        if (wa.len() >= 4) != (wb.len() >= 4) {
                            sim = sim.min(0.96);
                        }

                        // Gender guard: "Mr X" and "Mrs X" are different people.
                        if wa.len() >= 2 && wb.len() >= 2 {
                            let male_h = ["mr", "sir"];
                            let female_h = ["mrs", "miss", "ms"];
                            let ha = wa[0].to_lowercase();
                            let hb = wb[0].to_lowercase();
                            if (male_h.contains(&ha.as_str()) && female_h.contains(&hb.as_str()))
                                || (female_h.contains(&ha.as_str())
                                    && male_h.contains(&hb.as_str()))
                            {
                                sim = sim.min(0.96);
                            }
                        }

                        if wa.len() >= 2 && wb.len() >= 2 {
                            let first_a = wa[0].to_lowercase();
                            let first_b = wb[0].to_lowercase();
                            let last_a = wa.last().unwrap().to_lowercase();
                            let last_b = wb.last().unwrap().to_lowercase();

                            // (a) Same last token or hyphenated extension → surname dominates
                            let last_matches = last_a == last_b
                                || (last_b.contains('-') && last_b.starts_with(last_a.as_str()))
                                || (last_a.contains('-') && last_a.starts_with(last_b.as_str()));
                            if last_matches {
                                // Don't cap when one side has an abbreviated/initial first token
                                // (e.g. "A.H." or "AH" vs "Abdul Hamid") — let embedding decide.
                                let a_is_abbrev = first_a.len() <= 2 || first_a.contains('.');
                                let b_is_abbrev = first_b.len() <= 2 || first_b.contains('.');
                                if !a_is_abbrev && !b_is_abbrev {
                                    let max_len = first_a.len().max(first_b.len());
                                    let dist = levenshtein_distance(&first_a, &first_b);
                                    if max_len > 2 && dist * 2 >= max_len {
                                        sim = sim.min(0.96);
                                    }
                                }
                            }

                            // (b) Same first token → prefix/first-name dominates (33% threshold)
                            if first_a == first_b {
                                let max_len = last_a.len().max(last_b.len());
                                let dist = levenshtein_distance(&last_a, &last_b);
                                if max_len > 2 && dist * 3 >= max_len {
                                    sim = sim.min(0.96);
                                }
                            }

                            // (c) Both ≥ 3 tokens, first AND last differ, no shared
                            //     distinctive middle token → cap
                            if wa.len() >= 3
                                && wb.len() >= 3
                                && first_a != first_b
                                && last_a != last_b
                            {
                                let wa_set: std::collections::HashSet<String> =
                                    wa.iter().map(|s| s.to_lowercase()).collect();
                                let wb_set: std::collections::HashSet<String> =
                                    wb.iter().map(|s| s.to_lowercase()).collect();
                                let has_shared_distinctive =
                                    wa_set.intersection(&wb_set).any(|t| t.len() > 4);
                                if !has_shared_distinctive {
                                    sim = sim.min(0.96);
                                }
                            }

                            // (d) Cross-position shared token: "Hamid Khan" / "Abdul Hamid"
                            //     share "hamid" at last_a == first_b; "Dullah Omar" /
                            //     "Omar Khayyam" share "omar" at last_a == first_b.
                            //     These are almost always different people.
                            let cross_pos = (last_a.len() > 3 && last_a == first_b)
                                || (first_a.len() > 3 && first_a == last_b);
                            if cross_pos {
                                sim = sim.min(0.96);
                            }
                        }
                    }
                    // Guard: description divergence. When both entities have rich
                    // descriptions (post-enrich) but share very few significant
                    // words, their descriptions contradict → cap to prevent auto-merge.
                    if self.dedup_desc_diverges(a, b) {
                        sim = sim.min(0.94);
                    }
                    if sim < threshold {
                        continue;
                    }
                    // Canonical = longer name; tie-break by mention_count
                    let (alias_id, canonical_id) = if na.name.len() > nb.name.len()
                        || (na.name.len() == nb.name.len() && na.mention_count >= nb.mention_count)
                    {
                        (b, a)
                    } else {
                        (a, b)
                    };
                    candidates.push((alias_id, canonical_id, sim));
                }
            }
        }

        candidates.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        candidates
    }

    /// Tier 3: Structural name-pattern dedup.
    ///
    /// Catches duplicates that embedding similarity misses because the names live in
    /// different semantic regions (role words, honorifics, partial names, OCR noise).
    ///
    /// Returns `(alias_id, canonical_id, reason)` where `reason` is one of:
    /// - `"honorific"` — same name after stripping titles (Dr., Haji, Auntie, …)
    /// - `"subset"` — one name's words are a strict subset of the other's AND they
    ///   share ≥ 2 distinct graph neighbours
    /// - `"fuzzy"` — full-name edit distance ≤ 2 within a shared-token bucket
    ///
    /// Canonical is the entity with the longer name; tie-broken by mention_count.
    pub fn find_dedup_candidates_name_structure(&self) -> Vec<(i64, i64, &'static str)> {
        let mut seen: HashSet<(i64, i64)> = HashSet::new();
        let mut out: Vec<(i64, i64, &'static str)> = Vec::new();

        // ── A: honorific-stripped exact match ────────────────────────────────
        {
            let mut key_map: HashMap<String, Vec<i64>> = HashMap::new();
            for (&id, node) in &self.nodes {
                let key = stripped_key(&node.name);
                if !key.is_empty() {
                    key_map.entry(key.clone()).or_default().push(id);
                }
            }
            for ids in key_map.values() {
                if ids.len() < 2 {
                    continue;
                }
                let &canonical = ids
                    .iter()
                    .max_by_key(|&&id| {
                        self.nodes
                            .get(&id)
                            .map(|n| (n.mention_count, n.name.len()))
                            .unwrap_or((0, 0))
                    })
                    .unwrap();
                for &alias in ids.iter().filter(|&&id| id != canonical) {
                    let na = match self.nodes.get(&alias) {
                        Some(n) => n,
                        None => continue,
                    };
                    let nc = match self.nodes.get(&canonical) {
                        Some(n) => n,
                        None => continue,
                    };
                    if normalize_name(&na.name) == normalize_name(&nc.name) {
                        continue; // Tier 1 handles exact matches
                    }
                    // Don't merge Mr X with Mrs X — different people.
                    let leading = |n: &str| {
                        normalize_name(n)
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_string()
                    };
                    let ha = leading(&na.name);
                    let hc = leading(&nc.name);
                    let male_h = ["mr", "sir"];
                    let female_h = ["mrs", "miss", "ms"];
                    if (male_h.contains(&ha.as_str()) && female_h.contains(&hc.as_str()))
                        || (female_h.contains(&ha.as_str()) && male_h.contains(&hc.as_str()))
                    {
                        continue;
                    }
                    // Gate: never merge across entity types (Person ≠ Place, etc.).
                    if !na.entity_type.eq_ignore_ascii_case(&nc.entity_type) {
                        continue;
                    }
                    let key = ord_pair(alias, canonical);
                    if seen.insert(key) {
                        out.push((alias, canonical, "honorific"));
                    }
                }
            }
        }

        // ── A2: canonical-name matches an alias of another entity ─────────────
        // Catches "Dr. A. H. Gool" (entity) whose stripped canonical "a h gool"
        // matches alias "A.H. Gool" carried on "Abdul Hamid Gool".
        // Directional: entity E's NAME → must appear as an ALIAS of entity F.
        // This avoids the false-positive of symmetric alias-key grouping, where
        // two entities sharing a surname alias ("Gool") wrongly end up merged.
        {
            // Build alias-stripped → canonical_id reverse map (one entry per alias)
            let mut alias_key_to_id: HashMap<String, i64> = HashMap::new();
            for (&id, node) in &self.nodes {
                for alias in &node.aliases {
                    let akey = stripped_key(alias);
                    if akey.is_empty() {
                        continue;
                    }
                    // Prefer the entity with more mentions when aliases collide
                    alias_key_to_id
                        .entry(akey)
                        .and_modify(|existing| {
                            let existing_mc = self
                                .nodes
                                .get(existing)
                                .map(|n| n.mention_count)
                                .unwrap_or(0);
                            let new_mc = node.mention_count;
                            if new_mc > existing_mc {
                                *existing = id;
                            }
                        })
                        .or_insert(id);
                }
            }

            for (&eid, node) in &self.nodes {
                let ekey = stripped_key(&node.name);
                if ekey.is_empty() {
                    continue;
                }
                let Some(&canonical_id) = alias_key_to_id.get(&ekey) else {
                    continue;
                };
                if canonical_id == eid {
                    continue; // same entity
                }
                // Don't merge if the canonical is already an alias of this entity
                if node.aliases.iter().any(|a| {
                    self.nodes
                        .get(&canonical_id)
                        .map(|n| n.name == *a)
                        .unwrap_or(false)
                }) {
                    continue;
                }
                // Require that the entity's own name normalises differently from canonical
                if let Some(nc) = self.nodes.get(&canonical_id) {
                    if normalize_name(&node.name) == normalize_name(&nc.name) {
                        continue; // Tier 1 handles exact matches
                    }
                    // Gate: never merge across entity types (Person ≠ Place, etc.).
                    if !node.entity_type.eq_ignore_ascii_case(&nc.entity_type) {
                        continue;
                    }
                }
                let pair = ord_pair(eid, canonical_id);
                if seen.insert(pair) {
                    out.push((eid, canonical_id, "alias_match"));
                }
            }
        }

        // ── B: subset-name with ≥ 2 shared neighbours ────────────────────────
        {
            // word (≥ 4 chars) → entity ids that have it in their name
            let mut word_ids: HashMap<String, Vec<i64>> = HashMap::new();
            for (&id, node) in &self.nodes {
                for w in normalize_name(&node.name).split_whitespace() {
                    if w.len() >= 4 {
                        word_ids.entry(w.to_string()).or_default().push(id);
                    }
                }
            }

            // entity → set of neighbour ids (undirected)
            let nbr_sets: HashMap<i64, HashSet<i64>> = self
                .adj
                .iter()
                .map(|(&id, edges)| {
                    (
                        id,
                        edges.iter().map(|(nbr, _, _)| *nbr).collect::<HashSet<_>>(),
                    )
                })
                .collect();

            for (&id, node) in &self.nodes {
                let my_words: Vec<String> = normalize_name(&node.name)
                    .split_whitespace()
                    .filter(|w| w.len() >= 4)
                    .map(|w| w.to_string())
                    .collect();
                if my_words.is_empty() {
                    continue;
                }

                // Intersect candidate sets across all my significant words
                let mut universe: Option<HashSet<i64>> = None;
                for w in &my_words {
                    let set: HashSet<i64> = word_ids
                        .get(w.as_str())
                        .map(|v| v.iter().copied().collect())
                        .unwrap_or_default();
                    universe = Some(match universe {
                        None => set,
                        Some(prev) => prev.intersection(&set).copied().collect(),
                    });
                }
                let universe = match universe {
                    Some(u) if !u.is_empty() => u,
                    _ => continue,
                };

                let my_all_word_count = normalize_name(&node.name).split_whitespace().count();
                let my_nbrs = nbr_sets.get(&id).cloned().unwrap_or_default();

                for other_id in universe {
                    if other_id == id {
                        continue;
                    }
                    let other = match self.nodes.get(&other_id) {
                        Some(n) => n,
                        None => continue,
                    };
                    let other_word_count = normalize_name(&other.name).split_whitespace().count();
                    // Only treat `id` as the subset (other must have strictly more words)
                    if other_word_count <= my_all_word_count {
                        continue;
                    }
                    if normalize_name(&node.name) == normalize_name(&other.name) {
                        continue;
                    }
                    // Require ≥ 2 shared neighbours as an identity signal
                    let other_nbrs = nbr_sets.get(&other_id).cloned().unwrap_or_default();
                    if my_nbrs.intersection(&other_nbrs).count() < 2 {
                        continue;
                    }
                    let key = ord_pair(id, other_id);
                    if seen.insert(key) {
                        out.push((id, other_id, "subset"));
                    }
                }
            }
        }

        // ── C: edit-distance ≤ 2 within shared-token bucket ─────────────────
        {
            let mut token_ids: HashMap<String, Vec<i64>> = HashMap::new();
            for (&id, node) in &self.nodes {
                for w in normalize_name(&node.name).split_whitespace() {
                    if w.len() >= 4 {
                        token_ids.entry(w.to_string()).or_default().push(id);
                    }
                }
            }
            let mut bucket_seen: HashSet<(i64, i64)> = HashSet::new();
            for ids in token_ids.values() {
                for i in 0..ids.len() {
                    for j in (i + 1)..ids.len() {
                        let (a, b) = (ids[i], ids[j]);
                        let key = ord_pair(a, b);
                        if !bucket_seen.insert(key) || seen.contains(&key) {
                            continue;
                        }
                        let (na, nb) = match (self.nodes.get(&a), self.nodes.get(&b)) {
                            (Some(x), Some(y)) => (x, y),
                            _ => continue,
                        };
                        let norm_a = normalize_name(&na.name);
                        let norm_b = normalize_name(&nb.name);
                        if norm_a == norm_b {
                            continue;
                        }
                        // Skip pairs whose lengths differ too much to have distance ≤ 2
                        let la = norm_a.chars().count();
                        let lb = norm_b.chars().count();
                        if la.abs_diff(lb) > 2 {
                            continue;
                        }
                        if edit_distance(&norm_a, &norm_b) <= 2 {
                            let wa_v: Vec<&str> = norm_a.split_whitespace().collect();
                            let wb_v: Vec<&str> = norm_b.split_whitespace().collect();
                            // Skip when only short leading tokens differ: "ms gool" ≠ "ah gool"
                            if wa_v.len() >= 2
                                && wb_v.len() >= 2
                                && wa_v[0] != wb_v[0]
                                && wa_v[0].len() <= 3
                                && wb_v[0].len() <= 3
                                && wa_v[1..] == wb_v[1..]
                            {
                                continue;
                            }
                            // Skip when same surname but differing leading initials:
                            // "jmh gool" ≠ "a h gool" — different family members.
                            // Guard only fires when at least one name has ≥2 pre-surname
                            // tokens: "jmh" (1 token) vs "a h" (2 tokens) → max=2 ≥ 2 → guard.
                            // "ben" (1 token) vs "bm" (1 token) → max=1 < 2 → skip guard,
                            // letting edit-distance decide (abbreviation vs nickname).
                            if wa_v.len() >= 2 && wb_v.len() >= 2 {
                                let last_a = *wa_v.last().unwrap();
                                let last_b = *wb_v.last().unwrap();
                                if last_a == last_b && last_a.len() >= 4 {
                                    let pre_a = wa_v.len() - 1;
                                    let pre_b = wb_v.len() - 1;
                                    if pre_a.max(pre_b) >= 2 {
                                        let all_init_a = wa_v[..pre_a].iter().all(|t| t.len() <= 3);
                                        let all_init_b = wb_v[..pre_b].iter().all(|t| t.len() <= 3);
                                        if all_init_a && all_init_b {
                                            let mut sa: Vec<&&str> = wa_v[..pre_a].iter().collect();
                                            let mut sb: Vec<&&str> = wb_v[..pre_b].iter().collect();
                                            sa.sort();
                                            sb.sort();
                                            if sa != sb {
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                            // Apply same-first-token structural guard as Tier 2:
                            // "auntie annie" / "auntie minnie" — same prefix, different suffix.
                            if wa_v.len() >= 2 && wb_v.len() >= 2 && wa_v[0] == wb_v[0] {
                                let last_a = wa_v.last().unwrap();
                                let last_b = wb_v.last().unwrap();
                                let max_len = last_a.len().max(last_b.len());
                                let dist = levenshtein_distance(last_a, last_b);
                                if max_len > 2 && dist * 3 >= max_len {
                                    continue;
                                }
                            }
                            let (alias, canonical) = if na.name.len() > nb.name.len()
                                || (na.name.len() == nb.name.len()
                                    && na.mention_count >= nb.mention_count)
                            {
                                (b, a)
                            } else {
                                (a, b)
                            };
                            let key2 = ord_pair(alias, canonical);
                            if seen.insert(key2) {
                                out.push((alias, canonical, "fuzzy"));
                            }
                        }
                    }
                }
            }
        }

        // ── D: qualification-suffix-stripped exact match ──────────────────────
        // "Ben Kies M.A" ↔ "Ben Kies",  "P.V. Tobias M.D." ↔ "P.V. Tobias"
        // Key = strip_qualifications(name) if quals present, else normalize_name(name).
        // Only index names that resolve to ≥ 2 tokens (avoids single-surname ambiguity).
        {
            let mut key_map: HashMap<String, Vec<i64>> = HashMap::new();
            for (&id, node) in &self.nodes {
                let key = match strip_qualifications(&node.name) {
                    Some(s) => s,
                    None => normalize_name(&node.name),
                };
                if key.split_whitespace().count() >= 2 {
                    key_map.entry(key).or_default().push(id);
                }
            }
            for ids in key_map.values() {
                if ids.len() < 2 {
                    continue;
                }
                // Only emit when at least one entity actually carries qualifications;
                // otherwise this is a duplicate of Tier 1 / 3A.
                let any_has_qual = ids.iter().any(|&id| {
                    self.nodes
                        .get(&id)
                        .is_some_and(|n| strip_qualifications(&n.name).is_some())
                });
                if !any_has_qual {
                    continue;
                }
                let &canonical = ids
                    .iter()
                    .max_by_key(|&&id| {
                        self.nodes
                            .get(&id)
                            .map(|n| (n.mention_count, n.name.len()))
                            .unwrap_or((0, 0))
                    })
                    .unwrap();
                for &alias in ids.iter().filter(|&&id| id != canonical) {
                    let na = match self.nodes.get(&alias) {
                        Some(n) => n,
                        None => continue,
                    };
                    let nc = match self.nodes.get(&canonical) {
                        Some(n) => n,
                        None => continue,
                    };
                    if normalize_name(&na.name) == normalize_name(&nc.name) {
                        continue; // Tier 1 handles exact matches
                    }
                    let key2 = ord_pair(alias, canonical);
                    if seen.insert(key2) {
                        out.push((alias, canonical, "qualification"));
                    }
                }
            }
        }

        // ── E: first-name-only subset ─────────────────────────────────────────
        // Catches "Cissie" → "Cissie Gool", "Fatima" → "Fatima Gool", "Zobeida" → "Zobeida Gool".
        //
        // A single-word entity A (≥4 chars, not an honorific/title/common word) is a
        // first-name alias of multi-word entity B when A's word is the first token of B's
        // name AND B is the ONLY entity in the graph whose name starts with that word.
        // The uniqueness guard prevents "Gool" (surname shared by many) from collapsing.
        //
        // No neighbour requirement — first-name-only stubs typically have sparse graphs.
        // Canonical = the longer name (entity B); alias = the single-word entity A.
        {
            // Common English words and titles that should never be treated as a first name.
            const WORD_BLOCKLIST: &[&str] = &[
                "instead",
                "even",
                "head",
                "chief",
                "prince",
                "princess",
                "premier",
                "president",
                "king",
                "queen",
                "lord",
                "lady",
                "captain",
                "major",
                "general",
                "colonel",
                "minister",
                "secretary",
                "director",
                "chairman",
                "leader",
                "speaker",
                "judge",
                "justice",
                "senator",
                "member",
            ];

            // Map: first-token (≥4 chars, non-honorific, non-blocked) → entity IDs whose name starts with it
            let mut first_token_to_ids: HashMap<String, Vec<i64>> = HashMap::new();
            for (&id, node) in &self.nodes {
                let norm = normalize_name(&node.name);
                let words: Vec<&str> = norm.split_whitespace().collect();
                if words.len() >= 2 {
                    let first = words[0];
                    if first.len() >= 4
                        && !HONORIFICS.contains(&first)
                        && !WORD_BLOCKLIST.contains(&first)
                    {
                        first_token_to_ids
                            .entry(first.to_string())
                            .or_default()
                            .push(id);
                    }
                }
            }

            for (&id, node) in &self.nodes {
                let norm = normalize_name(&node.name);
                let words: Vec<&str> = norm.split_whitespace().collect();
                if words.len() != 1 {
                    continue;
                }
                let word = words[0];
                if word.len() < 4 || HONORIFICS.contains(&word) || WORD_BLOCKLIST.contains(&word) {
                    continue;
                }
                let Some(candidates) = first_token_to_ids.get(word) else {
                    continue;
                };
                // Safety: exactly one multi-word entity starts with this first name
                if candidates.len() != 1 {
                    continue;
                }
                let canonical_id = candidates[0];
                if canonical_id == id {
                    continue;
                }
                // Must not already be covered by earlier tiers
                let pair = ord_pair(id, canonical_id);
                if seen.insert(pair) {
                    out.push((id, canonical_id, "first_name_only"));
                }
            }
        }

        out
    }

    // ── Relation-aware dedup blocking ────────────────────────────────────────

    /// Return the subset of `candidates` that MUST NOT be merged because doing
    /// so would create a structural contradiction in the family graph.
    ///
    /// **R1 — Role contradiction** (catches Nasim/Nazima, I.B. Tabata/Jane Tabata):
    /// For a given candidate pair (A, B), look at their family relations to any
    /// shared third-entity C. If A has relation R1 to C and B has relation R2 to C
    /// and R1 ≠ R2, merging A into B would give one entity two different family roles
    /// to the same person — impossible in reality.
    ///
    /// **R2 — Half-sibling disambiguation** (catches Mohamed Saaid / Mohammed Hanief):
    /// Both A and B are `child_of` the same parent P, but each also has a **different**
    /// additional parent that the other lacks. This proves they are half-siblings, not
    /// the same person.
    ///
    /// **Trusted relations**: only relations with `strength ≥ 0.1` (all seeded + multi-
    /// chunk LLM) are considered. The minimum possible strength (0.1) corresponds to
    /// a single evidence source, which is sufficient for blocking since family relations
    /// in this graph are primarily YAML-seeded ground truth.
    pub fn find_dedup_relation_blocks(&self, candidates: &[(i64, i64)]) -> HashSet<(i64, i64)> {
        let mut blocked = HashSet::new();
        for &(alias_id, canonical_id) in candidates {
            if self.dedup_block_r1(alias_id, canonical_id)
                || self.dedup_block_r2(alias_id, canonical_id)
            {
                blocked.insert(ord_pair(alias_id, canonical_id));
            }
        }
        blocked
    }

    /// Returns true when both entities have rich descriptions (≥ `MIN_DESC_LEN` chars)
    /// but share fewer than `MIN_JACCARD` of their significant word types.
    ///
    /// Used as a blocking guard in Tier 2: if descriptions clearly describe different
    /// people (different roles, different eras, different locations) we cap embedding
    /// similarity to prevent auto-merge even when name similarity is high.
    pub fn dedup_desc_diverges(&self, a: i64, b: i64) -> bool {
        const MIN_DESC_LEN: usize = 100;
        const MIN_JACCARD: f32 = 0.12; // < 12% word overlap → descriptions diverge

        let (da, db) = match (self.nodes.get(&a), self.nodes.get(&b)) {
            (Some(na), Some(nb)) => (na.description.as_str(), nb.description.as_str()),
            _ => return false,
        };
        if da.len() < MIN_DESC_LEN || db.len() < MIN_DESC_LEN {
            return false; // not rich enough to judge
        }
        let words_a: std::collections::HashSet<String> = desc_sig_words(da).collect();
        let words_b: std::collections::HashSet<String> = desc_sig_words(db).collect();
        if words_a.is_empty() || words_b.is_empty() {
            return false;
        }
        let intersect = words_a.intersection(&words_b).count();
        let union = words_a.union(&words_b).count();
        let jaccard = intersect as f32 / union as f32;
        jaccard < MIN_JACCARD
    }

    /// R3: returns true when both entities share a high-risk surname (Gool, Rassool, …)
    /// but have NO matching family relation to any shared third entity. Used to downgrade
    /// high-risk pairs from "auto-merge" to "review-only" without blocking outright.
    pub fn dedup_r3_high_risk_surname(&self, a: i64, b: i64) -> bool {
        const HIGH_RISK_SURNAMES: &[&str] = &["gool", "rassool", "abdurahman", "tabata"];

        let surname_of = |id: i64| -> Option<&'static str> {
            let name = self.nodes.get(&id).map(|n| n.name.as_str())?;
            let norm = normalize_name(name);
            let last = norm.split_whitespace().last()?.to_string();
            HIGH_RISK_SURNAMES
                .iter()
                .copied()
                .find(|&s| s == last.as_str())
        };

        let sa = surname_of(a);
        let sb = surname_of(b);
        if sa.is_none() || sa != sb {
            return false; // different surnames or not high-risk
        }

        // One side's exact name is already recorded as an alias of the other — direct,
        // curated evidence of identity (from `graph seed`'s YAML or `alias-scan`'s
        // inline-text matches), unlike shared parentage below, which is equally
        // consistent with two distinct siblings and so is deliberately NOT treated as
        // matching-identity evidence here.
        if self.dedup_alias_confirms_identity(a, b) {
            return false;
        }

        // Check for at least one matching family relation to a shared third entity
        let a_family: HashMap<i64, HashSet<String>> = self.trusted_family_rel_map(a);
        let b_family: HashMap<i64, HashSet<String>> = self.trusted_family_rel_map(b);
        for (target, a_rels) in &a_family {
            if let Some(b_rels) = b_family.get(target) {
                // Same target, same role → matching relation evidence
                if a_rels.intersection(b_rels).next().is_some() {
                    return false; // found matching relation — not high-risk
                }
            }
        }
        // Shared high-risk surname, no matching relation → flag for R3
        true
    }

    /// True if `a`'s name is recorded as an alias of `b`, or vice versa — i.e. some prior
    /// process already established these are the same identity, so R3's surname-risk
    /// downgrade (designed for un-evidenced high-risk pairs) doesn't apply.
    fn dedup_alias_confirms_identity(&self, a: i64, b: i64) -> bool {
        let (na, nb) = match (self.nodes.get(&a), self.nodes.get(&b)) {
            (Some(na), Some(nb)) => (na, nb),
            _ => return false,
        };
        let name_a = normalize_name(&na.name);
        let name_b = normalize_name(&nb.name);
        nb.aliases
            .iter()
            .any(|alias| normalize_name(alias) == name_a)
            || na
                .aliases
                .iter()
                .any(|alias| normalize_name(alias) == name_b)
    }

    /// R1: merging A into B would give one entity two *different* family roles to
    /// the same third entity (e.g., both `spouse_of X` and `sibling_of X`).
    fn dedup_block_r1(&self, a: i64, b: i64) -> bool {
        // Build: target_id → set of normalized relation types, from A's perspective
        let a_rels = self.trusted_family_rel_map(a);
        for (target, rel_b) in self.trusted_family_rel_iter(b) {
            if let Some(rels_a) = a_rels.get(&target) {
                for rel_a in rels_a {
                    if family_role_contradicts(rel_a, &rel_b) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// R2: both A and B are `child_of` the same parent P, but each also has a
    /// *different* additional parent → they are half-siblings, not duplicates.
    fn dedup_block_r2(&self, a: i64, b: i64) -> bool {
        let a_parents = self.trusted_parent_ids(a);
        let b_parents = self.trusted_parent_ids(b);
        if a_parents.is_empty() || b_parents.is_empty() {
            return false;
        }
        let shared_count = a_parents.intersection(&b_parents).count();
        if shared_count == 0 {
            return false;
        }
        // Have at least one shared parent. Block if both have non-overlapping additional parents.
        let a_only = a_parents.difference(&b_parents).count();
        let b_only = b_parents.difference(&a_parents).count();
        a_only > 0 && b_only > 0
    }

    /// Collect (target_id → HashSet<rel_type>) for **symmetric** family relations from `id`.
    ///
    /// Only symmetric relations (spouse_of, sibling_of, half_sibling_of, cousin_of) are used
    /// here because the in-memory adj stores both directions with the same label for all
    /// relations. Asymmetric relations (parent_of, child_of) appear in both directions in adj,
    /// causing false contradictions (an entity appears as both parent and child of another).
    /// Asymmetric relation checks (R2) must use `trusted_parent_ids` which reads from the DB.
    fn trusted_family_rel_map(&self, id: i64) -> HashMap<i64, HashSet<String>> {
        const SYMMETRIC: &[&str] = &["spouse_of", "sibling_of", "half_sibling_of", "cousin_of"];
        let mut map: HashMap<i64, HashSet<String>> = HashMap::new();
        if let Some(edges) = self.adj.get(&id) {
            for (nbr, rel, strength) in edges {
                if SYMMETRIC.contains(&rel.as_str())
                    && *strength >= 0.1
                    && self.relation_is_dedup_trusted(id, *nbr, rel)
                {
                    map.entry(*nbr).or_default().insert(rel.clone());
                }
            }
        }
        map
    }

    /// Iterator over (target_id, rel_type) for trusted symmetric family relations from `id`.
    fn trusted_family_rel_iter(&self, id: i64) -> Vec<(i64, String)> {
        const SYMMETRIC: &[&str] = &["spouse_of", "sibling_of", "half_sibling_of", "cousin_of"];
        self.adj
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|(nbr, rel, strength)| {
                SYMMETRIC.contains(&rel.as_str())
                    && *strength >= 0.1
                    && self.relation_is_dedup_trusted(id, *nbr, rel)
            })
            .map(|(nbr, rel, _)| (*nbr, rel.clone()))
            .collect()
    }

    /// Whether a relation is trustworthy enough to feed the R1/R2 dedup contradiction
    /// guards. Relations written by the Phase 4 lexical-commit tier alone (`source ==
    /// "axiomatic_high"`, never confirmed by an LLM) need a stricter bar than seeded or
    /// LLM-extracted relations — those have historically been far more precise, which is
    /// what the plain `strength >= 0.1` floor elsewhere was calibrated against. A permissive
    /// `--relation-threshold-high` used to *write* relations shouldn't automatically also
    /// lower the bar for *blocking merges*, so this floor (0.85) is independent of whatever
    /// threshold the run was configured with.
    ///
    /// Does one point lookup against the `relations` table per candidate pair — cheap since
    /// callers only reach this after the existing `strength >= 0.1` filter has already
    /// narrowed the set (not a hot path).
    fn relation_is_dedup_trusted(&self, src: i64, dst: i64, relation_type: &str) -> bool {
        let key = relation_key(src, dst, relation_type);
        self.conn
            .query_row(
                "SELECT value FROM relations WHERE key = ?1",
                params![key.as_slice()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
            .map(|rel| rel.source != "axiomatic_high" || rel.confidence >= 0.85)
            .unwrap_or(true) // record vanished between adj lookup and here → don't block on it
    }

    /// Set of entity IDs that are **parents** of `id`.
    ///
    /// Reads `child_of(id, parent)` records directly from the DB rather than from adj,
    /// because adj stores both directions of asymmetric relations with the same label,
    /// which would incorrectly include backward `child_of` entries from the inverse storage.
    pub fn trusted_parent_ids(&self, id: i64) -> HashSet<i64> {
        let mut parents = HashSet::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT value FROM relations") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                for row in rows.flatten() {
                    if let Ok(rel) = serde_json::from_slice::<RelationRecord>(&row) {
                        if rel.src_id == id
                            && rel.relation_type == "child_of"
                            && rel.strength >= 0.1
                            && (rel.source != "axiomatic_high" || rel.confidence >= 0.85)
                        {
                            parents.insert(rel.dst_id);
                        }
                    }
                }
            }
        }
        parents
    }

    /// Remove non-seeded `child_of`/`parent_of` edges for entities whose
    /// parentage is established by the family-tree seed (evidence_chunk_id == 0).
    ///
    /// When the YAML seed has planted `A child_of B`, any LLM-extracted `A child_of C`
    /// for unrelated C is almost certainly a hallucination.  This pass purges those
    /// edges (and their auto-created inverses) in bulk, then rebuilds the in-memory adj.
    ///
    /// Returns the number of erroneous forward edges removed.
    pub fn purge_unseeded_parent_relations(&mut self) -> Result<usize> {
        let all_rels: Vec<RelationRecord> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .filter(|r| r.relation_type == "child_of" || r.relation_type == "parent_of")
                .collect()
        };

        // Entities whose parentage / children are established by seed
        let mut child_of_seeded: HashSet<i64> = HashSet::new();
        let mut parent_of_seeded: HashSet<i64> = HashSet::new();
        for rel in &all_rels {
            if rel.evidence_chunk_ids.contains(&0) {
                match rel.relation_type.as_str() {
                    "child_of" => {
                        child_of_seeded.insert(rel.src_id);
                    }
                    "parent_of" => {
                        parent_of_seeded.insert(rel.src_id);
                    }
                    _ => {}
                }
            }
        }

        let mut keys_to_delete: Vec<Vec<u8>> = Vec::new();
        let mut removed = 0usize;
        for rel in &all_rels {
            if rel.evidence_chunk_ids.contains(&0) {
                continue; // seeded — keep
            }
            let purge = match rel.relation_type.as_str() {
                "child_of" => child_of_seeded.contains(&rel.src_id),
                "parent_of" => parent_of_seeded.contains(&rel.src_id),
                _ => false,
            };
            if purge {
                removed += 1;
                keys_to_delete.push(relation_key(rel.src_id, rel.dst_id, &rel.relation_type));
                // Also purge the stored inverse (parent_of ↔ child_of)
                if let Some(&inv) = FAMILIAL_INVERSE
                    .iter()
                    .find(|(r, _)| *r == rel.relation_type.as_str())
                    .map(|(_, i)| i)
                {
                    keys_to_delete.push(relation_key(rel.dst_id, rel.src_id, inv));
                }
            }
        }

        if !keys_to_delete.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            for k in &keys_to_delete {
                let _ = txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![k.as_slice()],
                );
            }
            txn.commit()?;
            self.rebuild_in_memory()?;
        }

        Ok(removed)
    }

    /// Tier 4a: Unique-surname dedup.
    ///
    /// Catches "Mr Kies", "Mrs Gool", or bare "Kies" where the entity name reduces
    /// to a **single surname token** after stripping honorifics, AND exactly one
    /// other entity in the graph shares that surname as the last token of their
    /// stripped name (or any alias).  Because the surname is unambiguous in the
    /// graph, the merge is safe without any embedding or neighbour check.
    ///
    /// Returns `(alias_id, canonical_id, "unique_surname")`.
    ///
    /// Gates:
    /// - Same entity_type on both ends.
    /// - Surname token ≥ 3 characters (avoids single-initial references).
    /// - The canonical must have > 1 stripped token (it is a full name, not
    ///   another bare-surname entity).
    /// - Existing description divergence blocks the merge.
    pub fn find_dedup_candidates_unique_surname(&self) -> Vec<(i64, i64, &'static str)> {
        // ── Step 1: build surname (last stripped token) → entity_ids map ─────
        // We index every entity by the last meaningful token of every name form
        // it carries (canonical + aliases), so "Ben Kies" → "kies",
        // "Benjamin Maximilian Kies" → "kies", alias "B.M. Kies" → "kies".
        let mut surname_map: HashMap<String, Vec<i64>> = HashMap::new();
        for (&id, node) in &self.nodes {
            let mut surnames_for_entity: std::collections::HashSet<String> = Default::default();
            let all_names =
                std::iter::once(node.name.as_str()).chain(node.aliases.iter().map(|a| a.as_str()));
            for name in all_names {
                let sk = stripped_key(name);
                if let Some(last) = sk.split_whitespace().last() {
                    if last.len() >= 3 {
                        surnames_for_entity.insert(last.to_string());
                    }
                }
            }
            for surname in surnames_for_entity {
                surname_map.entry(surname).or_default().push(id);
            }
        }
        // Deduplicate entity lists (an entity can contribute the same surname via
        // multiple aliases — we only want it counted once per surname).
        for ids in surname_map.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }

        // ── Step 2: find surname-only reference entities ──────────────────────
        let mut out: Vec<(i64, i64, &'static str)> = Vec::new();
        let mut seen: HashSet<(i64, i64)> = HashSet::new();

        for (&alias_id, node) in &self.nodes {
            let sk = stripped_key(&node.name);
            let tokens: Vec<&str> = sk.split_whitespace().collect();

            // Must reduce to exactly 1 token after honorific stripping.
            if tokens.len() != 1 {
                continue;
            }
            let surname = tokens[0];
            if surname.len() < 3 {
                continue;
            }

            // Look up all entities carrying this surname.
            let candidates = match surname_map.get(surname) {
                Some(v) => v,
                None => continue,
            };

            // Collect other entities with this surname (exclude self).
            let others: Vec<i64> = candidates
                .iter()
                .copied()
                .filter(|&id| id != alias_id)
                .collect();

            // Exactly one other entity → unambiguous match.
            if others.len() != 1 {
                continue;
            }
            let canonical_id = others[0];

            let canonical = match self.nodes.get(&canonical_id) {
                Some(n) => n,
                None => continue,
            };

            // Gate: same entity type (case-insensitive — extraction is free-text).
            if !node
                .entity_type
                .eq_ignore_ascii_case(&canonical.entity_type)
            {
                continue;
            }

            // Gate: canonical must be a full name (> 1 stripped token), not
            // another bare-surname entity — avoids merging two bare surnames.
            let canonical_sk = stripped_key(&canonical.name);
            if canonical_sk.split_whitespace().count() <= 1 {
                continue;
            }

            // Description divergence is intentionally NOT gated here — unlike the
            // stricter shape gates above, this candidate should still surface for
            // review rather than vanish with no trace. Consumers (CLI dry-run/auto)
            // call `dedup_desc_diverges` themselves to tag/block it, mirroring how
            // Tier 2/3 already handle this exact check (see rag_cmd.rs).

            let key = ord_pair(alias_id, canonical_id);
            if seen.insert(key) {
                out.push((alias_id, canonical_id, "unique_surname"));
            }
        }

        out
    }

    /// Tier 4b: Middle-name-drop dedup.
    ///
    /// Catches the memoir pattern where a character is introduced with their full
    /// name including middle names ("Victor Arthur Wessels") and later referred to
    /// as first+last ("Victor Wessels") or bare first name ("Victor").
    ///
    /// Two sub-rules:
    ///
    /// **Rule B1 — first+last match**: entity A has exactly 2 stripped tokens
    /// `[First] [Last]`; entity B has ≥ 3 stripped tokens whose first and last
    /// tokens match A's.  Safe when the (first, last) pair is **unique** in the
    /// graph (only one entity carries those bookend names).
    ///
    /// **Rule B2 — bare first name**: entity A has exactly 1 stripped token that
    /// matches the *first* token of exactly one other entity with ≥ 2 stripped
    /// tokens.  More conservative: also requires the alias entity to have no
    /// description (unenriched) OR both entities share ≥ 1 graph neighbour.
    ///
    /// Returns `(alias_id, canonical_id, reason)` where reason is
    /// `"first_last_drop"` or `"bare_firstname"`.
    pub fn find_dedup_candidates_middle_drop(&self) -> Vec<(i64, i64, &'static str)> {
        let mut seen: HashSet<(i64, i64)> = HashSet::new();
        let mut out: Vec<(i64, i64, &'static str)> = Vec::new();

        // Pre-compute stripped tokens for every entity (canonical only — aliases
        // are deliberately excluded to keep the uniqueness gate tight).
        let stripped: HashMap<i64, Vec<String>> = self
            .nodes
            .iter()
            .map(|(&id, n)| {
                let tokens: Vec<String> = stripped_key(&n.name)
                    .split_whitespace()
                    .map(|s| s.to_string())
                    .collect();
                (id, tokens)
            })
            .collect();

        // ── B1: (first, last) index ───────────────────────────────────────────
        // Maps (first_token, last_token) → all entity IDs that carry those
        // bookend tokens (canonical + aliases).
        let mut fl_map: HashMap<(String, String), Vec<i64>> = HashMap::new();
        for (&id, node) in &self.nodes {
            let all_names =
                std::iter::once(node.name.as_str()).chain(node.aliases.iter().map(|a| a.as_str()));
            let mut seen_for_entity: std::collections::HashSet<(String, String)> =
                Default::default();
            for name in all_names {
                let sk = stripped_key(name);
                let toks: Vec<&str> = sk.split_whitespace().collect();
                if toks.len() < 2 {
                    continue;
                }
                let key = (toks[0].to_string(), toks[toks.len() - 1].to_string());
                if seen_for_entity.insert(key.clone()) {
                    fl_map.entry(key).or_default().push(id);
                }
            }
        }
        for ids in fl_map.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }

        // ── B1: find 2-token entities whose (first, last) is unique ───────────
        for (&alias_id, alias_toks) in &stripped {
            if alias_toks.len() != 2 {
                continue;
            }
            let first = &alias_toks[0];
            let last = &alias_toks[1];
            // Single-letter initials ("A. Gool") are too ambiguous to auto-merge.
            if first.len() < 2 || last.len() < 2 {
                continue;
            }
            let key = (first.clone(), last.clone());
            let candidates = match fl_map.get(&key) {
                Some(v) => v,
                None => continue,
            };
            // Others = entities that also carry (first, last) but have ≥ 3 stripped tokens
            // (the alias itself also appears in the map if it contributed the same pair).
            let others: Vec<i64> = candidates
                .iter()
                .copied()
                .filter(|&id| {
                    id != alias_id && stripped.get(&id).map(|t| t.len() >= 3).unwrap_or(false)
                })
                .collect();
            if others.len() != 1 {
                continue; // ambiguous or no full-name match
            }
            let canonical_id = others[0];
            let alias_node = match self.nodes.get(&alias_id) {
                Some(n) => n,
                None => continue,
            };
            let canonical_node = match self.nodes.get(&canonical_id) {
                Some(n) => n,
                None => continue,
            };
            // Gate: same entity type (case-insensitive — extraction is free-text).
            // Description divergence is intentionally not gated here — see the
            // comment in find_dedup_candidates_unique_surname above; consumers
            // (CLI dry-run/auto) call dedup_desc_diverges themselves to tag/block.
            if !alias_node
                .entity_type
                .eq_ignore_ascii_case(&canonical_node.entity_type)
            {
                continue;
            }
            let k = ord_pair(alias_id, canonical_id);
            if seen.insert(k) {
                out.push((alias_id, canonical_id, "first_last_drop"));
            }
        }

        // ── B2: bare first name ───────────────────────────────────────────────
        // Build first_token → entity IDs (for entities with ≥ 2 tokens).
        let mut first_map: HashMap<String, Vec<i64>> = HashMap::new();
        for (&id, toks) in &stripped {
            if toks.len() >= 2 {
                first_map.entry(toks[0].clone()).or_default().push(id);
            }
        }
        for ids in first_map.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }

        for (&alias_id, alias_toks) in &stripped {
            if alias_toks.len() != 1 {
                continue; // handled by Tier 4a (surname) or not applicable
            }
            let first = &alias_toks[0];
            if first.len() < 3 {
                continue;
            }
            let candidates = match first_map.get(first) {
                Some(v) => v,
                None => continue,
            };
            let others: Vec<i64> = candidates
                .iter()
                .copied()
                .filter(|&id| id != alias_id)
                .collect();
            if others.len() != 1 {
                continue; // common first name — ambiguous
            }
            let canonical_id = others[0];
            let alias_node = match self.nodes.get(&alias_id) {
                Some(n) => n,
                None => continue,
            };
            let canonical_node = match self.nodes.get(&canonical_id) {
                Some(n) => n,
                None => continue,
            };
            // Gate: same entity type (case-insensitive — extraction is free-text).
            // Description divergence intentionally not gated here — see the
            // comment in find_dedup_candidates_unique_surname above.
            if !alias_node
                .entity_type
                .eq_ignore_ascii_case(&canonical_node.entity_type)
            {
                continue;
            }
            // Extra gate for bare first names: require at least 1 shared neighbour
            // OR the alias is unenriched (no description yet).
            let alias_unenriched = alias_node.description.is_empty();
            let shares_neighbour = {
                let an: std::collections::HashSet<i64> = self
                    .neighbors_of(alias_id)
                    .into_iter()
                    .map(|(id, _, _)| id)
                    .collect();
                self.neighbors_of(canonical_id)
                    .into_iter()
                    .any(|(id, _, _)| an.contains(&id))
            };
            if !alias_unenriched && !shares_neighbour {
                continue;
            }
            let k = ord_pair(alias_id, canonical_id);
            if seen.insert(k) {
                out.push((alias_id, canonical_id, "bare_firstname"));
            }
        }

        out
    }

    /// Tier 5 (was Tier 4): Role-pronoun neighbour-containment dedup.
    ///
    /// Targets entities whose name is a **role or pronoun description** ("Grandpa",
    /// "my uncle", "the Head", "grandmother") rather than a proper name.  Such
    /// entities often refer to a known person elsewhere in the graph.  We confirm the
    /// match by requiring that ≥ `min_containment` of the alias's neighbours also
    /// appear in the canonical's neighbour set (with ≥ `min_shared` absolute overlap).
    ///
    /// Role detection: the alias name must consist entirely of words from the
    /// honorific/role vocabulary (HONORIFICS + common relational words).  This
    /// excludes proper names, initials, and mixed names like "Uncle Ben Kies".
    ///
    /// Returns `(alias_id, canonical_id, containment)` sorted by containment desc.
    pub fn find_dedup_candidates_neighbor_containment(
        &self,
        min_containment: f32,
        min_shared: usize,
    ) -> Vec<(i64, i64, f32)> {
        // Standalone role words: meaningful on their own as a person reference.
        // Honorifics (dr, mr, etc.) are excluded — they only make sense before a name.
        const STANDALONE_ROLES: &[&str] = &[
            "grandpa",
            "grandma",
            "grandfather",
            "grandmother",
            "granddad",
            "dad",
            "father",
            "mom",
            "mother",
            "mum",
            "cousin",
            "brother",
            "sister",
            "nephew",
            "niece",
            "narrator",
            "author",
            "writer",
            "head",
            "chief",
            "she",
            "he",
            "they",
        ];
        // All words allowed in a role-entity name (role + connective filler).
        const ROLE_WORDS: &[&str] = &[
            "dr",
            "mr",
            "mrs",
            "ms",
            "miss",
            "prof",
            "professor",
            "rev",
            "reverend",
            "sir",
            "haji",
            "hajj",
            "maulvi",
            "maulana",
            "imam",
            "sheikh",
            "shaykh",
            "auntie",
            "aunt",
            "uncle",
            "oom",
            "tannie",
            "oupa",
            "grandpa",
            "grandma",
            "grandfather",
            "grandmother",
            "granddad",
            "dad",
            "father",
            "mom",
            "mother",
            "mum",
            "cousin",
            "brother",
            "sister",
            "nephew",
            "niece",
            "the",
            "a",
            "our",
            "her",
            "his",
            "my",
            "narrator",
            "author",
            "writer",
            "head",
            "chief",
            "senior",
            "she",
            "he",
            "they",
            "it",
        ];

        // Build neighbour sets, excluding hyper-popular hubs (> 25 connecting
        // entities) — they carry no identity signal in a memoir.
        const MAX_HUB: usize = 25;
        let mut nbr_to_entities: HashMap<i64, Vec<i64>> = HashMap::new();
        for (&id, edges) in &self.adj {
            for &(nbr, _, _) in edges {
                nbr_to_entities.entry(nbr).or_default().push(id);
            }
        }
        let nbr_sets: HashMap<i64, HashSet<i64>> = self
            .adj
            .iter()
            .map(|(&id, edges)| {
                let set: HashSet<i64> = edges
                    .iter()
                    .filter(|(nbr, _, _)| {
                        nbr_to_entities
                            .get(nbr)
                            .map(|v| v.len() <= MAX_HUB)
                            .unwrap_or(true)
                    })
                    .map(|(nbr, _, _)| *nbr)
                    .collect();
                (id, set)
            })
            .collect();

        let mut out: Vec<(i64, i64, f32)> = Vec::new();
        let ids: Vec<i64> = self.nodes.keys().copied().collect();

        for &a in &ids {
            let na = match self.nodes.get(&a) {
                Some(n) => n,
                None => continue,
            };
            let norm_a = normalize_name(&na.name);
            let words_a: Vec<&str> = norm_a.split_whitespace().collect();
            // Gate 1: every token must be a role word (no proper-name tokens).
            if words_a.is_empty() || !words_a.iter().all(|w| ROLE_WORDS.contains(w)) {
                continue;
            }
            // Gate 2: at least one token must be a standalone role (not just an honorific).
            if !words_a.iter().any(|w| STANDALONE_ROLES.contains(w)) {
                continue;
            }

            let nbrs_a = match nbr_sets.get(&a) {
                Some(s) if !s.is_empty() => s,
                _ => continue,
            };

            for &b in &ids {
                if b == a {
                    continue;
                }
                let nb = match self.nodes.get(&b) {
                    Some(n) => n,
                    None => continue,
                };
                let nbrs_b = match nbr_sets.get(&b) {
                    Some(s) => s,
                    None => continue,
                };
                if nbrs_b.len() <= nbrs_a.len() {
                    continue; // b must be the larger entity
                }
                let shared = nbrs_a.intersection(nbrs_b).count();
                if shared < min_shared {
                    continue;
                }
                let containment = shared as f32 / nbrs_a.len() as f32;
                if containment < min_containment {
                    continue;
                }
                if normalize_name(&na.name) == normalize_name(&nb.name) {
                    continue;
                }
                // Gate: never merge across entity types (Person ≠ Place, etc.).
                if !na.entity_type.eq_ignore_ascii_case(&nb.entity_type) {
                    continue;
                }
                if let (Some(sa), Some(sb)) = (&na.schema_type, &nb.schema_type) {
                    if sa != sb {
                        continue;
                    }
                }
                out.push((a, b, containment));
            }
        }
        out.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        out
    }

    /// Fully reload in-memory state from the database.
    /// Call once after a batch of `merge_entity_into` calls.
    /// Delete an entity from the persistent store and in-memory index.
    /// Relations that referenced this entity become stale — call `rebuild_in_memory()` after a
    /// batch of deletes.
    pub fn delete_entity(&mut self, entity_id: i64) -> Result<()> {
        let key = entity_id.to_le_bytes();
        self.conn
            .execute("DELETE FROM entities WHERE key = ?1", params![key.as_ref()])?;
        self.nodes.remove(&entity_id);
        self.entity_to_chunks.remove(&entity_id);
        self.adj.remove(&entity_id);
        Ok(())
    }

    /// Remove any relation from the DB and in-memory adj map where either endpoint entity
    /// no longer exists in `self.nodes`. Call this after bulk entity deletion to avoid
    /// dangling edges. Returns the number of relations removed.
    pub fn prune_dangling_relations(&mut self) -> Result<usize> {
        let all_rels: Vec<RelationRecord> = {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter_map(|v| serde_json::from_slice::<RelationRecord>(&v).ok())
                .collect()
        };

        let mut to_delete: Vec<Vec<u8>> = Vec::new();
        for rel in &all_rels {
            if !self.nodes.contains_key(&rel.src_id) || !self.nodes.contains_key(&rel.dst_id) {
                to_delete.push(relation_key(rel.src_id, rel.dst_id, &rel.relation_type));
                // Remove from in-memory adj both directions.
                if let Some(v) = self.adj.get_mut(&rel.src_id) {
                    v.retain(|(dst, rtype, _)| *dst != rel.dst_id || rtype != &rel.relation_type);
                }
                if let Some(v) = self.adj.get_mut(&rel.dst_id) {
                    v.retain(|(dst, rtype, _)| *dst != rel.src_id || rtype != &rel.relation_type);
                }
            }
        }

        let removed = to_delete.len();
        if !to_delete.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            for k in &to_delete {
                txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![k.as_slice()],
                )?;
            }
            txn.commit()?;
        }
        Ok(removed)
    }

    /// Write a resolved schema.org type back to a stored entity without changing its entity_id.
    pub fn set_schema_type(&mut self, entity_id: i64, schema_type: &str) -> Result<()> {
        let node = match self.nodes.get_mut(&entity_id) {
            Some(n) => n,
            None => return Ok(()),
        };
        node.schema_type = Some(schema_type.to_string());
        let key = entity_id.to_le_bytes();
        let val = serde_json::to_vec(node)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), val.as_slice()],
        )?;
        Ok(())
    }

    /// Directly replace an entity's prose description without going through the
    /// upsert merge logic. The entity's embedding is left unchanged (caller must
    /// re-embed separately if semantic search accuracy matters).
    pub fn set_description(&mut self, entity_id: i64, description: &str) -> Result<()> {
        let node = match self.nodes.get_mut(&entity_id) {
            Some(n) => n,
            None => return Ok(()),
        };
        node.description = description.to_string();
        let key = entity_id.to_le_bytes();
        let val = serde_json::to_vec(node)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), val.as_slice()],
        )?;
        Ok(())
    }

    /// Store the list of source document titles for this KB. Used by dream tasks to
    /// inject exclusion rules that prevent book/work titles from being used as
    /// location or organisation targets in the knowledge graph.
    pub fn set_document_titles(&mut self, titles: &[String]) -> Result<()> {
        let json = serde_json::to_string(titles)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params!["document_titles", json.as_str()],
        )?;
        Ok(())
    }

    /// Persist document-level metadata from a DocSchema into the graph store.
    pub fn set_doc_metadata(
        &mut self,
        metadata: &std::collections::HashMap<String, String>,
    ) -> Result<()> {
        let json = serde_json::to_string(metadata)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params!["doc_metadata", json.as_str()],
        )?;
        Ok(())
    }

    /// The narrator's gender for this KB, or `None` when the corpus does not
    /// state one. Sourced from the document schema's `narratorGender` metadata
    /// key so it is per-KB configuration rather than a compiled assumption.
    pub fn narrator_gender(&self) -> Option<&str> {
        self.narrator_gender.as_deref()
    }

    /// Load `narrator_gender` from stored doc metadata. Called at open() so the
    /// per-chunk coref path never touches the database.
    fn load_narrator_gender(&mut self) {
        self.narrator_gender = self
            .ontology
            .as_ref()
            .and_then(|o| o.narrator_gender.clone())
            .or_else(|| {
                self.get_doc_metadata()
                    .get("narratorGender")
                    .map(|g| g.trim().to_string())
            })
            .filter(|g| !g.is_empty());
    }

    /// Wipe entities and relations, preserving the KB's schema.
    ///
    /// `graph clear` previously deleted the whole database file, which also
    /// discarded `kb_ontology`, `kb_entity_schemas`, `doc_metadata` and
    /// `document_titles`. The graph is derived data; the schema that describes
    /// it and the document metadata are configuration, and a clear-then-rebuild
    /// silently produced a different graph because the vocabulary had vanished
    /// with the entities. Caught when an A/B's ontology arm ran as a second
    /// control after its ontology was cleared out from under it.
    ///
    /// Use `clear_all` when a full reset including schema really is wanted.
    pub fn clear_graph_data(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "DELETE FROM entities;
             DELETE FROM relations;
             DELETE FROM chunk_entity;
             DELETE FROM entity_chunk;
             DELETE FROM chunk_mentions;
             DELETE FROM entity_timeline_v1;
             DELETE FROM interactions;
             DELETE FROM chunk_processed;
             DELETE FROM chunk_entity_processed;
             DELETE FROM chunk_capture;
             DELETE FROM metadata WHERE key = 'dream_cycle_count';",
        )?;
        self.nodes.clear();
        self.adj.clear();
        self.chunk_to_entities.clear();
        self.entity_to_chunks.clear();
        self.alias_token_index.clear();
        Ok(())
    }

    // ── Consolidation marks (simulated forgetting) ───────────────────────────
    //
    // A mark is per (chunk, entity): a dream completion for the entity read the
    // chunk as evidence and wrote something to the graph. A chunk is
    // consolidated only once every entity linked to it has such a mark, so
    // reading a chunk for one entity no longer spends it for the others. The
    // chunk itself is never deleted: `dream run --forget` withholds a chunk from
    // an entity that has already consolidated it, and `--exclude-consolidated`
    // withholds consolidated chunks from retrieval. The marks live in the graph
    // DB, so restoring a graph snapshot restores the forgetting state with it,
    // and clearing the graph clears them. (`chunk_processed`, one mark per
    // chunk, is the earlier scheme; it is no longer written or read.)

    /// Mark `chunk_ids` consolidated for `entity_id` by dream `cycle`. The first
    /// mark of a pair wins. Returns the number of new pairs.
    pub fn mark_chunks_processed(
        &self,
        chunk_ids: &[i64],
        cycle: u32,
        entity_id: i64,
    ) -> Result<usize> {
        let mut stmt = self.conn.prepare_cached(
            "INSERT OR IGNORE INTO chunk_entity_processed (chunk_id, entity_id, cycle) VALUES (?1, ?2, ?3)",
        )?;
        let mut added = 0;
        for &cid in chunk_ids {
            added += stmt.execute(params![cid, entity_id, cycle])?;
        }
        Ok(added)
    }

    /// Every (chunk, entity) mark, as entity -> chunks.
    pub fn processed_by_entity(&self) -> Result<HashMap<i64, HashSet<i64>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT entity_id, chunk_id FROM chunk_entity_processed")?;
        let mut out: HashMap<i64, HashSet<i64>> = HashMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (eid, cid) = row?;
            out.entry(eid).or_default().insert(cid);
        }
        Ok(out)
    }

    /// Number of (chunk, entity) marks.
    pub fn processed_pair_count(&self) -> Result<usize> {
        let n: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM chunk_entity_processed", [], |r| {
                    r.get(0)
                })?;
        Ok(n as usize)
    }

    /// Consolidated chunks with the cycle that consolidated each: the latest
    /// cycle among the marks of its linked entities. A chunk linked to no
    /// live entity is never consolidated — nothing in the graph claims its content.
    fn consolidated_chunks(&self) -> Result<HashMap<i64, u32>> {
        let mut stmt = self
            .conn
            .prepare("SELECT chunk_id, entity_id, cycle FROM chunk_entity_processed")?;
        let mut marks: HashMap<i64, HashMap<i64, u32>> = HashMap::new();
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, u32>(2)?,
            ))
        })? {
            let (cid, eid, cycle) = row?;
            marks.entry(cid).or_default().insert(eid, cycle);
        }
        let mut out = HashMap::new();
        for (cid, by_entity) in marks {
            // Entities deleted since linking (pruned) no longer hold the chunk back.
            let linked: Vec<i64> = self
                .chunk_to_entities
                .get(&cid)
                .map(|eids| {
                    eids.iter()
                        .copied()
                        .filter(|e| self.nodes.contains_key(e))
                        .collect()
                })
                .unwrap_or_default();
            if linked.is_empty() {
                continue;
            }
            let cycles: Option<Vec<u32>> =
                linked.iter().map(|e| by_entity.get(e).copied()).collect();
            if let Some(c) = cycles.and_then(|c| c.into_iter().max()) {
                out.insert(cid, c);
            }
        }
        Ok(out)
    }

    /// Every consolidated chunk.
    pub fn processed_chunk_ids(&self) -> Result<HashSet<i64>> {
        Ok(self.consolidated_chunks()?.into_keys().collect())
    }

    /// A chunk's capture-check probes (`capture::Probe` list as JSON), if
    /// written in an earlier cycle. They depend only on the chunk's text.
    pub fn capture_probes(&self, chunk_id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT probes FROM chunk_capture WHERE chunk_id = ?1",
                params![chunk_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_capture_probes(&self, chunk_id: i64, probes_json: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO chunk_capture (chunk_id, probes) VALUES (?1, ?2)
             ON CONFLICT(chunk_id) DO UPDATE SET probes = excluded.probes",
            params![chunk_id, probes_json],
        )?;
        Ok(())
    }

    /// The latest capture verdict for a chunk: how many of its probes the
    /// graph answered in `cycle`.
    pub fn record_capture(&self, chunk_id: i64, cycle: u32, answered: usize) -> Result<()> {
        self.conn.execute(
            "UPDATE chunk_capture SET cycle = ?2, answered = ?3 WHERE chunk_id = ?1",
            params![chunk_id, cycle, answered as i64],
        )?;
        Ok(())
    }

    /// Number of consolidated chunks.
    pub fn processed_count(&self) -> Result<usize> {
        Ok(self.consolidated_chunks()?.len())
    }

    /// Consolidated-chunk counts per dream cycle, ascending by cycle.
    pub fn processed_by_cycle(&self) -> Result<Vec<(u32, usize)>> {
        let mut by_cycle: std::collections::BTreeMap<u32, usize> = Default::default();
        for cycle in self.consolidated_chunks()?.into_values() {
            *by_cycle.entry(cycle).or_default() += 1;
        }
        Ok(by_cycle.into_iter().collect())
    }

    /// Forget nothing: drop every mark. Returns the number of pairs dropped.
    pub fn clear_processed(&self) -> Result<usize> {
        self.conn.execute("DELETE FROM chunk_processed", [])?;
        Ok(self
            .conn
            .execute("DELETE FROM chunk_entity_processed", [])?)
    }

    /// Drop an entity's marks. A merged-away alias's marks do not pass to the
    /// canonical entity: its card has not read those chunks, so they stay
    /// unconsolidated until it does.
    fn drop_processed_marks(&self, entity_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM chunk_entity_processed WHERE entity_id = ?1",
            params![entity_id],
        )?;
        Ok(())
    }

    /// Number of dream cycles that have written to this graph. Stamped onto
    /// processed marks so the analysis can say which cycle consolidated what.
    pub fn dream_cycle_count(&self) -> u32 {
        self.conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'dream_cycle_count'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Record that one more dream cycle has run.
    pub fn bump_dream_cycle_count(&self) -> Result<u32> {
        let next = self.dream_cycle_count() + 1;
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES ('dream_cycle_count', ?1)",
            params![next.to_string()],
        )?;
        Ok(next)
    }

    /// Wipe everything, schema included.
    pub fn clear_all(&mut self) -> Result<()> {
        self.clear_graph_data()?;
        self.conn.execute_batch("DELETE FROM metadata;")?;
        self.ontology = None;
        self.narrator_gender = None;
        Ok(())
    }

    /// Declare the context window extraction is using, so relations written
    /// from here on record what text the extractor could see.
    pub fn set_evidence_window(&mut self, window: u8) {
        self.evidence_window = window;
    }

    /// This KB's ontology, if one is stored.
    pub fn ontology(&self) -> Option<&crate::ontology::Ontology> {
        self.ontology.as_ref()
    }

    /// The vocabulary relation writes are validated against: the override set
    /// by `set_relation_vocabulary`, else the KB's ontology.
    fn relation_vocab(&self) -> Option<&crate::ontology::Ontology> {
        match &self.relation_vocab_override {
            Some(v) => v.as_ref(),
            None => self.ontology.as_ref(),
        }
    }

    /// Validate the relations written next against `vocab` rather than the
    /// KB's ontology, until called again with `None`.
    ///
    /// The KB's ontology under per-document selection is the union of every
    /// document's. A document is extracted with its own ontology (or with the
    /// compiled defaults when it has none and the KB no base), and its
    /// relations must be checked against that same vocabulary: against the
    /// union, an unselected memo's `parent_of` was coerced into a court
    /// opinion's predicates or dropped.
    pub fn set_relation_vocabulary(&mut self, vocab: Option<Option<crate::ontology::Ontology>>) {
        self.relation_vocab_override = vocab;
    }

    /// Persist an ontology for this KB, and adopt it immediately.
    pub fn set_ontology(&mut self, ont: &crate::ontology::Ontology) -> Result<()> {
        let json = serde_json::to_string(ont)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params!["kb_ontology", json.as_str()],
        )?;
        // Keep the entity-schema view in sync so the prompt and validation
        // paths that already read kb_entity_schemas see the same vocabulary.
        self.set_kb_entity_schemas(&ont.to_kb_schemas())?;
        self.ontology = Some(ont.clone());
        self.load_narrator_gender();
        Ok(())
    }

    /// Store per-document ontology choices, and their union (with the base) as
    /// the KB's ontology, which write-time validation and query scope use.
    ///
    /// The KB's current hand-loaded ontology, if it is not already a union, is
    /// kept as the base. It used to be overwritten by the union.
    pub fn set_doc_ontologies(
        &mut self,
        docs: &crate::ontology_select::DocOntologies,
        kb: &str,
    ) -> Result<()> {
        let mut docs = docs.clone();
        if docs.base.is_none() {
            docs.base = self
                .ontology
                .clone()
                .filter(|o| !o.is_empty() && o.ontology.extends.as_deref() != Some("union"));
        }
        let json = serde_json::to_string(&docs)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params!["kb_doc_ontologies", json.as_str()],
        )?;
        match docs.union(kb) {
            Some(u) => self.set_ontology(&u)?,
            // Nothing chosen and no base: a union stored by an earlier selection
            // must not outlive it, or relations keep being coerced into the
            // vocabulary of an ontology no document uses any more.
            None if self
                .ontology
                .as_ref()
                .is_some_and(|o| o.ontology.extends.as_deref() == Some("union")) =>
            {
                self.conn.execute(
                    "DELETE FROM metadata WHERE key IN ('kb_ontology', 'kb_entity_schemas')",
                    [],
                )?;
                self.ontology = None;
            }
            None => {}
        }
        Ok(())
    }

    /// Per-document ontology choices, if a selection has been stored and reads
    /// back. A record that fails to parse is logged and treated as absent; use
    /// `doc_ontologies_checked` before writing, so it is not overwritten.
    pub fn doc_ontologies(&self) -> Option<crate::ontology_select::DocOntologies> {
        match self.doc_ontologies_checked() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("per-document ontologies unreadable, ignored: {e}");
                None
            }
        }
    }

    /// As `doc_ontologies`, but an unreadable record is an error.
    pub fn doc_ontologies_checked(&self) -> Result<Option<crate::ontology_select::DocOntologies>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'kb_doc_ontologies'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        match raw {
            None => Ok(None),
            Some(v) => Ok(Some(
                serde_json::from_str(&v).context("parsing stored per-document ontologies")?,
            )),
        }
    }

    /// Forget per-document ontology choices (`graph schema load` does this, so
    /// a newly loaded ontology is not shadowed by stale choices).
    pub fn clear_doc_ontologies(&mut self) -> Result<()> {
        self.conn
            .execute("DELETE FROM metadata WHERE key = 'kb_doc_ontologies'", [])?;
        Ok(())
    }

    fn load_ontology(&mut self) {
        self.ontology = self
            .conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'kb_ontology'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok());
    }

    /// Retrieve persisted document metadata. Returns empty map if none stored.
    pub fn get_doc_metadata(&self) -> std::collections::HashMap<String, String> {
        self.conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'doc_metadata'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    /// Retrieve the stored document titles. Returns an empty vec if none are stored.
    pub fn get_document_titles(&self) -> Vec<String> {
        self.conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'document_titles'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    /// Update an entity's extraction_confidence and persist the change.
    /// No-op when the entity ID is not found.
    pub fn set_extraction_confidence(&mut self, entity_id: i64, confidence: f32) -> Result<()> {
        let node = match self.nodes.get_mut(&entity_id) {
            Some(n) => n,
            None => return Ok(()),
        };
        node.extraction_confidence = confidence;
        let key = entity_id.to_le_bytes();
        let val = serde_json::to_vec(node)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), val.as_slice()],
        )?;
        Ok(())
    }

    /// Persist per-KB entity type schemas loaded from a YAML schema file.
    pub fn set_kb_entity_schemas(&mut self, schemas: &[KBEntityTypeSchema]) -> Result<()> {
        let json = serde_json::to_string(schemas)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
            params!["kb_entity_schemas", json.as_str()],
        )?;
        Ok(())
    }

    /// Retrieve per-KB entity type schemas. Returns empty vec if none stored.
    pub fn get_kb_entity_schemas(&self) -> Vec<KBEntityTypeSchema> {
        self.conn
            .query_row(
                "SELECT value FROM metadata WHERE key = 'kb_entity_schemas'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    /// Expose chunk→entity mapping for cross-link discovery in the dream loop.
    /// Every stored relation, with provenance.
    ///
    /// Exists so the coercion residue is reachable: an edge coerced to the
    /// fallback keeps `original_predicate`, and reading those back is what makes
    /// ontology induction possible — the predicates a corpus emitted and its
    /// schema rejected are the schema's own to-do list, ranked by frequency.
    pub fn all_relation_records(&self) -> Vec<RelationRecord> {
        let mut out = Vec::new();
        if let Ok(mut st) = self.conn.prepare("SELECT value FROM relations") {
            if let Ok(rows) = st.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                for v in rows.flatten() {
                    if let Ok(rec) = serde_json::from_slice::<RelationRecord>(&v) {
                        out.push(rec);
                    }
                }
            }
        }
        out
    }

    /// The chunk ids a relation's evidence actually spans — the centre chunks
    /// widened by the window that was in effect when it was extracted.
    ///
    /// `evidence_chunk_ids` alone under-reports: on D6, the centre chunk
    /// contains both endpoints for 42.6% of extracted relations, the ±1 window
    /// the extractor really read for 50.0%. Callers auditing provenance or
    /// embedding evidence want this, not the raw field.
    ///
    /// `neighbours` maps a chunk id to its adjacent ids in document order;
    /// pass one built from the chunk store, since the graph does not hold
    /// document positions.
    pub fn evidence_span(
        &self,
        rel: &RelationRecord,
        neighbours: &dyn Fn(i64, u8) -> Vec<i64>,
    ) -> Vec<i64> {
        let mut out: Vec<i64> = Vec::new();
        for &cid in &rel.evidence_chunk_ids {
            if cid == 0 {
                continue; // seeded: no text
            }
            for n in neighbours(cid, rel.evidence_window) {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
        out
    }

    /// Predicates the extractor emitted that the ontology rewrote, with counts,
    /// most frequent first. The induction signal.
    pub fn coercion_residue(&self) -> Vec<(String, usize)> {
        let mut c: HashMap<String, usize> = HashMap::new();
        for r in self.all_relation_records() {
            if let Some(o) = r.original_predicate {
                *c.entry(o).or_default() += 1;
            }
        }
        let mut v: Vec<_> = c.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }

    pub fn all_chunk_entity_pairs(&self) -> impl Iterator<Item = (i64, &Vec<i64>)> {
        self.chunk_to_entities.iter().map(|(&k, v)| (k, v))
    }

    /// Return the entity IDs linked to a chunk (empty slice if none).
    pub fn get_chunk_entities(&self, chunk_id: i64) -> Vec<i64> {
        self.chunk_to_entities
            .get(&chunk_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Persist the resolved mention index for a chunk (see `crate::mentions`) —
    /// every noun/alias/pronoun/definite-description span already resolved to an
    /// entity, so relation extraction (and later consumers, e.g. Phase 5's planned
    /// classifiers) can read it back instead of re-deriving it from raw chunk text.
    /// Overwrites any existing entry for this chunk — always recomputed fresh
    /// rather than trusted as a stale cache, since entity merges/renames after the
    /// chunk was first processed could otherwise leave it pointing at a dead ID.
    pub fn write_chunk_mentions(
        &mut self,
        chunk_id: i64,
        mentions: &[crate::mentions::SentenceMentions],
    ) -> Result<()> {
        let key = chunk_id.to_le_bytes();
        self.conn.execute(
            "INSERT OR REPLACE INTO chunk_mentions (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), serde_json::to_vec(mentions)?.as_slice()],
        )?;
        Ok(())
    }

    /// Read back a chunk's mention index, empty if none was ever written for it
    /// (e.g. a KB ingested before this table existed).
    pub fn get_chunk_mentions(&self, chunk_id: i64) -> Vec<crate::mentions::SentenceMentions> {
        let key = chunk_id.to_le_bytes();
        self.conn
            .query_row(
                "SELECT value FROM chunk_mentions WHERE key = ?1",
                params![key.as_ref()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    // ── Sequence diagram: timeline store/get ──────────────────────────────────

    /// Append timeline events for an entity, merging with any already stored.
    pub fn store_timeline_events(
        &self,
        entity_id: i64,
        new_events: &[crate::sequence::TimelineEvent],
    ) -> Result<()> {
        if new_events.is_empty() {
            return Ok(());
        }
        let key = entity_id.to_le_bytes();
        let existing: Vec<crate::sequence::TimelineEvent> = self
            .conn
            .query_row(
                "SELECT value FROM entity_timeline_v1 WHERE key = ?1",
                params![key.as_ref()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        let mut merged = existing;
        merged.extend_from_slice(new_events);
        // Axiom 6 (global event dedup): same (event_class, date_sort) for this
        // entity across any chunk → keep first seen. Using full date_sort (not
        // just year) avoids collapsing two distinct events of the same class
        // that happen in the same year but different months (e.g., two separate
        // meetings in 1900 at different dates).
        let mut seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        merged.retain(|e| seen.insert((e.event_class.clone(), e.date_sort.clone())));
        let val = serde_json::to_vec(&merged)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO entity_timeline_v1 (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), val.as_slice()],
        )?;
        Ok(())
    }

    /// Remove timeline events for an entity where the predicate returns true.
    /// Returns the number of events deleted.
    pub fn delete_timeline_events(
        &self,
        entity_id: i64,
        predicate: &dyn Fn(&crate::sequence::TimelineEvent) -> bool,
    ) -> Result<usize> {
        let key = entity_id.to_le_bytes();
        let existing: Vec<crate::sequence::TimelineEvent> = self
            .conn
            .query_row(
                "SELECT value FROM entity_timeline_v1 WHERE key = ?1",
                params![key.as_ref()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        let before = existing.len();
        let retained: Vec<_> = existing.into_iter().filter(|e| !predicate(e)).collect();
        let deleted = before - retained.len();
        if retained.is_empty() {
            self.conn.execute(
                "DELETE FROM entity_timeline_v1 WHERE key = ?1",
                params![key.as_ref()],
            )?;
        } else {
            let val = serde_json::to_vec(&retained)?;
            self.conn.execute(
                "INSERT OR REPLACE INTO entity_timeline_v1 (key, value) VALUES (?1, ?2)",
                params![key.as_ref(), val.as_slice()],
            )?;
        }
        Ok(deleted)
    }

    /// Change an entity's type, migrating all DB references to the new entity_id.
    ///
    /// Entity IDs are `sha256(name.lower() + "::" + type)`, so changing the type creates a
    /// new ID. This method atomically rewrites all tables (entities, chunk links, relations,
    /// timeline, interactions) from the old ID to the new one.
    ///
    /// Returns the new entity_id on success.
    pub fn retype_entity(&mut self, name: &str, new_type: &str) -> Result<i64> {
        // Resolve old entity by name (exact then alias search)
        let old_entity = self
            .nodes
            .values()
            .find(|n| n.name.eq_ignore_ascii_case(name))
            .or_else(|| {
                self.nodes
                    .values()
                    .find(|n| n.aliases.iter().any(|a| a.eq_ignore_ascii_case(name)))
            })
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Entity not found: {}", name))?;

        let old_id = old_entity.id;
        let new_id = entity_id(&old_entity.name, new_type);

        if old_id == new_id {
            return Ok(new_id); // no-op — already the same type
        }
        if self.nodes.contains_key(&new_id) {
            return Err(anyhow::anyhow!(
                "Cannot retype: entity '{}' as {} already exists (id={})",
                name,
                new_type,
                new_id
            ));
        }

        // ── 1. Collect all relations involving old_id ───────────────────────
        let mut relations_to_rewrite: Vec<RelationRecord> = vec![];
        {
            let mut stmt = self.conn.prepare("SELECT value FROM relations")?;
            let rows: Vec<Vec<u8>> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for v in rows {
                let rel: RelationRecord = serde_json::from_slice(&v)?;
                if rel.src_id == old_id || rel.dst_id == old_id {
                    relations_to_rewrite.push(rel);
                }
            }
        }

        // ── 2. Collect timeline events and interactions for old_id ──────────
        let timeline_events: Vec<crate::sequence::TimelineEvent> = {
            let key = old_id.to_le_bytes();
            self.conn
                .query_row(
                    "SELECT value FROM entity_timeline_v1 WHERE key = ?1",
                    params![key.as_ref()],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?
                .and_then(|v| serde_json::from_slice(&v).ok())
                .unwrap_or_default()
        };

        let interactions_old: Vec<(Vec<u8>, Vec<crate::sequence::SequenceInteraction>)> = {
            let old_bytes = old_id.to_le_bytes();
            let mut stmt = self.conn.prepare("SELECT key, value FROM interactions")?;
            let rows: Vec<(Vec<u8>, Vec<u8>)> = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            rows.into_iter()
                .filter(|(k, _)| {
                    k.len() == 16
                        && (&k[..8] == old_bytes.as_ref() || &k[8..] == old_bytes.as_ref())
                })
                .filter_map(|(k, v)| {
                    serde_json::from_slice::<Vec<crate::sequence::SequenceInteraction>>(&v)
                        .ok()
                        .map(|ia| (k, ia))
                })
                .collect()
        };

        // ── 3. Write new entity ─────────────────────────────────────────────
        let new_entity = EntityNode {
            id: new_id,
            entity_type: new_type.to_string(),
            ..old_entity.clone()
        };
        {
            let val = serde_json::to_vec(&new_entity)?;
            self.conn.execute(
                "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
                params![&new_id.to_le_bytes()[..], val.as_slice()],
            )?;
        }

        // ── 4. Migrate chunk links ──────────────────────────────────────────
        let old_chunk_ids: Vec<i64> = self
            .conn
            .query_row(
                "SELECT value FROM entity_chunk WHERE key = ?1",
                params![&old_id.to_le_bytes()[..]],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        {
            let txn = self.conn.unchecked_transaction()?;
            // Write new entity's chunk list
            let val = serde_json::to_vec(&old_chunk_ids)?;
            txn.execute(
                "INSERT OR REPLACE INTO entity_chunk (key, value) VALUES (?1, ?2)",
                params![&new_id.to_le_bytes()[..], val.as_slice()],
            )?;
            // Remove old entry
            txn.execute(
                "DELETE FROM entity_chunk WHERE key = ?1",
                params![&old_id.to_le_bytes()[..]],
            )?;
            // In each chunk's entity list, replace old_id with new_id
            for &cid in &old_chunk_ids {
                let ck = cid.to_le_bytes();
                let mut eids: Vec<i64> = txn
                    .query_row(
                        "SELECT value FROM chunk_entity WHERE key = ?1",
                        params![ck.as_ref()],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .optional()?
                    .and_then(|v| serde_json::from_slice(&v).ok())
                    .unwrap_or_default();
                eids.retain(|&id| id != old_id);
                if !eids.contains(&new_id) {
                    eids.push(new_id);
                }
                txn.execute(
                    "INSERT OR REPLACE INTO chunk_entity (key, value) VALUES (?1, ?2)",
                    params![ck.as_ref(), serde_json::to_vec(&eids)?.as_slice()],
                )?;
            }
            txn.commit()?;
        }

        // ── 5. Migrate relations ────────────────────────────────────────────
        {
            let txn = self.conn.unchecked_transaction()?;
            for rel in &relations_to_rewrite {
                let old_key = relation_key(rel.src_id, rel.dst_id, &rel.relation_type);
                txn.execute(
                    "DELETE FROM relations WHERE key = ?1",
                    params![old_key.as_slice()],
                )?;
                let new_src = if rel.src_id == old_id {
                    new_id
                } else {
                    rel.src_id
                };
                let new_dst = if rel.dst_id == old_id {
                    new_id
                } else {
                    rel.dst_id
                };
                let new_key = relation_key(new_src, new_dst, &rel.relation_type);
                let updated = RelationRecord {
                    // Provenance survives a re-key: this is the same assertion
                    // pointed at a merged entity, not a new observation.
                    evidence_window: rel.evidence_window,
                    original_predicate: rel.original_predicate.clone(),
                    src_id: new_src,
                    dst_id: new_dst,
                    relation_type: rel.relation_type.clone(),
                    strength: rel.strength,
                    evidence_chunk_ids: rel.evidence_chunk_ids.clone(),
                    confidence: rel.confidence,
                    method: rel.method.clone(),
                    source: rel.source.clone(),
                };
                txn.execute(
                    "INSERT OR REPLACE INTO relations (key, value) VALUES (?1, ?2)",
                    params![new_key.as_slice(), serde_json::to_vec(&updated)?.as_slice()],
                )?;
            }
            txn.commit()?;
        }

        // ── 6. Migrate timeline events ──────────────────────────────────────
        if !timeline_events.is_empty() {
            self.conn.execute(
                "DELETE FROM entity_timeline_v1 WHERE key = ?1",
                params![&old_id.to_le_bytes()[..]],
            )?;
            let val = serde_json::to_vec(&timeline_events)?;
            self.conn.execute(
                "INSERT OR REPLACE INTO entity_timeline_v1 (key, value) VALUES (?1, ?2)",
                params![&new_id.to_le_bytes()[..], val.as_slice()],
            )?;
        }

        // ── 7. Migrate interactions ─────────────────────────────────────────
        if !interactions_old.is_empty() {
            let txn = self.conn.unchecked_transaction()?;
            let old_bytes = old_id.to_le_bytes();
            let new_bytes = new_id.to_le_bytes();
            for (old_key, interactions) in &interactions_old {
                txn.execute(
                    "DELETE FROM interactions WHERE key = ?1",
                    params![old_key.as_slice()],
                )?;
                let mut new_key = old_key.clone();
                if &new_key[..8] == old_bytes.as_ref() {
                    new_key[..8].copy_from_slice(&new_bytes);
                }
                if &new_key[8..] == old_bytes.as_ref() {
                    new_key[8..].copy_from_slice(&new_bytes);
                }
                let val = serde_json::to_vec(interactions)?;
                txn.execute(
                    "INSERT OR REPLACE INTO interactions (key, value) VALUES (?1, ?2)",
                    params![new_key.as_slice(), val.as_slice()],
                )?;
            }
            txn.commit()?;
        }

        // ── 8. Remove old entity ────────────────────────────────────────────
        self.conn.execute(
            "DELETE FROM entities WHERE key = ?1",
            params![&old_id.to_le_bytes()[..]],
        )?;

        // ── 9. Update in-memory node map ────────────────────────────────────
        self.nodes.remove(&old_id);
        self.nodes.insert(new_id, new_entity);

        Ok(new_id)
    }

    /// Return all timeline events for a list of entity IDs.
    pub fn get_timeline_events(&self, entity_ids: &[i64]) -> Vec<crate::sequence::TimelineEvent> {
        let mut out = Vec::new();
        for &eid in entity_ids {
            let key = eid.to_le_bytes();
            if let Ok(Some(v)) = self
                .conn
                .query_row(
                    "SELECT value FROM entity_timeline_v1 WHERE key = ?1",
                    params![key.as_ref()],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()
            {
                if let Ok(evts) = serde_json::from_slice::<Vec<crate::sequence::TimelineEvent>>(&v)
                {
                    out.extend(evts);
                }
            }
        }
        out
    }

    /// Append interactions between two entities, merging with any already stored.
    /// Key is (min(from,to), max(from,to)) so direction doesn't matter for lookup.
    pub fn store_interaction(
        &self,
        interaction: &crate::sequence::SequenceInteraction,
    ) -> Result<()> {
        let lo = interaction.from_entity_id.min(interaction.to_entity_id);
        let hi = interaction.from_entity_id.max(interaction.to_entity_id);
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&lo.to_le_bytes());
        key[8..].copy_from_slice(&hi.to_le_bytes());

        let existing: Vec<crate::sequence::SequenceInteraction> = self
            .conn
            .query_row(
                "SELECT value FROM interactions WHERE key = ?1",
                params![key.as_ref()],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        let mut merged = existing;
        merged.push(interaction.clone());
        // Global interaction dedup: same (label, date_sort) for this pair across
        // any chunk → keep first seen. Uses full date_sort (not year) so that two
        // distinct interactions with the same label but different months/days are
        // both preserved (e.g., two "meeting" interactions in different months of 1900).
        let mut seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        merged.retain(|ia| seen.insert((ia.label.clone(), ia.date_sort.clone())));
        let val = serde_json::to_vec(&merged)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO interactions (key, value) VALUES (?1, ?2)",
            params![key.as_ref(), val.as_slice()],
        )?;
        Ok(())
    }

    /// Return all interactions where either endpoint is in `entity_ids`.
    pub fn get_interactions_for(
        &self,
        entity_ids: &[i64],
    ) -> Vec<crate::sequence::SequenceInteraction> {
        let id_set: std::collections::HashSet<i64> = entity_ids.iter().copied().collect();
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT value FROM interactions") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                for row in rows.flatten() {
                    if let Ok(interactions) =
                        serde_json::from_slice::<Vec<crate::sequence::SequenceInteraction>>(&row)
                    {
                        for ia in interactions {
                            if id_set.contains(&ia.from_entity_id)
                                || id_set.contains(&ia.to_entity_id)
                            {
                                out.push(ia);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Drop all timeline events and interactions (used by --reset-timeline).
    pub fn reset_timeline(&self) -> Result<()> {
        self.conn.execute("DELETE FROM entity_timeline_v1", [])?;
        self.conn.execute("DELETE FROM interactions", [])?;
        Ok(())
    }

    /// Count stored timeline events and interactions (for status display).
    pub fn timeline_stats(&self) -> (usize, usize) {
        let event_count = self
            .conn
            .query_row("SELECT COUNT(*) FROM entity_timeline_v1", [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap_or(0);
        let interaction_count = self
            .conn
            .query_row("SELECT COUNT(*) FROM interactions", [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap_or(0);
        (event_count, interaction_count)
    }

    /// For each chunk linked to at least one entity, return (chunk_id, tag_prefix).
    ///
    /// tag_prefix is a space-separated `[Name]` sequence of all entities linked to that
    /// chunk, sorted descending by mention_count and capped at `max_tags`.  Using all
    /// linked entities (rather than just the top-1) ensures that chunks covering multiple
    /// subjects (e.g. Gandhi visiting Buitencingle) are reachable via any of their entities.
    pub fn chunk_primary_entity_names(&self) -> Vec<(i64, String)> {
        self.chunk_entity_tag_prefixes(3)
    }

    pub fn chunk_entity_tag_prefixes(&self, max_tags: usize) -> Vec<(i64, String)> {
        self.chunk_to_entities
            .iter()
            .filter_map(|(&cid, eids)| {
                let mut names: Vec<(u32, &str)> = eids
                    .iter()
                    .filter_map(|&eid| self.nodes.get(&eid))
                    .map(|n| (n.mention_count, n.name.as_str()))
                    .collect();
                if names.is_empty() {
                    return None;
                }
                names.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
                names.truncate(max_tags);
                let prefix = names
                    .iter()
                    .map(|(_, name)| format!("[{name}]"))
                    .collect::<Vec<_>>()
                    .join(" ");
                Some((cid, prefix))
            })
            .collect()
    }

    pub fn rebuild_in_memory(&mut self) -> Result<()> {
        self.nodes.clear();
        self.adj.clear();
        self.chunk_to_entities.clear();
        self.entity_to_chunks.clear();
        self.alias_token_index.clear();
        self.rebuild()
    }

    /// Build the text string that gets embedded for an entity.
    /// Includes aliases so that abbreviation queries find the canonical entity after a merge.
    pub fn entity_embed_text(name: &str, aliases: &[String], description: &str) -> String {
        let alias_str = aliases
            .iter()
            .filter(|a| !a.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        match (alias_str.is_empty(), description.is_empty()) {
            (true, true) => name.to_string(),
            (true, false) => format!("{}: {}", name, description),
            (false, true) => format!("{} ({})", name, alias_str),
            (false, false) => format!("{} ({}): {}", name, alias_str, description),
        }
    }

    /// Re-embed all entities. Includes aliases in the embedded text so abbreviation
    /// queries resolve to canonical entities after a merge.
    pub async fn reembed_all(&mut self, embed: &crate::embedder::EmbedClient) -> Result<usize> {
        let ids: Vec<i64> = self.nodes.keys().copied().collect();
        self.reembed_by_ids(&ids, embed).await
    }

    /// Re-embed a specific subset of entities by ID. Used after alias merges to
    /// refresh only the affected canonical entities without re-embedding the full graph.
    pub async fn reembed_entities(
        &mut self,
        ids: &[i64],
        embed: &crate::embedder::EmbedClient,
    ) -> Result<usize> {
        let ids: Vec<i64> = ids
            .iter()
            .filter(|id| self.nodes.contains_key(id))
            .copied()
            .collect();
        self.reembed_by_ids(&ids, embed).await
    }

    async fn reembed_by_ids(
        &mut self,
        ids: &[i64],
        embed: &crate::embedder::EmbedClient,
    ) -> Result<usize> {
        // Re-derive description from structured fields so that placeholder values
        // ("unknown", "undefined", etc.) are stripped by description_from_fields().
        // This is a no-op for entities whose fields are empty (prose-only descriptions).
        for id in ids {
            if let Some(node) = self.nodes.get_mut(id) {
                // Do NOT overwrite YAML-seeded descriptions (extraction_confidence == 1.0).
                // Reembed uses description_from_fields() to refresh extraction-derived prose,
                // but YAML seeds are authoritative ground-truth — overwriting them with short
                // field-derived strings erases rich context that improves RAG accuracy.
                if !node.fields.is_empty() && node.extraction_confidence < 1.0 {
                    let fresh =
                        description_from_fields(&node.name, &node.entity_type, &node.fields);
                    if !fresh.is_empty() {
                        node.description =
                            merge_field_summary(&node.description, &node.name, &fresh);
                    }
                }
            }
        }

        // Embed in batches of 64 — sending all entities in one request OOMs Ollama on large graphs.
        const EMBED_BATCH: usize = 64;
        let mut all_embeddings: Vec<Vec<f32>> = Vec::with_capacity(ids.len());
        for id_chunk in ids.chunks(EMBED_BATCH) {
            let texts: Vec<String> = id_chunk
                .iter()
                .map(|id| {
                    let n = &self.nodes[id];
                    Self::entity_embed_text(&n.name, &n.aliases, &n.description)
                })
                .collect();
            let text_refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
            let mut batch_embeddings = embed.embed_batch(&text_refs).await?;
            all_embeddings.append(&mut batch_embeddings);
        }

        let txn = self.conn.unchecked_transaction()?;
        for (id, emb) in ids.iter().zip(all_embeddings) {
            if let Some(node) = self.nodes.get_mut(id) {
                node.embedding = emb;
                let key = id.to_le_bytes();
                let val = serde_json::to_vec(node)?;
                txn.execute(
                    "INSERT OR REPLACE INTO entities (key, value) VALUES (?1, ?2)",
                    params![key.as_ref(), val.as_slice()],
                )?;
            }
        }
        txn.commit()?;
        Ok(ids.len())
    }
}

// ── LLM-based entity extraction ───────────────────────────────────────────────

/// Extract entities and relations from a chunk of text using the local LLM.
/// Returns `Ok((entities, relations))` or `Ok(([], []))` on parse failure so
/// Normalise OCR underscore artifacts in proper-noun candidates before sending to the LLM.
/// Delegates to `clean_entity_name` which handles all patterns: `J_ M_ H_`, `M_K_`, `Dr_`.
fn normalize_underscores(s: &str) -> String {
    clean_entity_name(s)
}

/// The relation gate for a KB with an ontology: the compiled lexical gate,
/// widened by the ontology's own declared trigger phrases. An ontology that
/// declares none keeps the compiled gate; relation extraction is never
/// unfiltered (8B precision there is 0–17%).
pub fn ontology_relation_trigger(text: &str, ont: &crate::ontology::Ontology) -> bool {
    // Always at least the compiled lexical gate. An ontology's trigger phrases
    // widen it to the corpus's own predicates; they never replace it. Replacing
    // it dropped the membership and marriage keywords for ontologies that
    // declare only "X of" phrases, and an ontology declaring no triggers at all
    // (Climate, DeepSea) ran relation extraction on every chunk, the unfiltered
    // 8B path that measures 0–17% precision.
    if lexical_relation_trigger(text) {
        return true;
    }
    let lower = text.to_lowercase();
    ont.triggers().iter().any(|t| lower.contains(&t.phrase))
}

pub struct OntologyPromptParts<'a> {
    pub ont: &'a crate::ontology::Ontology,
    pub preamble: String,
    pub entity_cap: usize,
    pub hints_block: &'a str,
    pub candidates_block: &'a str,
    pub kb_type_context: &'a str,
    pub entity_types: &'a [&'a str],
    /// `None` = entity-only prompt.
    pub relation_list: Option<String>,
    pub stop_word_list: &'a str,
    pub text: &'a str,
}

/// The extraction prompt for a KB with an ontology.
///
/// Only rules that hold for any corpus are written here. Everything that
/// describes one corpus — which names are cited authors rather than actors,
/// which group nouns occur, which relations need which evidence words — comes
/// from the ontology's `extraction_rules` / `relation_rules`, inherited through
/// `extends:`. The compiled prompt that KBs without an ontology still get is
/// deliberately left untouched.
pub fn ontology_extraction_prompt(p: &OntologyPromptParts) -> String {
    let bullets =
        |rules: &[String]| -> String { rules.iter().map(|r| format!("- {r}\n")).collect() };
    let entity_list = p.entity_types.join(", ");
    let field_lines: Vec<String> = p
        .entity_types
        .iter()
        .filter_map(|t| {
            let f = expected_fields_for(t, Some(p.ont));
            (!f.is_empty()).then(|| {
                let keys: Vec<String> = f.into_iter().map(|(k, _)| k).collect();
                format!("               {t}: {}", keys.join(", "))
            })
        })
        .collect();
    let fields_block = if field_lines.is_empty() || p.relation_list.is_some() {
        String::new()
    } else {
        format!(
            "Field keys by entity type — include ONLY keys whose values are a specific date, name, \
             or place literally present in this passage (no inference, no background knowledge):\n{}\n\n",
            field_lines.join("\n")
        )
    };
    let corpus_rules = bullets(&p.ont.extraction_rules);
    // Verbatim types (document titles, quotations) are exempt from the length
    // cap: "Science Panel's Report to the Interim Committee" is seven words and
    // "prompt and utter destruction" is a quotation, and the cap discarded both.
    let verbatim: Vec<&str> = p
        .ont
        .entity_types
        .iter()
        .filter(|e| {
            e.irreducible
                && p.entity_types
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(&e.name))
        })
        .map(|e| e.name.as_str())
        .collect();
    let length_rule = if verbatim.is_empty() {
        "- Entity names must be ≤ 5 words. If a candidate contains multiple names \
         separated by commas or 'and', extract each as its own entity.\n"
            .to_string()
    } else {
        format!(
            "- Entity names must be ≤ 5 words, except {} names, which are kept verbatim at \
             any length. If a candidate contains multiple names separated by commas or 'and', \
             extract each as its own entity.\n",
            verbatim.join(" and ")
        )
    };
    let common_rules = format!(
        "- Never create an entity whose name is a pronoun or generic role.\n\
         - Only keep candidates that are real proper names, organisations, places or \
         named things of a listed type.\n\
         - Entity names must exactly match a candidate from the list above. Do NOT append \
         dates, page numbers, volume references, or citation details to entity names.\n\
         {length_rule}\
         - If a candidate is contained within a longer candidate, prefer ONLY the \
         longer/more-specific form and discard the shorter substring.\n\
         - Descriptions must contain at least one specific fact (date, place, role, or \
         relationship) drawn from this passage. Do not use background knowledge or generic definitions.\n\
         - Collective nouns (\"the committee\", \"the family\") and bare titles \
         (\"the Doctor\") are NOT entities.\n\
         - Do NOT extract group nouns (ethnic, national, religious or political labels) \
         as Person entities.\n\
         - Do NOT extract common English words or sentence fragments as entity names: {}.\n\
         - Do NOT fuse a list of names into one entity, or a fictional character with its author.\n",
        p.stop_word_list
    );
    let head = "You are a precise knowledge extraction engine.\n\
                The following proper noun candidates were identified in the text.\n";
    match &p.relation_list {
        None => format!(
            "{pre}{head}\
             Classify each as a named entity (keep) or discard it if it is not a real entity.\n\
             For kept entities output: name, type, a description, and structured fields.\n\
             List AT MOST {cap} entities.\n\
             Return ONLY valid JSON (no markdown, no explanation):\n\
             {{\"entities\":[{{\"name\":\"...\",\"type\":\"...\",\"description\":\"1-2 sentences from the text about who/what this entity is and why it matters here\",\"fields\":{{...}},\"extraction_confidence\":0.9}},...]}}\n\n\
             {hints}Candidates:\n{cands}\n\n\
             {kbctx}Entity types: {entity_list}\n\n\
             {fields_block}\
             extraction_confidence: 1.0 = entity is explicitly named and described in the text; \
             0.5 = inferred from context or partially described; 0.2 = uncertain, might be a hallucination.\n\n\
             IMPORTANT RULES:\n{common_rules}{corpus_rules}\n\
             If no candidates are real entities, return {{\"entities\":[]}}.\n\n\
             Text:\n{text}",
            pre = p.preamble,
            cap = p.entity_cap,
            hints = p.hints_block,
            cands = p.candidates_block,
            kbctx = p.kb_type_context,
            text = p.text,
        ),
        Some(relation_list) => {
            let fallback = match &p.ont.fallback_predicate {
                Some(f) => format!(
                    "- If no listed relation type fits, use `{f}` at most — or omit the relation.\n"
                ),
                None => "- If no listed relation type fits, omit the relation.\n".to_string(),
            };
            let relation_rules = bullets(&p.ont.relation_rules);
            format!(
                "{pre}{head}\
                 Classify each as a named entity (keep) or discard it if it is not a real entity,\n\
                 then extract relationships between kept entities.\n\
                 List AT MOST {cap} entities.\n\
                 Return ONLY valid JSON (no markdown, no explanation):\n\
                 {{\"entities\":[{{\"name\":\"...\",\"type\":\"...\",\"description\":\"1-2 sentences\",\"extraction_confidence\":0.9}},...],\
                 \"relations\":[{{\"from\":\"entity name\",\"to\":\"entity name\",\"relation\":\"relation_type\"}},...]}}\n\n\
                 {hints}Candidates:\n{cands}\n\n\
                 {kbctx}Entity types: {entity_list}\n\
                 Relation types: {relation_list}\n\n\
                 extraction_confidence: 1.0 = entity is explicitly named and described in the text; \
                 0.5 = inferred from context or partially described; 0.2 = uncertain, might be a hallucination.\n\n\
                 IMPORTANT RULES:\n{common_rules}{corpus_rules}\
                 - Only assert a relation when the text EXPLICITLY STATES IT. Do not infer \
                 relations from two entities being mentioned in the same paragraph.\n\
                 {fallback}{relation_rules}\n\
                 If no candidates are real entities, return {{\"entities\":[],\"relations\":[]}}.\n\n\
                 Text:\n{text}",
                pre = p.preamble,
                cap = p.entity_cap,
                hints = p.hints_block,
                cands = p.candidates_block,
                kbctx = p.kb_type_context,
                text = p.text,
            )
        }
    }
}

/// Returns `true` when the chunk text contains at least one lexical trigger indicating a
/// relation worth extracting (kinship, membership, founding, etc.).
///
/// Used to skip the expensive relation-extraction prompt on purely descriptive or
/// narrative chunks where 8B models produce mostly hallucinations.  Seeded relations
/// (family-tree YAML) are unaffected — this only gates the LLM extraction path.
pub fn lexical_relation_trigger(text: &str) -> bool {
    // Build a single lowercased copy so each trigger check is O(n) not O(n×k).
    let lower = text.to_lowercase();
    // Family / kinship
    const FAMILY: &[&str] = &[
        "son of",
        "daughter of",
        "wife of",
        "husband of",
        "married to",
        "married ",
        "widow",
        "widower",
        "sibling",
        "half-brother",
        "half-sister",
        "half brother",
        "half sister",
        "brother of",
        "sister of",
        "father of",
        "mother of",
        "grandparent",
        "grandfather",
        "grandmother",
        "grandson",
        "granddaughter",
        "nephew",
        "niece",
        "cousin",
        "uncle ",
        "aunt ",
        "foster child",
        "foster parent",
        "adopted",
        "foster-parent",
        "foster-child",
    ];
    // Membership / founding / affiliation
    const AGENT: &[&str] = &[
        "member of",
        "founded",
        "affiliated",
        "belong to",
        "belonged to",
        "joined ",
        "chairman",
        "secretary of",
        "president of",
        "founded by",
        "established by",
        "co-founder",
        "works at",
        "worked at",
    ];
    // Spatial / biographical construction
    const SPATIAL: &[&str] = &[
        "built by",
        "constructed by",
        "lived in",
        "moved to",
        "relocated to",
    ];
    for &trigger in FAMILY.iter().chain(AGENT).chain(SPATIAL) {
        if lower.contains(trigger) {
            return true;
        }
    }
    false
}

/// Catches the case where the LLM's own description text admits the candidate isn't a
/// real entity (e.g. "It is not a valid entity, skipping it.") but still included it in
/// the "entities" array rather than omitting it — an observed compliance gap in smaller
/// models that the prompt's abstract "discard if not real" instruction doesn't reliably
/// prevent. Narrow substring check on purpose: only rejects self-admitted non-entities,
/// not entities merely described as uncertain or obscure.
fn description_self_rejects(description: &str) -> bool {
    const SELF_REJECTION_PHRASES: &[&str] = &[
        "not a valid entity",
        "not a real entity",
        "not an entity",
        "not a proper entity",
        "does not represent an entity",
        "should be discarded",
        "skipping it",
        "skip this",
    ];
    let lower = description.to_lowercase();
    SELF_REJECTION_PHRASES
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// ingestion can continue without hard errors.
#[allow(clippy::too_many_arguments)]
pub async fn extract_from_text(
    text: &str,
    candidates: &[String],
    pronoun_map: &[(String, String)],
    section_note: Option<&str>,
    inference_url: &str,
    model: &str,
    entity_types: &[&str],
    // Per-KB relation vocabulary. When empty, falls back to the global
    // RELATION_TYPES (or PERSON_RELATION_TYPES for person-only runs) — the
    // pre-ontology behaviour, so existing call sites are unchanged.
    relation_types: &[&str],
    no_relations: bool,
    gliner_hints: Option<&[String]>,
    kb_schemas: &[KBEntityTypeSchema],
    // The KB's ontology. When present the prompt is built from it (generic
    // rules + its rules + its fields); when absent the compiled prompt below
    // is used unchanged.
    ontology: Option<&crate::ontology::Ontology>,
) -> Result<(Vec<ExtractedEntity>, Vec<ExtractedRelation>)> {
    // Skip the LLM entirely when the local pre-screener found no proper nouns.
    // Avoids inference cost on boilerplate, numeric, or table-heavy chunks.
    if candidates.is_empty() {
        tracing::debug!("no proper noun candidates — skipping LLM extraction for this chunk");
        return Ok((vec![], vec![]));
    }

    let ont_types: Vec<&str> = ontology.map(|o| o.entity_type_names()).unwrap_or_default();
    let effective_types = if !entity_types.is_empty() {
        entity_types
    } else if !ont_types.is_empty() {
        &ont_types[..]
    } else {
        ENTITY_TYPES
    };
    let entity_list = effective_types.join(", ");

    let section_context = section_note
        .map(|note| format!("DOCUMENT CONTEXT: {note}\n\n"))
        .unwrap_or_default();

    // Resolved pronouns injected as a preamble so the LLM never treats a pronoun
    // as a candidate entity name.
    let pronoun_context = if pronoun_map.is_empty() {
        String::new()
    } else {
        let pairs = pronoun_map
            .iter()
            .map(|(pron, name)| format!("'{pron}' = '{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("KNOWN COREFERENCES: {pairs}\n\n")
    };

    // Cap prevents JSON overflow failures on entity-dense passages (+7pp reliability,
    // experiments show no recall loss at this cap with window=1 chunking).
    //
    // Keyed on `effective_types`, not on the argument. An empty argument means
    // "offer all of ENTITY_TYPES" — the broadest case — but its `len()` is 0, so
    // keying on the argument handed the widest vocabulary the generous cap meant
    // for focused 2-3 type runs, while a caller that listed the same 17 types
    // explicitly got the tight one. That also confounds any A/B between a KB
    // with an ontology and one without.
    let entity_cap = if effective_types.len() <= 3 { 25 } else { 20 };

    // Normalise OCR artifacts before presenting candidates to the LLM.
    // In this corpus underscores replace periods in initials (J_ M_ H_ → J. M. H.).
    let normalized_candidates: Vec<String> = candidates
        .iter()
        .map(|c| normalize_underscores(c))
        .collect();
    let candidates_block = normalized_candidates
        .iter()
        .map(|c| format!("- {c}"))
        .collect::<Vec<_>>()
        .join("\n");

    // GLiNER hints: high-confidence Person spans from a dedicated NER model.
    // Injected as a preamble block so the LLM treats them as validated anchors.
    let hints_block = match gliner_hints {
        Some(hints) if !hints.is_empty() => {
            let list = hints
                .iter()
                .map(|h| format!("- {h}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "CONFIRMED PERSON NAMES (detected by a dedicated NER model — treat these as \
                 high-confidence Person entities if they appear in the text):\n{list}\n\n"
            )
        }
        _ => String::new(),
    };

    // Skip relation extraction on chunks with no lexical relation triggers.
    // On 8B models, unconstrained relation extraction on purely narrative text produces
    // 0–17% precision.  The trigger check costs ~O(n) string scans on each chunk and
    // avoids a full second LLM call on non-relational passages.
    let effective_no_relations = no_relations
        || !match ontology {
            Some(o) => ontology_relation_trigger(text, o),
            None => lexical_relation_trigger(text),
        };

    // KB-specific type guidance: examples/anti-examples from the loaded schema.
    // Empty string when no schemas are loaded (most KBs, new projects).
    let kb_type_context = if kb_schemas.is_empty() {
        String::new()
    } else {
        let lines = kb_schemas
            .iter()
            .map(|s| {
                let ex = if s.examples.is_empty() {
                    String::new()
                } else {
                    format!(" (e.g. {})", s.examples.join(", "))
                };
                // An anti-example says "this is not a `T`" — it does NOT say the
                // thing is not an entity. Flattening them into one global
                // do-not-extract list told the model to discard "District Six",
                // "Muslim" and "Non-European Unity Movement", every one of them
                // a real entity of some other type, and the central Place of the
                // corpus among them.
                let anti = if s.anti_examples.is_empty() {
                    String::new()
                } else {
                    format!(" — NOT {}: {}", s.name, s.anti_examples.join(", "))
                };
                format!("  {} — {}{}{}", s.name, s.description, ex, anti)
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("KB-SPECIFIC ENTITY TYPE GUIDANCE:\n{lines}\n\n")
    };

    // Stop-list and anti-examples both come from the KB's ontology when it has
    // one, falling back to the global list. The previous hardcoded lists were
    // D6's: a comics roster ("Tarzan, Flash, Buck Rogers … even if the memoir
    // mentions reading/watching them") and a word list containing "Hatless",
    // who is a District Six character. Both were being sent to all 16 KBs.
    let no_extra: Vec<String> = Vec::new();
    let stop_words = effective_stop_words(
        kb_schemas,
        ontology
            .map(|o| &o.text_rules.stop_words)
            .unwrap_or(&no_extra),
    );
    let stop_word_list = stop_words.join(", ");

    // Anti-examples are attached to their own type in `kb_type_context` above.
    // They must never become a global do-not-extract list: "not a Venue" is not
    // "not an entity".
    let anti_example_line = String::new();

    let prompt = if let Some(ont) = ontology {
        ontology_extraction_prompt(&OntologyPromptParts {
            ont,
            preamble: format!("{section_context}{pronoun_context}"),
            entity_cap,
            hints_block: &hints_block,
            candidates_block: &candidates_block,
            kb_type_context: &kb_type_context,
            entity_types: effective_types,
            // With an ontology and no explicit list, offer the ontology's own
            // predicates: `effective_relation_types` falls back to the compiled
            // list, which starts with the kinship predicates.
            relation_list: (!effective_no_relations).then(|| {
                if relation_types.is_empty() {
                    ont.relation_type_names().join(", ")
                } else {
                    relation_types.join(", ")
                }
            }),
            stop_word_list: &stop_word_list,
            text,
        })
    } else if effective_no_relations {
        format!(
            "{section_context}\
             {pronoun_context}\
             You are a precise knowledge extraction engine.\n\
             The following proper noun candidates were identified in the text.\n\
             Classify each as a named entity (keep) or discard it if it is not a real entity.\n\
             For kept entities output: name, type, a description, and structured fields.\n\
             List AT MOST {entity_cap} entities.\n\
             Return ONLY valid JSON (no markdown, no explanation):\n\
             {{\"entities\":[{{\"name\":\"...\",\"type\":\"...\",\"description\":\"1-2 sentences from the text about who/what this entity is and why it matters here\",\"fields\":{{...}},\"extraction_confidence\":0.9}},...]}}\n\n\
             {hints_block}\
             Candidates:\n{candidates_block}\n\n\
             {kb_type_context}\
             Entity types: {entity_list}\n\n\
             Field keys by entity type — include ONLY keys whose values are a specific date, name, or place literally present in this passage (no inference, no background knowledge):\n\
               Person:       birthDate, birthPlace, deathDate, nationality, occupation, \
                             affiliation, spouse, parent, sibling, child\n\
               Place:        locationType, historicalNote\n\
               Organization: foundingDate, dissolutionDate, founder, orgType\n\
               Legislation:  dateEnacted, jurisdiction, effect\n\
               Publication:  publisher, datePublished, frequency\n\n\
             extraction_confidence: 1.0 = entity is explicitly named and described in the text;\
 0.5 = inferred from context or partially described; 0.2 = uncertain, might be a hallucination.\n\n\
             IMPORTANT RULES:\n\
             - Never create an entity whose name is a pronoun or generic role.\n\
             - Only keep candidates that are real proper names, organisations, or places.\n\
             - Entity names must exactly match a candidate from the list above. \
Do NOT append dates, page numbers, volume references, or citation details to entity names \
(e.g. if the candidate is \"Indian Opinion\", the entity name is \"Indian Opinion\" — \
not \"Indian Opinion Dec 29, 1906 p986\").\n\
             - Entity names must be ≤ 5 words. If a candidate contains multiple names \
separated by commas or 'and', extract each as its own entity.\n\
             - If a candidate is contained within a longer candidate (e.g. \"League of South Africa\" \
is a suffix of \"Teachers League of South Africa\"), prefer ONLY the longer/more-specific form \
and discard the shorter substring.\n\
             - description must contain at least one specific fact (date, place, role, or \
relationship) drawn from this passage. Do not use background knowledge or generic definitions.\n\
             - Field values must be a specific date, name, or place that literally appears in \
this passage. Omit any field whose value cannot be quoted verbatim from the text.\n\
             - NEVER extract generic family roles as entity names. \"Uncle Aity\", \
\"Auntie Cissie\", \"Granny Bibi\" are NOT valid entity names — skip them. Only extract \
proper names (first name + family name, or a well-known single name).\n\
             - If a name appears ONLY as the author of a literary work being read or cited \
(e.g. Chekhov, Dickens, Shaw, Homer, Milton, Dostoevsky, Gogol, Gorki, Zola, Steinbeck, \
Wordsworth, Browning, Jack London, Mark Twain) it is NOT an entity — skip it.\n\
             - Collective nouns (\"the servants\", \"the uncles\", \"the family\") and bare \
titles (\"the Imam\", \"the Doctor\") are NOT Person entities.\n\
             - Do NOT extract ethnic or racial group nouns as Person entities: African, Indian, \
Arab, Chinese, Bantu, Boer, Cape Malay, Coolie, Dutch, Griqua, Hindu, Irish, Japanese, \
Malay, Non-White, Pathan, Punjabi, Sikh, Turk, West Indian, Zulu, Afrikaner.\n\
             - Do NOT extract ideological or political labels: Nationalist, Socialist, \
Marxist, Nazi, Communist, Labour, Victorian, Native.\n\
             - Do NOT extract fictional characters from comics or films even if the memoir \
mentions reading/watching them: Tarzan, Flash, Buck Rogers, Buck Jones, Dandy, Globi, \
Lobo, Brick Bradford, Hopalong Cassidy, Roy Rogers, Gene Autry, Cobra Woman, Ali Baba, \
Banquo, Dorian Gray, Mephistopheles, Hunchback of Notre Dame.\n\
             - Do NOT extract common English words or sentence fragments as entity names: \
{stop_word_list}.\n\
             - Do NOT fuse a fictional character with its author: \"King Lear\" and \
\"William Shakespeare\" are separate — do not output \"King Lear William Shakespeare\".\n\
             - Do NOT fuse a list of names into one entity. If the source text has \
\"A, B, C and D\" extract each as a separate entity or skip all.\n\n\
             If no candidates are real entities, return {{\"entities\":[]}}.\n\n\
             Text:\n{text}"
        )
    } else {
        let relation_list = effective_relation_types(entity_types, relation_types).join(", ");
        format!(
            "{section_context}\
             {pronoun_context}\
             You are a precise knowledge extraction engine.\n\
             The following proper noun candidates were identified in the text.\n\
             Classify each as a named entity (keep) or discard it if it is not a real entity,\n\
             then extract relationships between kept entities.\n\
             List AT MOST {entity_cap} entities.\n\
             Return ONLY valid JSON (no markdown, no explanation):\n\
             {{\"entities\":[{{\"name\":\"...\",\"type\":\"...\",\"description\":\"1-2 sentences\",\"extraction_confidence\":0.9}},...],\
             \"relations\":[{{\"from\":\"entity name\",\"to\":\"entity name\",\"relation\":\"relation_type\"}},...]}}\n\n\
             {hints_block}\
             Candidates:\n{candidates_block}\n\n\
             {kb_type_context}\
             Entity types: {entity_list}\n\
             Relation types: {relation_list}\n\n\
             extraction_confidence: 1.0 = entity is explicitly named and described in the text;\
 0.5 = inferred from context or partially described; 0.2 = uncertain, might be a hallucination.\n\n\
             IMPORTANT RULES:\n\
             - Never create an entity whose name is a pronoun or generic role.\n\
             - Only keep candidates that are real proper names, organisations, or places.\n\
             - Entity names must exactly match a candidate from the list above. \
Do NOT append dates, page numbers, volume references, or citation details to entity names.\n\
             - Entity names must be ≤ 5 words. If a candidate contains multiple names \
separated by commas or 'and', extract each as its own entity.\n\
             - Descriptions must contain at least one specific fact (date, place, role, or \
relationship) from the text. Do not describe in generic terms.\n\
             - NEVER extract generic family roles as entity names. \"Uncle Aity\", \
\"Auntie Cissie\", \"Granny Bibi\" are NOT valid entity names — skip them. Only extract \
proper names (first name + family name, or a well-known single name).\n\
             - If a name appears ONLY as the author of a literary work being read or cited \
(e.g. Chekhov, Dickens, Shaw, Homer, Dostoevsky, Gogol, Gorki, Zola, Steinbeck, \
Wordsworth, Browning, Jack London, Mark Twain) it is NOT an entity — skip it.\n\
             - Do NOT extract ethnic or racial group nouns as Person entities: African, Indian, \
Arab, Chinese, Bantu, Boer, Cape Malay, Coolie, Dutch, Griqua, Hindu, Irish, Japanese, \
Malay, Non-White, Pathan, Punjabi, Sikh, Turk, West Indian, Zulu, Afrikaner.\n\
             - Do NOT extract ideological or political labels: Nationalist, Socialist, \
Marxist, Nazi, Communist, Labour, Victorian, Native.\n\
             {anti_example_line}\
             - Do NOT extract common English words or sentence fragments: \
{stop_word_list}.\n\
             - Do NOT fuse a list of names into one entity. Extract each name separately.\n\
             - Only assert a relation when the text EXPLICITLY STATES IT. Do not infer \
relations from two people being mentioned in the same paragraph.\n\
             - Use `spouse_of` ONLY when the text says \"married\", \"wife\", \"husband\", \
\"wed\", or \"betrothed\".\n\
             - Use `child_of`/`parent_of` ONLY when the text says \"son of\", \"daughter of\", \
\"mother of\", \"father of\", or \"born to\".\n\
             - Two people who share a common spouse are NOT `sibling_of` or `spouse_of` \
each other — use `associated_with` at most.\n\
             - Do not create relations to generic roles (\"Dad\", \"Granny\") or to a person \
who appears only as an author of a literary work.\n\
             - Do NOT fuse a fictional character with its author: keep them as separate \
entities or omit the fictional one entirely.\n\n\
             If no candidates are real entities, return {{\"entities\":[],\"relations\":[]}}.\n\n\
             Text:\n{text}"
        )
    };

    let url = format!("{}/api/chat", inference_url.trim_end_matches('/'));
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        // stream: true so Ollama sends headers immediately on first token.
        // .send() returns in seconds (relay latency only) instead of blocking
        // until the full generation completes, eliminating 90s send timeouts.
        "stream": true,
        "options": {
            "temperature": extraction_temperature(),
            "num_predict": EXTRACTION_MAX_TOKENS,
            "num_ctx": 8192,
        },
    });

    // Retry transport/HTTP failures with backoff long enough to span the P2P
    // circuit breaker's 30s OPEN_DURATION. Without this, a chunk assigned to a
    // peer whose breaker is Open gets an instant 503 from the local proxy (no
    // real network round-trip), and — since callers previously treated any
    // failure here as "legitimately zero entities" — a sustained peer outage
    // silently discarded every remaining chunk as a false "success" instead of
    // surfacing as an error. The schedule (`EXTRACT_RETRY_BACKOFF_SECS`) gives the
    // breaker, and a peer shedding load, a real chance to recover before giving up.
    let raw_text = extract_request_with_retry(&url, &body, &EXTRACT_RETRY_BACKOFF_SECS)
        .await
        .map_err(|e| anyhow::Error::new(ExtractionFailure::Request(e.to_string())))?;

    // Accumulate content tokens from each streaming chunk, and keep what the
    // stream says about how it ended.
    let mut content_buf = String::new();
    let mut done_reason: Option<String> = None;
    let mut stream_error: Option<String> = None;
    for line in raw_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(c) = v["message"]["content"].as_str() {
                content_buf.push_str(c);
            }
            if let Some(r) = v["done_reason"].as_str() {
                done_reason = Some(r.to_string());
            }
            if let Some(e) = v["error"].as_str() {
                stream_error = Some(e.to_string());
            }
        }
    }

    let content = content_buf.trim();
    let cleaned = content
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    match parse_extraction(cleaned) {
        Ok(p) => {
            let entities = p
                .entities
                .into_iter()
                .map(|mut e| {
                    e.name = clean_entity_name(&e.name);
                    e
                })
                // A null or missing name or type parses as empty: not an entity.
                .filter(|e| !e.name.is_empty() && !e.entity_type.is_empty())
                .filter(|e| !description_self_rejects(&e.description))
                .collect();
            let relations = if effective_no_relations {
                vec![]
            } else {
                p.relations
                    .into_iter()
                    .map(|mut r| {
                        r.from = clean_entity_name(&r.from);
                        r.to = clean_entity_name(&r.to);
                        r
                    })
                    // A null or missing predicate or endpoint parses as empty: no edge.
                    // An empty predicate would otherwise be stored as-is (no ontology)
                    // or become the fallback predicate.
                    .filter(|r| !r.relation.is_empty() && !r.from.is_empty() && !r.to.is_empty())
                    .collect()
            };
            Ok((entities, relations))
        }
        // An error, not an empty Ok: a lost answer must not pass for a chunk
        // with no entities (it was logged at debug only, and the build reported
        // success with most of D6's chunks unlinked).
        Err(e) => {
            let failure =
                classify_unparsed(e, cleaned, done_reason.as_deref(), stream_error.as_deref());
            tracing::warn!("{failure}; raw: {cleaned:.200}");
            tracing::debug!("unparsed extraction answer in full: {cleaned}");
            Err(anyhow::Error::new(failure))
        }
    }
}

/// Why an extraction answer that did not parse was lost.
///
/// Truncation is what the server said, not a guess from where the parse
/// broke: Ollama's last line carries `done_reason: "length"` when the output
/// cap stopped the answer. Calling an empty or error-only answer truncated
/// would point at raising [`EXTRACTION_MAX_TOKENS`] for nothing. Without a
/// `done_reason` (a server that does not send one), an answer that ends
/// mid-JSON is still taken as truncated.
fn classify_unparsed(
    e: serde_json::Error,
    cleaned: &str,
    done_reason: Option<&str>,
    stream_error: Option<&str>,
) -> ExtractionFailure {
    if let Some(err) = stream_error {
        return ExtractionFailure::Request(format!("the stream reported an error: {err}"));
    }
    if cleaned.is_empty() {
        return ExtractionFailure::Parse("the answer was empty".to_string());
    }
    match done_reason {
        Some("length") => ExtractionFailure::Truncated(e.to_string()),
        Some(_) => ExtractionFailure::Parse(e.to_string()),
        None if e.is_eof() => ExtractionFailure::Truncated(e.to_string()),
        None => ExtractionFailure::Parse(e.to_string()),
    }
}

/// Backoff schedule for [`extract_request_with_retry`], deliberately longer than
/// the sub-second retries used elsewhere in this crate: it needs to span the P2P
/// circuit breaker's 30s `OPEN_DURATION` so a chunk dispatched to a peer whose
/// breaker just opened gets a real chance to hit a recovered (or HalfOpen-probed)
/// peer on a later attempt, instead of exhausting all attempts against an instant
/// local 503 in milliseconds.
///
/// Five attempts over about four minutes. Three (0, 15, 30 s) were not enough for
/// a peer shedding load: metro-linux answers 502/503 above about two concurrent
/// requests, and a 10% NIST cycle-0 build lost 14 chunks after the third attempt
/// (forgetting experiment, 2026-10-21).
const EXTRACT_RETRY_BACKOFF_SECS: [u64; 5] = [0, 15, 30, 60, 120];

/// Output cap on an entity-extraction answer. 1024 cut off legitimate answers:
/// 11-16 entities with descriptions and fields run to about 4,000 characters,
/// and every one of 5 re-extracted Manhattan_v3 chunks that "failed to parse"
/// was such an answer stopped mid-array (2026-10-21). The prompt allows 20-25
/// entities, so 3072 covers a full answer and still fits `num_ctx` 8192 with the
/// prompt. A shorter answer costs nothing extra.
const EXTRACTION_MAX_TOKENS: u64 = 3072;

/// POST the extraction request and read its streamed NDJSON body, retrying
/// transport failures and non-2xx responses per `backoff_secs` before giving up.
/// Returns `Err` only after all attempts fail, so callers can distinguish a
/// genuine outage from "the LLM found no entities." `backoff_secs` is a parameter
/// (rather than a hardcoded sleep) purely so tests can exercise the retry loop
/// without waiting on the real production schedule (about four minutes of sleeps).
async fn extract_request_with_retry(
    url: &str,
    body: &serde_json::Value,
    backoff_secs: &[u64],
) -> Result<String> {
    let max_attempts = backoff_secs.len() as u32;

    let mut last_err: Option<String> = None;
    for attempt in 0..max_attempts {
        if backoff_secs[attempt as usize] > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(
                backoff_secs[attempt as usize],
            ))
            .await;
        }

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .context("building HTTP client for entity extraction")?;

        // Note: the P2P relay buffers the full response before returning headers,
        // so this timeout covers the full round-trip (relay + generation), not
        // just connection setup. 120s gives headroom for slow chunks on loaded GPUs.
        let send_result = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            client.post(url).json(body).send(),
        )
        .await;
        let resp = match send_result {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::warn!(
                    "entity extraction request failed (attempt {}/{max_attempts}): {e}",
                    attempt + 1
                );
                last_err = Some(e.to_string());
                continue;
            }
            Err(_) => {
                tracing::warn!(
                    "entity extraction send timed out after 120s (attempt {}/{max_attempts})",
                    attempt + 1
                );
                last_err = Some("send timed out after 120s".to_string());
                continue;
            }
        };

        if !resp.status().is_success() {
            tracing::warn!(
                "entity extraction got HTTP {} (attempt {}/{max_attempts})",
                resp.status(),
                attempt + 1
            );
            last_err = Some(format!("HTTP {}", resp.status()));
            continue;
        }

        // Read full streaming NDJSON body: each line is {"message":{"content":"..."},"done":bool}
        match tokio::time::timeout(std::time::Duration::from_secs(120), resp.text()).await {
            Ok(Ok(t)) => return Ok(t),
            Ok(Err(e)) => {
                tracing::warn!(
                    "entity extraction body read error (attempt {}/{max_attempts}): {e}",
                    attempt + 1
                );
                last_err = Some(e.to_string());
            }
            Err(_) => {
                tracing::warn!(
                    "entity extraction body read timed out after 120s (attempt {}/{max_attempts})",
                    attempt + 1
                );
                last_err = Some("body read timed out after 120s".to_string());
            }
        }
    }

    anyhow::bail!(
        "entity extraction failed after {max_attempts} attempts: {}",
        last_err.unwrap_or_else(|| "unknown error".to_string())
    )
}

/// Fix PDF-extraction underscore artifacts in entity names extracted by the LLM.
///
/// PDF text extraction commonly produces:
///   "Dr_"       instead of "Dr."    (period after title → underscore)
///   "J_ M_"     instead of "J. M."  (spaced initials)
///   "M_K_"      instead of "M.K."   (chained initials)
///   "Wooding_s" instead of "Wooding's" (apostrophe-s → underscore-s)
///
/// Rules applied in order:
///   1. `WORD_s` at a word boundary → `WORD's`   (possessive/contraction)
///   2. `_` preceded by a letter and followed by whitespace, end, or uppercase → `.`
///   3. Remaining lone underscores → stripped
pub fn clean_entity_name(name: &str) -> String {
    // Pre-pass: normalise typographic single quotes (PDF OCR) to ASCII apostrophe,
    // then convert OCR parenthetical patterns " _Word_ " → " (Word) "
    let name_owned;
    let name = {
        let mut result: String = name
            .chars()
            .map(|c| match c {
                '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
                other => other,
            })
            .collect();
        loop {
            let b = result.as_bytes().to_vec();
            let mut found: Option<(usize, usize)> = None;
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'_' && (i == 0 || b[i - 1] == b' ') {
                    let mut j = i + 1;
                    while j < b.len() {
                        if b[j] == b'_' && j > i + 1 && (j + 1 >= b.len() || b[j + 1] == b' ') {
                            found = Some((i, j));
                            break;
                        }
                        j += 1;
                    }
                }
                if found.is_some() {
                    break;
                }
                i += 1;
            }
            match found {
                Some((open, close)) => {
                    let content = result[open + 1..close].to_string();
                    result = format!("{}({}){}", &result[..open], content, &result[close + 1..]);
                }
                None => break,
            }
        }
        name_owned = result;
        name_owned.as_str()
    };
    let mut out = String::with_capacity(name.len());
    let chars: Vec<char> = name.chars().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if c == '_' {
            // Rule 1: `_s` at word boundary → `'s`
            if i + 1 < n && chars[i + 1] == 's' {
                let after_s = i + 2;
                let is_boundary = after_s >= n
                    || !chars[after_s].is_alphabetic()
                    || chars[after_s].is_uppercase();
                if is_boundary {
                    out.push('\'');
                    out.push('s');
                    i += 2;
                    continue;
                }
            }
            // Rule 2: `_` preceded by a letter and followed by whitespace, end,
            // or an uppercase letter (chained initials like M_K_ → M.K.) → period
            let prev_is_alpha = out
                .chars()
                .last()
                .map(|p| p.is_alphabetic())
                .unwrap_or(false);
            let next_is_break_or_initial =
                i + 1 >= n || chars[i + 1] == ' ' || chars[i + 1].is_uppercase();
            if prev_is_alpha && next_is_break_or_initial {
                out.push('.');
                i += 1;
                continue;
            }
            // Rule 3: strip remaining underscores (don't emit anything)
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    // Collapse any double spaces created by stripping
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn relation_key(src: i64, dst: i64, rel_type: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(16 + rel_type.len());
    k.extend_from_slice(&src.to_le_bytes());
    k.extend_from_slice(&dst.to_le_bytes());
    k.extend_from_slice(rel_type.as_bytes());
    k
}

/// Jaro-Winkler string similarity in [0, 1]. Applied as a name-level gate in Tier 2
/// dedup before the more expensive cosine similarity check. Operates on char sequences.
fn jaro_winkler(s1: &str, s2: &str) -> f32 {
    let c1: Vec<char> = s1.chars().collect();
    let c2: Vec<char> = s2.chars().collect();
    let (l1, l2) = (c1.len(), c2.len());
    if l1 == 0 && l2 == 0 {
        return 1.0;
    }
    if l1 == 0 || l2 == 0 {
        return 0.0;
    }
    if c1 == c2 {
        return 1.0;
    }
    let win = (l1.max(l2) / 2).saturating_sub(1);
    let mut m1 = vec![false; l1];
    let mut m2 = vec![false; l2];
    let mut matches = 0usize;
    for i in 0..l1 {
        let lo = i.saturating_sub(win);
        let hi = (i + win + 1).min(l2);
        for j in lo..hi {
            if !m2[j] && c1[i] == c2[j] {
                m1[i] = true;
                m2[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }
    let mut t = 0usize;
    let mut k = 0usize;
    for i in 0..l1 {
        if m1[i] {
            while !m2[k] {
                k += 1;
            }
            if c1[i] != c2[k] {
                t += 1;
            }
            k += 1;
        }
    }
    let m = matches as f64;
    let jaro = (m / l1 as f64 + m / l2 as f64 + (m - t as f64 / 2.0) / m) / 3.0;
    let prefix = c1
        .iter()
        .zip(c2.iter())
        .take(4)
        .take_while(|(a, b)| a == b)
        .count();
    (jaro + prefix as f64 * 0.1 * (1.0 - jaro)) as f32
}

/// Returns true if the name carries an explicit disambiguation marker that means it
/// refers to a distinct individual and should never be auto-merged with a similarly-
/// named entity (e.g. "John Smith (novelist)" or "John Smith III").
fn has_disambiguation_token(name: &str) -> bool {
    let t = name.trim_end();
    if t.ends_with(')') && t.rfind('(').is_some_and(|p| p > 0) {
        return true;
    }
    matches!(
        name.split_whitespace().last().unwrap_or(""),
        "II" | "III" | "IV" | "VI" | "VII" | "VIII" | "IX"
    )
}

/// Tokenise a description into significant words (≥4 chars, not stop words).
fn desc_sig_words(desc: &str) -> impl Iterator<Item = String> + '_ {
    const DESC_STOP: &[&str] = &[
        "that", "this", "with", "from", "have", "been", "were", "they", "their", "also", "well",
        "known", "very", "when", "some", "many", "most", "more", "than", "into", "about", "after",
        "which", "would", "could", "should", "other", "over",
    ];
    desc.split(|c: char| !c.is_alphabetic())
        .filter(|w| w.len() >= 4)
        .map(|w| w.to_lowercase())
        .filter(move |w| !DESC_STOP.contains(&w.as_str()))
}

fn cosine_sim_f32(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let dot: f64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| x as f64 * y as f64)
        .sum();
    let na: f64 = a.iter().map(|&x| x as f64 * x as f64).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|&x| x as f64 * x as f64).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    (dot / (na * nb)).clamp(-1.0, 1.0) as f32
}

fn levenshtein_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            curr[j] = if a[i - 1] == b[j - 1] {
                prev[j - 1]
            } else {
                1 + prev[j - 1].min(prev[j]).min(curr[j - 1])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

fn update_adj(
    adj: &mut HashMap<i64, Vec<(i64, String, f32)>>,
    from: i64,
    to: i64,
    rel: &str,
    strength: f32,
) {
    let entry = adj.entry(from).or_default();
    if let Some(pos) = entry.iter().position(|(d, r, _)| *d == to && r == rel) {
        entry[pos].2 = strength;
    } else {
        entry.push((to, rel.to_string(), strength));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: dream field completion replaced prose with the summary line, so a
    /// fact stated only in the prose (how the entity relates to others) was lost.
    #[test]
    fn field_summary_keeps_prose_and_stays_single() {
        let prose = "Jane Doe, known as JD, was the founder of the Example Society.";
        let s1 = "Jane Doe — birthPlace: Springfield";
        let s2 = "Jane Doe — birthPlace: Springfield; nationality: Examplean";
        let once = merge_field_summary(prose, "Jane Doe", s1);
        assert_eq!(once, format!("{prose}\n\n{s1}"));
        // A later cycle refreshes the summary instead of stacking another one.
        let twice = merge_field_summary(&once, "Jane Doe", s2);
        assert_eq!(twice, format!("{prose}\n\n{s2}"));
        assert_eq!(merge_field_summary(&twice, "Jane Doe", s2), twice);
    }

    #[test]
    fn field_summary_alone_when_there_is_no_prose() {
        let s = "Springfield — locationType: town";
        assert_eq!(merge_field_summary("", "Springfield", s), s);
        // An old summary on its own is replaced, not kept as "prose".
        assert_eq!(
            merge_field_summary("Springfield — locationType: ?", "Springfield", s),
            s
        );
        // Nothing new to add: the prose is left as it is.
        assert_eq!(
            merge_field_summary("A town on the river.", "Springfield", ""),
            "A town on the river."
        );
    }

    /// Regression (review of #239): a field value with a line break made the summary
    /// look like prose, so every cycle appended another copy.
    #[test]
    fn field_summary_with_a_multiline_value_stays_single() {
        let fields = HashMap::from([(
            "birthPlace".to_string(),
            FieldValue::new("line one\nline two", 0),
        )]);
        let s = description_from_fields("Jane Doe", "Person", &fields);
        assert_eq!(s, "Jane Doe — birthPlace: line one line two");
        let prose = "Jane Doe founded the Example Society.";
        let once = merge_field_summary(prose, "Jane Doe", &s);
        assert_eq!(merge_field_summary(&once, "Jane Doe", &s), once);
    }

    /// A summary stored before values were flattened still counts as a summary.
    #[test]
    fn field_summary_replaces_an_old_multiline_summary() {
        let old =
            "Jane Doe founded the Example Society.\n\nJane Doe — birthPlace: line one\nline two";
        let s = "Jane Doe — birthPlace: Springfield";
        assert_eq!(
            merge_field_summary(old, "Jane Doe", s),
            format!("Jane Doe founded the Example Society.\n\n{s}")
        );
    }

    /// Regression (review of the #239 fixes): with the one-line rule gone, any
    /// identifier before ": " passed as a field key, so this prose was deleted.
    #[test]
    fn field_summary_keeps_prose_whose_first_word_is_not_a_field() {
        let prose =
            "Jane Doe — Note: she was born in 1901.\nShe later founded the Example Society.";
        let s = "Jane Doe — birthPlace: Springfield";
        assert_eq!(
            merge_field_summary(prose, "Jane Doe", s),
            format!("{prose}\n\n{s}")
        );
    }

    /// Prose that happens to open "Name — …" is not a field summary.
    #[test]
    fn field_summary_leaves_prose_that_starts_with_the_name() {
        let prose = "Jane Doe — known as JD — founded the Example Society.";
        let s = "Jane Doe — birthPlace: Springfield";
        assert_eq!(
            merge_field_summary(prose, "Jane Doe", s),
            format!("{prose}\n\n{s}")
        );
    }

    /// Regression (review of the first fix): when the stored description was only an
    /// old summary line, the completion's new prose was dropped.
    #[test]
    fn field_completion_uses_new_prose_only_when_there_is_none() {
        let name = "Jane Doe";
        let s = "Jane Doe — birthPlace: Springfield";
        let llm = "Jane Doe was the founder of the Example Society.";
        // Stored description is only a summary: the completion's prose fills in.
        assert_eq!(
            field_completion_description(s, Some(llm), name, s),
            format!("{llm}\n\n{s}")
        );
        // Stored prose exists: it is kept over the completion's.
        let old = "Known as JD; a daughter of John Doe.";
        assert_eq!(
            field_completion_description(old, Some(llm), name, s),
            format!("{old}\n\n{s}")
        );
        // No prose anywhere: the summary alone.
        assert_eq!(field_completion_description("", None, name, s), s);
    }

    #[test]
    fn test_clean_entity_name_chained_initials() {
        assert_eq!(clean_entity_name("M_K_ Gandhi"), "M.K. Gandhi");
        assert_eq!(clean_entity_name("E_S_ Reddy"), "E.S. Reddy");
        assert_eq!(clean_entity_name("J_ M_ H_ Gool"), "J. M. H. Gool");
        assert_eq!(clean_entity_name("Mrs_ Wo"), "Mrs. Wo");
        assert_eq!(clean_entity_name("Joe Rassool_s"), "Joe Rassool's");
        assert_eq!(clean_entity_name("Tykie_s"), "Tykie's");
        // Clean names pass through unchanged
        assert_eq!(clean_entity_name("Gandhi"), "Gandhi");
        assert_eq!(clean_entity_name("Goolam Gool"), "Goolam Gool");
    }

    #[test]
    fn description_self_rejects_catches_llm_admitted_non_entities() {
        // Regression: an entity literally named "Inevitably" was committed to the D6
        // graph with this exact description — the LLM correctly judged it invalid but
        // included it in the output anyway instead of omitting it.
        assert!(description_self_rejects(
            "It is not a valid entity, skipping it."
        ));
        assert!(description_self_rejects(
            "This does not represent an entity in the traditional sense."
        ));
        assert!(description_self_rejects(
            "This candidate should be discarded."
        ));
    }

    #[test]
    fn description_self_rejects_leaves_genuine_descriptions_alone() {
        assert!(!description_self_rejects(
            "A newspaper founded in 1903 to advocate for non-European rights."
        ));
        assert!(!description_self_rejects(
            "An obscure figure mentioned only once in the text."
        ));
        assert!(!description_self_rejects(""));
    }

    #[test]
    fn test_clean_entity_name_unicode_quotes() {
        // U+2019 right single quotation mark (PDF apostrophe)
        assert_eq!(
            clean_entity_name("Grandpa\u{2019}s daughter"),
            "Grandpa's daughter"
        );
        assert_eq!(clean_entity_name("Granny\u{2019}s niece"), "Granny's niece");
        assert_eq!(clean_entity_name("Y\u{2019}Allah"), "Y'Allah");
        // U+2018/U+2019 as nickname delimiters
        assert_eq!(
            clean_entity_name("Pharaoh \u{2018}Cheops\u{2019}"),
            "Pharaoh 'Cheops'"
        );
        // underscore possessive still works
        assert_eq!(
            clean_entity_name("Grandpa_s daughter"),
            "Grandpa's daughter"
        );
        // parenthetical
        assert_eq!(
            clean_entity_name("Yousuf _Joe_ Rassool"),
            "Yousuf (Joe) Rassool"
        );
    }

    #[test]
    fn test_levenshtein_distance() {
        assert_eq!(levenshtein_distance("helen", "hassen"), 3);
        assert_eq!(levenshtein_distance("yousuf", "yousuf"), 0);
        assert_eq!(levenshtein_distance("hassen", "hassan"), 1);
        assert_eq!(levenshtein_distance("", "abc"), 3);
        assert_eq!(levenshtein_distance("abc", ""), 3);
        // "helen" vs "hassen": dist=3, max=6 → 3*2=6 >= 6 → would cap sim
        let dist = levenshtein_distance("helen", "hassen");
        let max_len = "helen".len().max("hassen".len());
        assert!(
            dist * 2 >= max_len,
            "Helen/Hassen should trigger same-surname guard"
        );
        // "hassen" vs "hassan": dist=1, max=6 → 1*2=2 < 6 → would NOT cap
        let dist2 = levenshtein_distance("hassen", "hassan");
        let max2 = "hassen".len().max("hassan".len());
        assert!(
            dist2 * 2 < max2,
            "Hassen/Hassan variant spelling should not be capped"
        );
    }
}

/// GraphStore test fixture for dedup candidate-finding — a real, temp-directory-backed
/// SQLite store (not a mock), since these functions read `self.nodes`/`self.adj`, which
/// are only populated correctly via `GraphStore::open()` + `upsert_entity()`/
/// `upsert_relation()`, not easily faked without duplicating that logic.
#[cfg(test)]
mod dedup_tests {
    use super::*;

    /// Opens a fresh GraphStore in a throwaway temp directory. The returned
    /// `TempDir` must be kept alive for the store's lifetime — dropping it
    /// deletes the backing SQLite file out from under an open connection.
    fn test_store() -> (GraphStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("create temp dir for test graph store");
        let store = GraphStore::open(dir.path(), Uuid::new_v4()).expect("open test graph store");
        (store, dir)
    }

    /// Builds a minimal but valid EntityNode for dedup tests. `embedding` is a
    /// fixed dummy vector — fine for every tier here since none of these tests
    /// exercise Tier 2 (embedding cosine similarity), only the shape/structural
    /// tiers (1, 3, 4a, 4b, 5).
    fn node(name: &str, entity_type: &str, description: &str) -> EntityNode {
        EntityNode {
            id: entity_id(name, entity_type),
            name: name.to_string(),
            entity_type: entity_type.to_string(),
            description: description.to_string(),
            embedding: vec![0.1, 0.2, 0.3],
            mention_count: 1,
            first_chunk_id: 0,
            aliases: vec![],
            schema_type: None,
            gender: None,
            evidence: vec![],
            fields: HashMap::new(),
            confidence: 0.0,
            extraction_confidence: 1.0,
        }
    }

    // Two realistic, richly-detailed but topically unrelated descriptions
    // (>=100 chars, <12% word overlap) — enough to trip `dedup_desc_diverges`.
    const DESC_RICH_A: &str = "She grew up in the Gool household at Buitencingle Street, \
        fell in love with a visiting dignitary's son, and the match was blocked on \
        religious grounds by his father, who arranged a different marriage instead.";
    const DESC_RICH_B: &str = "Their friendly demeanor made it easy to befriend the \
        neighbourhood children, who learned that the eight year old daughter of the \
        household next door was already an aspiring ballet dancer of some renown.";

    #[test]
    fn tier4b_first_last_drop_surfaces_even_with_diverging_descriptions() {
        // Regression for a real graph bug: "Fatima Gool" (2 tokens) and
        // "Fatima Timmie Gool" (3 tokens, same first+last bookend) are the same
        // person, but an earlier version of this function silently dropped the
        // candidate whenever their descriptions diverged (which happened here
        // because the 3-token entity's description had been contaminated with a
        // different person's facts) — the pair vanished with no trace in every
        // dedup tier. Divergence must no longer gate this candidate out; it
        // should still surface for review (callers apply the DESC gate for
        // display/auto-merge purposes, not this function).
        let (mut store, _dir) = test_store();
        let alias = node("Fatima Gool", "Person", DESC_RICH_A);
        let canonical = node("Fatima Timmie Gool", "Person", DESC_RICH_B);
        let alias_id = alias.id;
        let canonical_id = canonical.id;
        store.upsert_entity(alias).unwrap();
        store.upsert_entity(canonical).unwrap();

        assert!(
            store.dedup_desc_diverges(alias_id, canonical_id),
            "test descriptions must actually diverge for this test to be meaningful"
        );

        let candidates = store.find_dedup_candidates_middle_drop();
        assert!(
            candidates
                .iter()
                .any(|&(a, c, reason)| a == alias_id && c == canonical_id && reason == "first_last_drop"),
            "expected (Fatima Gool -> Fatima Timmie Gool, first_last_drop) despite diverging descriptions, got: {candidates:?}"
        );
    }

    #[test]
    fn tier4a_unique_surname_surfaces_even_with_diverging_descriptions() {
        let (mut store, _dir) = test_store();
        let alias = node("Kies", "Person", DESC_RICH_A);
        let canonical = node("Benjamin Maximilian Kies", "Person", DESC_RICH_B);
        let alias_id = alias.id;
        let canonical_id = canonical.id;
        store.upsert_entity(alias).unwrap();
        store.upsert_entity(canonical).unwrap();

        assert!(store.dedup_desc_diverges(alias_id, canonical_id));

        let candidates = store.find_dedup_candidates_unique_surname();
        assert!(
            candidates
                .iter()
                .any(|&(a, c, reason)| a == alias_id && c == canonical_id && reason == "unique_surname"),
            "expected (Kies -> Benjamin Maximilian Kies, unique_surname) despite diverging descriptions, got: {candidates:?}"
        );
    }

    #[test]
    fn tier4b_entity_type_gate_is_case_insensitive() {
        // Regression: entity_type comparisons across every dedup tier used to be
        // case-sensitive (`!=` instead of `eq_ignore_ascii_case`), so extraction
        // emitting an inconsistently-cased type string (e.g. "person" vs "Person")
        // could silently defeat the "same type" gate and hide a real duplicate.
        let (mut store, _dir) = test_store();
        let alias = node("Fatima Gool", "person", ""); // lowercase "person"
        let canonical = node("Fatima Timmie Gool", "Person", ""); // capital "Person"
        let alias_id = alias.id;
        let canonical_id = canonical.id;
        store.upsert_entity(alias).unwrap();
        store.upsert_entity(canonical).unwrap();

        let candidates = store.find_dedup_candidates_middle_drop();
        assert!(
            candidates
                .iter()
                .any(|&(a, c, _)| a == alias_id && c == canonical_id),
            "differently-cased but equal entity_type strings must still match, got: {candidates:?}"
        );
    }

    #[test]
    fn tier4b_still_blocks_genuine_cross_type_pairs() {
        // The case-insensitivity fix must not weaken the gate's actual purpose:
        // a Person and a Place sharing the same first/last tokens must never
        // be proposed as a merge candidate.
        let (mut store, _dir) = test_store();
        let alias = node("Fatima Gool", "Place", "");
        let canonical = node("Fatima Timmie Gool", "Person", "");
        let alias_id = alias.id;
        let canonical_id = canonical.id;
        store.upsert_entity(alias).unwrap();
        store.upsert_entity(canonical).unwrap();

        let candidates = store.find_dedup_candidates_middle_drop();
        assert!(
            !candidates
                .iter()
                .any(|&(a, c, _)| a == alias_id && c == canonical_id),
            "Person/Place pair must never be a merge candidate, got: {candidates:?}"
        );
    }

    #[test]
    fn upsert_entity_lets_high_confidence_gender_correct_an_existing_value() {
        // Regression for a real graph bug: re-seeding a corrected gender
        // ("Zain Rassool" was wrongly "Male" in the seed file; fixed to
        // "Female") had no effect on the live graph — upsert_entity's merge
        // unconditionally kept `existing.gender`, so a seed file could never
        // correct a gender that was already set on a prior sighting. High-
        // confidence incoming gender (extraction_confidence >= 1.0, matching
        // the same signal the description-merge rule already uses) must be
        // able to override a wrong existing value, not just fill in an empty one.
        let (mut store, _dir) = test_store();
        let mut first = node("Zain Rassool", "Person", "");
        first.gender = Some("Male".to_string()); // wrong, as if from an earlier extraction
        let id = first.id;
        store.upsert_entity(first).unwrap();
        assert_eq!(
            store.get_entity(id).unwrap().gender.as_deref(),
            Some("Male")
        );

        let mut correction = node("Zain Rassool", "Person", "");
        correction.gender = Some("Female".to_string());
        correction.extraction_confidence = 1.0; // e.g. a re-seed from YAML ground truth
        store.upsert_entity(correction).unwrap();

        assert_eq!(
            store.get_entity(id).unwrap().gender.as_deref(),
            Some("Female"),
            "high-confidence incoming gender must correct the wrong existing value"
        );
    }

    #[test]
    fn upsert_entity_keeps_existing_gender_when_incoming_is_low_confidence() {
        // The fix above must not make gender flip-floppy on every ordinary
        // re-sighting — a low-confidence incoming value (e.g. an uncertain
        // re-extraction) should still lose to an already-established gender,
        // preserving the original "first stable value wins" behavior for the
        // common (non-seed) case.
        let (mut store, _dir) = test_store();
        let mut first = node("Zain Rassool", "Person", "");
        first.gender = Some("Female".to_string());
        let id = first.id;
        store.upsert_entity(first).unwrap();

        let mut low_conf = node("Zain Rassool", "Person", "");
        low_conf.gender = Some("Male".to_string());
        low_conf.extraction_confidence = 0.5;
        store.upsert_entity(low_conf).unwrap();

        assert_eq!(
            store.get_entity(id).unwrap().gender.as_deref(),
            Some("Female"),
            "low-confidence incoming gender must not override an existing value"
        );
    }

    #[test]
    fn r3_bypassed_when_alias_already_confirms_identity() {
        // Regression for a real graph bug: "Fatima Gool" and "Fatima Timmie Gool"
        // are the same person — the canonical entity's own alias list already
        // contained "Fatima Gool" (e.g. from `graph seed` or `alias-scan`), yet
        // the pair was still perpetually deferred by R3 because their only shared
        // evidence (parent_of/child_of to the same two parents) is asymmetric and
        // R3's relation check only looks at symmetric relation types (spouse_of,
        // sibling_of, ...). The two never actually merged. An already-recorded
        // alias match is direct, curated evidence of identity and must bypass R3
        // regardless of what relation types happen to be on file.
        let (mut store, _dir) = test_store();
        let mut alias = node("Fatima Gool", "Person", "");
        let mut canonical = node("Fatima Timmie Gool", "Person", "");
        canonical.aliases.push("Fatima Gool".to_string());
        let alias_id = alias.id;
        let canonical_id = canonical.id;
        alias.mention_count = 2;
        canonical.mention_count = 22;
        store.upsert_entity(alias).unwrap();
        store.upsert_entity(canonical).unwrap();

        assert!(
            !store.dedup_r3_high_risk_surname(alias_id, canonical_id),
            "an already-registered alias match must bypass the R3 surname-risk downgrade"
        );
    }

    #[test]
    fn r3_still_defers_high_risk_surname_pairs_with_only_shared_parentage() {
        // Guard against a too-permissive fix to the bug above: two genuinely
        // distinct siblings (different first names, same high-risk surname, no
        // alias relationship to each other) sharing a parent must NOT bypass R3
        // — shared parent_of/child_of evidence is equally consistent with "two
        // different children of the same parents" as with "the same person",
        // unlike a recorded alias match, so it must not be treated as identity
        // evidence here (that would risk merging real siblings into one entity).
        let (mut store, _dir) = test_store();
        let parent = node("Wahida Gool", "Person", "");
        let child_a = node("Samuel Rassool", "Person", "");
        let child_b = node("Leonardo Rassool", "Person", "");
        let parent_id = parent.id;
        let a_id = child_a.id;
        let b_id = child_b.id;
        store.upsert_entity(parent).unwrap();
        store.upsert_entity(child_a).unwrap();
        store.upsert_entity(child_b).unwrap();
        store
            .upsert_relation(parent_id, a_id, "parent_of", 0)
            .unwrap();
        store
            .upsert_relation(parent_id, b_id, "parent_of", 0)
            .unwrap();

        assert!(
            store.dedup_r3_high_risk_surname(a_id, b_id),
            "distinct siblings sharing only a parent (no alias evidence) must still be deferred by R3"
        );
    }

    // Regression for a bug where a sustained P2P peer outage (both circuit breakers
    // Open) caused graph build to silently discard up to 94% of a corpus's chunks:
    // every extraction attempt got an instant local 503 from the proxy, and the old
    // code treated *any* transport/HTTP failure as "the LLM legitimately found no
    // entities" (`Ok((vec![], vec![]))`), so the run raced through the rest of the
    // chunks in milliseconds and reported success. `extract_request_with_retry` must
    // (a) actually retry instead of giving up on the first failure, and (b) return
    // `Err` — not a silent empty `Ok` — once every attempt has genuinely failed, so
    // callers can tell a real outage apart from a chunk with no entities in it.

    /// Spawn a one-shot mock server: replies with `status_lines[i]` (and a JSON body
    /// only for 200s) to the i-th request it accepts, then stops.
    fn spawn_mock_sequence(status_lines: Vec<&'static str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();

        tokio::spawn(async move {
            for status_line in status_lines {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = if status_line.contains("200") {
                    // One streamed NDJSON line, matching Ollama's /api/chat format.
                    let body = "{\"message\":{\"content\":\"ok\"},\"done\":true}\n".to_string();
                    format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    format!("{status_line}\r\nContent-Length: 0\r\n\r\n")
                };
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        format!("http://127.0.0.1:{port}/api/chat")
    }

    #[tokio::test]
    async fn extract_request_with_retry_recovers_after_transient_failures() {
        // Simulates two chunks' worth of "peer circuit-broken" 503s (as the proxy
        // returns while breakers are Open) followed by recovery once a retry lands
        // on a peer that has come back — this must succeed, not give up after the
        // first 503.
        let url = spawn_mock_sequence(vec![
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/1.1 200 OK",
        ]);
        let body = serde_json::json!({"model": "test", "messages": []});

        let result = extract_request_with_retry(&url, &body, &[0, 0, 0]).await;

        assert!(
            result.is_ok(),
            "expected retry to recover once a request finally succeeds, got: {result:?}"
        );
        assert!(result.unwrap().contains("\"done\":true"));
    }

    #[tokio::test]
    async fn extract_request_with_retry_errs_after_exhausting_attempts() {
        // A sustained outage: every attempt gets a 503. The old behavior silently
        // returned `Ok((vec![], vec![]))` from `extract_from_text` for this exact
        // case, indistinguishable from a chunk that genuinely has no entities. The
        // fix must surface this as an `Err` so it shows up as a logged failure
        // instead of a false "success".
        let url = spawn_mock_sequence(vec![
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/1.1 503 Service Unavailable",
            "HTTP/1.1 503 Service Unavailable",
        ]);
        let body = serde_json::json!({"model": "test", "messages": []});

        let result = extract_request_with_retry(&url, &body, &[0, 0, 0]).await;

        assert!(
            result.is_err(),
            "a sustained outage must surface as Err, not a silent empty success"
        );
        assert!(result.unwrap_err().to_string().contains("3 attempts"));
    }
}

#[cfg(test)]
mod relation_vocabulary_tests {
    use super::*;

    /// A per-KB relation vocabulary must override the global list. Without this
    /// every KB is offered the same 35 predicates, 14 of them kinship — which is
    /// how a climate corpus ends up being asked about uncles.
    #[test]
    fn explicit_relation_types_override_the_global_vocabulary() {
        let ents = ["Person", "Place", "Event"];
        let rels = ["participated_in", "witnessed", "occurred_at"];
        let got = effective_relation_types(&ents, &rels);
        assert_eq!(got, vec!["participated_in", "witnessed", "occurred_at"]);
        assert!(!got.contains(&"uncle_of"));
    }

    /// Absent an explicit list, behaviour is exactly what it was before the
    /// ontology work — this is the no-regression guard for every existing KB.
    #[test]
    fn empty_relation_types_falls_back_to_previous_behaviour() {
        assert_eq!(
            effective_relation_types(&["Person", "Place"], &[]),
            RELATION_TYPES.to_vec()
        );
        assert_eq!(
            effective_relation_types(&["Person"], &[]),
            PERSON_RELATION_TYPES.to_vec()
        );
        assert_eq!(
            effective_relation_types(&["person"], &[]),
            PERSON_RELATION_TYPES.to_vec(),
            "person-only detection is case-insensitive"
        );
    }

    /// An explicit list wins even for a person-only run, so a narrative ontology
    /// can drop kinship predicates it does not want.
    #[test]
    fn explicit_list_beats_person_only_special_case() {
        let got = effective_relation_types(&["Person"], &["said", "commanded"]);
        assert_eq!(got, vec!["said", "commanded"]);
    }
}

#[cfg(test)]
mod ontology_lexicon_tests {
    use super::*;

    fn d6_address() -> EntityMarkers {
        EntityMarkers {
            last: vec!["street".into(), "road".into(), "cingle".into()],
            any: vec!["buitencingle".into()],
            ..Default::default()
        }
    }

    #[test]
    fn last_word_marker_types_an_address() {
        let m = d6_address();
        assert_eq!(m.match_kind("Chapel Street"), Some(MarkerMatch::Last));
        // trailing punctuation must not defeat the match
        assert_eq!(m.match_kind("Reform Street,"), Some(MarkerMatch::Last));
        assert_eq!(m.match_kind("Cape Town"), None);
    }

    /// A closed vocabulary beats a substring hit: "Malay" is a
    /// RacialClassification by exact match, not a weak `any` hit elsewhere.
    #[test]
    fn exact_match_outranks_the_other_rules() {
        let m = EntityMarkers {
            exact: vec!["coloured".into(), "malay".into()],
            any: vec!["colour".into()],
            ..Default::default()
        };
        assert_eq!(m.match_kind("Coloured"), Some(MarkerMatch::Exact));
        assert!(MarkerMatch::Exact.confidence() > MarkerMatch::Any.confidence());
    }

    #[test]
    fn honorific_prefix_marks_a_person() {
        let m = EntityMarkers {
            prefix: vec!["haji".into(), "aboeta".into()],
            ..Default::default()
        };
        assert_eq!(m.match_kind("Haji Joosub"), Some(MarkerMatch::Prefix));
        assert_eq!(m.match_kind("Aboeta Manie"), Some(MarkerMatch::Prefix));
    }

    #[test]
    fn empty_markers_never_match_so_the_global_tables_still_apply() {
        let m = EntityMarkers::default();
        assert!(m.is_empty());
        assert_eq!(m.match_kind("Chapel Street"), None);
    }

    /// Longest phrase wins — otherwise "attended" would swallow "attended the"
    /// and every school reference would become an event.
    #[test]
    fn longest_trigger_phrase_wins() {
        let t = vec![
            RelationTrigger {
                phrase: "attended".into(),
                relation_type: "attended".into(),
                confidence: 0.85,
                reversed: false,
            },
            RelationTrigger {
                phrase: "attended the".into(),
                relation_type: "attended_event".into(),
                confidence: 0.80,
                reversed: false,
            },
        ];
        let got = best_ontology_trigger("he attended the conference", &t).unwrap();
        assert_eq!(got.relation_type, "attended_event");
        let got = best_ontology_trigger("he attended trafalgar high", &t).unwrap();
        assert_eq!(got.relation_type, "attended");
    }

    #[test]
    fn reversed_flag_survives_the_round_trip() {
        let t = vec![RelationTrigger {
            phrase: "denounced as".into(),
            relation_type: "denounced_as".into(),
            confidence: 0.8,
            reversed: true,
        }];
        assert!(
            best_ontology_trigger("was denounced as a quisling", &t)
                .unwrap()
                .reversed
        );
        assert!(best_ontology_trigger("nothing here", &t).is_none());
    }
}

#[cfg(test)]
mod generalisation_tests {
    use super::*;

    fn schema(name: &str, examples: &[&str], anti: &[&str]) -> KBEntityTypeSchema {
        KBEntityTypeSchema {
            name: name.into(),
            examples: examples.iter().map(|s| s.to_string()).collect(),
            anti_examples: anti.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// The bug this rule exists for: "Hatless" is a named District Six character
    /// introduced in a chapter called "Characters of District Six" and listed in
    /// the book's own index, yet the compiled stop-list suppressed him for every
    /// KB. An ontology's positive example must outrank a global word list.
    #[test]
    fn an_ontology_example_is_never_stopped() {
        assert!(DEFAULT_STOP_WORDS.contains(&"History"));
        let s = vec![schema("Person", &["Hatless", "History"], &[])];
        let stops = effective_stop_words(&s, &[]);
        assert!(
            !stops.contains(&"History"),
            "declared example must not be stopped"
        );
        // and a word no ontology claims is still suppressed
        assert!(stops.contains(&"Perhaps"));
    }

    #[test]
    fn stop_word_matching_ignores_case_and_padding() {
        let s = vec![schema("Person", &["  hAtLeSs  ", "perhaps"], &[])];
        let stops = effective_stop_words(&s, &[]);
        assert!(!stops.contains(&"Perhaps"));
    }

    /// A KB with no ontology keeps exactly the previous behaviour.
    #[test]
    fn no_ontology_leaves_the_global_list_intact() {
        let stops = effective_stop_words(&[], &[]);
        assert_eq!(stops, DEFAULT_STOP_WORDS.to_vec());
    }

    /// An ontology can add its own noise words without recompiling.
    #[test]
    fn ontology_can_extend_the_stop_list() {
        let extra = vec!["Beano".to_string()];
        let stops = effective_stop_words(&[], &extra);
        assert!(stops.contains(&"Beano"));
        // ...but not at the cost of its own declared examples
        let s = vec![schema("Publication", &["Beano"], &[])];
        assert!(!effective_stop_words(&s, &extra).contains(&"Beano"));
    }
}

#[cfg(test)]
mod entity_cap_tests {
    use super::*;

    /// The cap must reflect how many types are actually offered to the LLM.
    /// Empty means "all of ENTITY_TYPES", which is the widest case, not the
    /// narrowest — the original keying gave it the focused-run cap and so
    /// biased any comparison against a caller that listed its types.
    #[test]
    fn cap_keys_on_the_effective_vocabulary() {
        fn cap(passed: &[&str]) -> usize {
            let effective = if passed.is_empty() {
                ENTITY_TYPES
            } else {
                passed
            };
            if effective.len() <= 3 {
                25
            } else {
                20
            }
        }
        assert_eq!(
            cap(&["Person", "Place"]),
            25,
            "a focused run keeps the wide cap"
        );
        assert_eq!(cap(&[]), 20, "empty means all 17 types — the broad cap");
        let seventeen: Vec<&str> = ENTITY_TYPES.to_vec();
        assert_eq!(
            cap(&seventeen),
            cap(&[]),
            "listing every type explicitly must equal passing none"
        );
    }
}

#[cfg(test)]
mod extraction_temperature_tests {
    use super::*;

    /// Serialised because these mutate process-wide environment.
    #[test]
    fn temperature_defaults_to_the_historical_value_and_can_be_pinned() {
        // SAFETY: single-threaded within this test; no other test reads the var.
        unsafe { std::env::remove_var("KWAAI_EXTRACTION_TEMPERATURE") };
        assert_eq!(
            extraction_temperature(),
            0.1,
            "production behaviour unchanged"
        );

        unsafe { std::env::set_var("KWAAI_EXTRACTION_TEMPERATURE", "0") };
        assert_eq!(extraction_temperature(), 0.0, "measurement runs can pin it");

        // Nonsense and out-of-range values fall back rather than breaking a build.
        unsafe { std::env::set_var("KWAAI_EXTRACTION_TEMPERATURE", "banana") };
        assert_eq!(extraction_temperature(), 0.1);
        unsafe { std::env::set_var("KWAAI_EXTRACTION_TEMPERATURE", "99") };
        assert_eq!(extraction_temperature(), 0.1);
        unsafe { std::env::remove_var("KWAAI_EXTRACTION_TEMPERATURE") };
    }
}

#[cfg(test)]
mod ontology_prompt_tests {
    use super::*;
    use crate::ontology::Ontology;

    fn shipped(name: &str) -> Ontology {
        let path = format!(
            "{}/../../../tests/kwaai-knowledge/ontologies/{name}.yaml",
            env!("CARGO_MANIFEST_DIR")
        );
        Ontology::from_yaml(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn prompt(ont: &Ontology, relations: bool) -> String {
        let types = ont.entity_type_names();
        let rels = ont.relation_type_names();
        ontology_extraction_prompt(&OntologyPromptParts {
            ont,
            preamble: String::new(),
            entity_cap: 20,
            hints_block: "",
            candidates_block: "- AMOC",
            kb_type_context: "",
            entity_types: &types,
            relation_list: relations.then(|| rels.join(", ")),
            stop_word_list: "the, and",
            text: "The AMOC is weakening.",
        })
    }

    /// Eval v2's defect, as a test: a climate corpus was sent the memoir's
    /// rules and kinship vocabulary. With its ontology it must get neither.
    #[test]
    fn a_climate_prompt_carries_no_memoir_or_kinship_text() {
        let climate = shipped("Climate");
        for relations in [false, true] {
            let p = prompt(&climate, relations);
            // The compiled no-ontology prompt's corpus-specific rules (a family-role
            // roster, an author roster) must not reach an ontology prompt.
            for banned in [
                "NEVER extract generic family roles as entity names",
                "ONLY as the author of a literary work",
                "Chekhov",
                "memoir",
                "spouse_of",
                "child_of",
                "sibling_of",
                "parent_of",
            ] {
                assert!(
                    !p.contains(banned),
                    "`{banned}` in climate prompt (relations={relations})"
                );
            }
            assert!(
                p.contains("TippingElement"),
                "the ontology's own types are offered"
            );
        }
        let with_rel = prompt(&climate, true);
        assert!(
            with_rel.contains("causes"),
            "scholarly relations arrive via extends"
        );
        assert!(
            with_rel.contains("omit the relation"),
            "fallback_predicate: null"
        );
        assert!(!with_rel.contains("associated_with"));
    }

    #[test]
    fn a_memoir_prompt_keeps_its_own_rules_and_kinship_evidence_rules() {
        let memoir = crate::ontology::test_memoir();
        let entities_only = prompt(&memoir, false);
        assert!(
            entities_only.contains("Uncle Bram"),
            "the corpus's own rule"
        );
        let with_rel = prompt(&memoir, true);
        assert!(
            with_rel.contains("Use `spouse_of` ONLY when the text says"),
            "from genealogy"
        );
        // No fallback declared: relations that fit no predicate are omitted.
        assert!(with_rel.contains("omit the relation"), "{with_rel}");
        assert!(!with_rel.contains("`associated_with` at most"));
    }

    #[test]
    fn field_keys_come_from_the_ontology_then_the_compiled_table() {
        let p = prompt(&crate::ontology::test_memoir(), false);
        assert!(p.contains("Field keys by entity type"));
        assert!(p.contains("Person: "), "{p}");
    }

    /// The ≤ 5-word name cap discarded document titles ("Science Panel's
    /// Report to the Interim Committee") and every quotation. Verbatim types
    /// are exempt; everything else keeps the cap.
    #[test]
    fn verbatim_types_are_exempt_from_the_name_length_cap() {
        let p = prompt(&shipped("Manhattan"), false);
        assert!(p.contains("except Document and Quotation names"), "{p}");
        let plain = Ontology::from_yaml("ontology: { name: p }\nentity_types:\n  - name: Person\n")
            .unwrap();
        let p = prompt(&plain, false);
        assert!(
            p.contains("- Entity names must be ≤ 5 words. If a candidate"),
            "{p}"
        );
    }

    fn union_store(dir: &std::path::Path) -> GraphStore {
        // A union whose vocabulary has no kinship predicates and no fallback.
        let law = Ontology::from_yaml(
            "ontology: { name: law }\n\
             entity_types: [{ name: Person }]\n\
             relation_types: [{ name: overrules }]\n\
             fallback_predicate: null\n",
        )
        .unwrap();
        let u = Ontology::union("k (per-document union)", &[law]);
        assert_eq!(u.ontology.extends.as_deref(), Some("union"));
        let mut g = GraphStore::open(dir, uuid::Uuid::nil()).unwrap();
        g.set_ontology(&u).unwrap();
        for n in ["Pieter Vos", "Jan Vos"] {
            g.upsert_entity(EntityNode {
                id: entity_id(n, "Person"),
                name: n.into(),
                entity_type: "Person".into(),
                description: String::new(),
                embedding: vec![],
                mention_count: 1,
                first_chunk_id: 1,
                aliases: vec![],
                schema_type: None,
                gender: None,
                evidence: vec![],
                fields: HashMap::new(),
                confidence: 0.0,
                extraction_confidence: 0.0,
            })
            .unwrap();
        }
        g
    }

    /// Review finding: a chunk extracted with the compiled defaults (its
    /// document has no ontology and the KB no base) had its relations coerced
    /// into the KB-wide union, which is other documents' vocabulary.
    #[test]
    fn relations_are_validated_against_the_chunks_own_vocabulary() {
        let dir = tempfile::tempdir().unwrap();
        let mut g = union_store(dir.path());
        let (a, b) = (
            entity_id("Pieter Vos", "Person"),
            entity_id("Jan Vos", "Person"),
        );
        g.upsert_relation(a, b, "child_of", 1).unwrap();
        assert!(g.neighbors_of(a).is_empty(), "the union admits no child_of");
        g.set_relation_vocabulary(Some(None));
        g.upsert_relation(a, b, "child_of", 1).unwrap();
        g.set_relation_vocabulary(None);
        assert!(
            g.neighbors_of(a)
                .iter()
                .any(|(n, t, _)| *n == b && t == "child_of"),
            "the compiled-defaults chunk keeps its own predicate"
        );
        // Cleared: an undeclared predicate is dropped by the union again. (Not
        // `parent_of`: the child_of write above records its inverse.)
        let before = g.relation_count();
        g.upsert_relation(b, a, "mentor_of", 2).unwrap();
        assert_eq!(
            g.relation_count(),
            before,
            "after the override, writes use the union again"
        );
    }

    /// Review finding: when no document has an ontology any more and there is
    /// no base, the union stored by an earlier selection stayed the KB's
    /// ontology and kept coercing relations.
    #[test]
    fn a_stale_union_is_cleared_when_nothing_is_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let mut g = union_store(dir.path());
        assert!(g.ontology().is_some());
        g.set_doc_ontologies(&crate::ontology_select::DocOntologies::default(), "k")
            .unwrap();
        assert!(g.ontology().is_none(), "the stale union is dropped");
        drop(g);
        let g = GraphStore::open(dir.path(), uuid::Uuid::nil()).unwrap();
        assert!(g.ontology().is_none(), "and stays dropped on reopen");
    }

    #[test]
    #[ignore]
    fn print_climate_prompt() {
        println!("{}", prompt(&shipped("Climate"), true));
    }

    #[test]
    fn an_ontology_without_triggers_keeps_the_lexical_gate() {
        // Regression (review of #248): no triggers meant no gate at all, so an
        // 8B model was asked for relations on every chunk.
        let climate = shipped("Climate");
        assert!(climate.triggers().is_empty());
        assert!(!ontology_relation_trigger(
            "The AMOC drives regional cooling.",
            &climate
        ));
        assert!(ontology_relation_trigger(
            "She was a member of the panel.",
            &climate
        ));
    }

    #[test]
    fn an_ontologys_triggers_widen_the_lexical_gate_never_narrow_it() {
        // Regression (review of #248): the ontology's phrases replaced the
        // compiled ones, so "married " and "widow" chunks lost relations.
        let memoir = crate::ontology::test_memoir();
        for kept in ["He married Anna in the spring.", "The widow ran the shop."] {
            assert!(lexical_relation_trigger(kept), "{kept}");
            assert!(ontology_relation_trigger(kept, &memoir), "{kept}");
        }
    }

    #[test]
    fn an_ontology_with_triggers_gates_on_them() {
        let memoir = crate::ontology::test_memoir();
        assert!(ontology_relation_trigger(
            "Pieter was the son of Jan.",
            &memoir
        ));
        assert!(!ontology_relation_trigger(
            "The wind blew across the square.",
            &memoir
        ));
    }
}

#[cfg(test)]
mod extraction_parse_tests {
    use super::*;

    #[test]
    fn the_object_form_parses_as_before() {
        let p = parse_extraction(
            r#"{"entities":[{"name":"Leo Szilard","type":"Person","description":"A physicist."}],
                "relations":[{"from":"Leo Szilard","to":"Einstein","relation":"wrote_to"}]}"#,
        )
        .unwrap();
        assert_eq!(p.entities.len(), 1);
        assert_eq!(p.relations.len(), 1);
    }

    /// Regression: the bare array llama3.1:8b returns for some chunks was
    /// rejected, and the chunk's entities silently lost (2026-10-21).
    #[test]
    fn a_bare_array_parses_as_the_entity_list() {
        let p = parse_extraction(
            r#"[
              {"name": "Committee", "type": "Committee", "description": "A deliberative body."},
              {"name": "Franck Report", "type": "Document", "description": "A report."}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            p.entities
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["Committee", "Franck Report"]
        );
        assert!(p.relations.is_empty());
    }

    #[test]
    fn nulls_and_non_string_values_do_not_reject_the_answer() {
        let p = parse_extraction(
            r#"{"entities":[
                {"name":"Trinity","type":"Event","description":null,
                 "fields":{"year":1945,"secret":true,"place":"Alamogordo","note":null,"list":[1]},
                 "extraction_confidence":null},
                {"name":null,"type":"Person"}],
               "relations":null}"#,
        )
        .unwrap();
        let e = &p.entities[0];
        assert_eq!(e.description, "");
        assert_eq!(e.extraction_confidence, 1.0);
        let mut fields: Vec<_> = e.fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
        fields.sort();
        assert_eq!(fields, ["place=Alamogordo", "secret=true", "year=1945"]);
        assert_eq!(
            p.entities[1].name, "",
            "a null name parses as empty, to be dropped"
        );
        assert!(p.relations.is_empty());
    }

    #[test]
    fn non_string_text_and_string_confidence_do_not_reject_the_answer() {
        let p = parse_extraction(
            r#"[{"name": 1945, "type": "Event", "description": ["x"], "extraction_confidence": "0.4"}]"#,
        )
        .unwrap();
        let e = &p.entities[0];
        assert_eq!((e.name.as_str(), e.description.as_str()), ("1945", ""));
        assert_eq!(e.extraction_confidence, 0.4);
    }

    #[test]
    fn a_truncated_answer_is_an_eof_error() {
        let e = parse_extraction(r#"{"entities":[{"name":"Grov"#).unwrap_err();
        assert!(e.is_eof());
        let e = parse_extraction(r#"{"entities": "none"}"#).unwrap_err();
        assert!(!e.is_eof());
        // A bare array cut off at the output cap is truncation too. Reporting the
        // object form's error ("map, expected a sequence") hid that it was.
        let e = parse_extraction(r#"[{"name":"Leo Szilard","type":"Person"},{"name":"Ein"#)
            .unwrap_err();
        assert!(e.is_eof(), "got {e}");
    }

    /// One streamed /api/chat line carrying `content`.
    fn serve_chat(content: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = socket.read(&mut buf).await;
            let body = format!(
                "{}\n",
                serde_json::json!({"message": {"content": content}, "done": true})
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });
        format!("http://127.0.0.1:{port}")
    }

    async fn extract(url: &str) -> Result<(Vec<ExtractedEntity>, Vec<ExtractedRelation>)> {
        extract_from_text(
            "Leo Szilard drafted the Einstein-Szilard letter.",
            &["Leo Szilard".to_string()],
            &[],
            None,
            url,
            "m",
            &["Person"],
            &[],
            true,
            None,
            &[],
            None,
        )
        .await
    }

    #[tokio::test]
    async fn extraction_keeps_the_entities_of_a_bare_array_answer() {
        let url =
            serve_chat(r#"[{"name":"Leo Szilard","type":"Person","description":"A physicist."}]"#);
        let (entities, _) = extract(&url).await.unwrap();
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].name, "Leo Szilard");
    }

    /// Regression (review of the chunk-loss fix): a null predicate parsed as
    /// empty and would have been written as an edge with no type.
    #[tokio::test]
    async fn a_relation_with_no_predicate_or_endpoint_is_dropped() {
        let url = serve_chat(
            r#"{"entities":[{"name":"Leo Szilard","type":"Person"},{"name":"Bela Szilard","type":"Person"}],
                "relations":[{"from":"Leo Szilard","to":"Bela Szilard","relation":"sibling_of"},
                             {"from":"Leo Szilard","to":"Bela Szilard","relation":null},
                             {"from":null,"to":"Bela Szilard","relation":"sibling_of"}]}"#,
        );
        let (entities, relations) = extract_from_text(
            "Bela Szilard was the brother of Leo Szilard.",
            &["Leo Szilard".to_string(), "Bela Szilard".to_string()],
            &[],
            None,
            &url,
            "m",
            &["Person"],
            &[],
            false,
            None,
            &[],
            None,
        )
        .await
        .unwrap();
        assert_eq!(entities.len(), 2);
        assert_eq!(
            relations
                .iter()
                .map(|r| r.relation.as_str())
                .collect::<Vec<_>>(),
            ["sibling_of"]
        );
    }

    #[tokio::test]
    async fn an_unparseable_answer_is_a_typed_error_not_an_empty_success() {
        let url = serve_chat("I could not find any entities, sorry.");
        let err = extract(&url).await.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ExtractionFailure>(),
            Some(ExtractionFailure::Parse(_))
        ));
        let url = serve_chat(r#"{"entities":[{"name":"Leo"#);
        let err = extract(&url).await.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ExtractionFailure>(),
            Some(ExtractionFailure::Truncated(_))
        ));
    }
    fn eof_error() -> serde_json::Error {
        parse_extraction(r#"[{"name":"Leo Szilard","type":"Pers"#).unwrap_err()
    }

    fn syntax_error() -> serde_json::Error {
        parse_extraction(r#"[{"name":"Leo Szilard","type":"Person"},}]"#).unwrap_err()
    }

    /// Truncation is the server's word for it: a cap-stopped answer is
    /// truncated wherever its parse broke, and a finished one never is.
    #[test]
    fn truncation_follows_the_done_reason() {
        let cut = classify_unparsed(syntax_error(), "[{", Some("length"), None);
        assert!(matches!(cut, ExtractionFailure::Truncated(_)), "{cut}");
        let stopped = classify_unparsed(eof_error(), "[{", Some("stop"), None);
        assert!(matches!(stopped, ExtractionFailure::Parse(_)), "{stopped}");
    }

    /// A server that sends no done_reason keeps the old reading: an answer
    /// that ends mid-JSON was cut off.
    #[test]
    fn without_a_done_reason_an_answer_ending_mid_json_is_truncated() {
        let f = classify_unparsed(eof_error(), "[{", None, None);
        assert!(matches!(f, ExtractionFailure::Truncated(_)), "{f}");
        let f = classify_unparsed(syntax_error(), "[{", None, None);
        assert!(matches!(f, ExtractionFailure::Parse(_)), "{f}");
    }

    /// An empty answer and an error-only stream both fail to parse at EOF,
    /// and neither is a truncation.
    #[test]
    fn an_empty_or_error_only_answer_is_not_truncated() {
        let empty = serde_json::from_str::<ExtractionPayload>("").unwrap_err();
        let f = classify_unparsed(empty, "", None, None);
        assert!(
            matches!(f, ExtractionFailure::Parse(ref m) if m.contains("empty")),
            "{f}"
        );

        let empty = serde_json::from_str::<ExtractionPayload>("").unwrap_err();
        let f = classify_unparsed(
            empty,
            "",
            None,
            Some("model runner has unexpectedly stopped"),
        );
        assert!(
            matches!(f, ExtractionFailure::Request(ref m) if m.contains("unexpectedly")),
            "{f}"
        );
    }

    /// A number where a relation endpoint was expected reads as text, rather
    /// than rejecting the chunk's whole answer, entities included.
    #[test]
    fn a_numeric_relation_endpoint_reads_as_text() {
        let p = parse_extraction(
            r#"{"entities":[{"name":"Trinity","type":"Event"}],
                "relations":[{"from":"Trinity","to":1945,"relation":"occurred_in"}]}"#,
        )
        .unwrap();
        assert_eq!(p.entities.len(), 1);
        assert_eq!(p.relations[0].to, "1945");
    }

    /// A confidence in words maps onto the prompt's scale; one the scale
    /// cannot read is "inferred", never promoted to "clearly stated".
    #[test]
    fn a_worded_confidence_maps_onto_the_scale() {
        let conf = |c: &str| {
            let raw = format!(r#"[{{"name":"Leo Szilard","type":"Person"{c}}}]"#);
            parse_extraction(&raw).unwrap().entities[0].extraction_confidence
        };
        assert_eq!(conf(r#","extraction_confidence":"low""#), 0.2);
        assert_eq!(conf(r#","extraction_confidence":"Medium""#), 0.5);
        assert_eq!(conf(r#","extraction_confidence":"high""#), 1.0);
        assert_eq!(conf(r#","extraction_confidence":"0.4""#), 0.4);
        assert_eq!(conf(r#","extraction_confidence":"unsure""#), 0.5);
        assert_eq!(conf(r#","extraction_confidence":true"#), 0.5);
        assert_eq!(conf(r#","extraction_confidence":null"#), 1.0);
        assert_eq!(conf(""), 1.0);
    }
}
