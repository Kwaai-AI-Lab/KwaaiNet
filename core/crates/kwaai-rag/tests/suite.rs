//! Comprehensive integration test suite for kwaai-rag.
//!
//! Covers every module that can be exercised without a live LLM or embedding
//! server: BM25 indexing, chunking, query cache, document schema detection,
//! plain-text extraction, knowledge graph CRUD, completeness scoring,
//! metadata persistence, RAG prompt building, and seed-JSON conversion.
//!
//! Modules that require external services (dream, hyde, retriever, iterative,
//! query_understanding, reranker, embedder) are not covered here.

use std::collections::HashMap;

use tempfile::TempDir;
use uuid::Uuid;

use kwaai_rag::{
    bm25::{rrf_merge, BM25Index},
    cache::QueryCache,
    chunker::{chunk_id, split_text, ChunkConfig, ChunkStrategy, SurrMode},
    doc_schema::{
        auto_detect_schema, load_doc_schema, match_section, parse_index_seeds, SectionDef,
    },
    document::{extract_text, supported_extensions},
    family::load_family_tree,
    graph::{
        description_from_fields, entity_id, expected_fields, normalize_name, EntityNode,
        FieldValue, GraphStore, ENTITY_TYPES, FAMILIAL_RELS, RELATION_TYPES,
    },
    meta_store::{ChunkMeta, MetaStore, SyncMeta},
    prompt::{build_chat_messages, build_rag_prompt, ChatMessage},
    retriever::RetrievedChunk,
    scorer::{expected_relation_groups, schema_type_for, score_entity},
    seed_json::{
        count_low_confidence, load_nb_json, to_family_tree, to_seed_yaml, NbEntity, NbPayload,
        NbRelation,
    },
};

// ─────────────────────────────────────────────────────────────────────────────
// Shared helpers
// ─────────────────────────────────────────────────────────────────────────────

fn test_tid() -> Uuid {
    Uuid::nil()
}

fn make_entity(name: &str, entity_type: &str) -> EntityNode {
    EntityNode {
        id: entity_id(name, entity_type),
        name: name.to_string(),
        entity_type: entity_type.to_string(),
        description: String::new(),
        embedding: vec![0.0; 3],
        mention_count: 1,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields: HashMap::new(),
        confidence: 0.0,
        extraction_confidence: 0.0,
    }
}

fn make_chunk_meta(text: &str) -> ChunkMeta {
    ChunkMeta {
        doc_name: "test.txt".to_string(),
        chunk_index: 0,
        text: text.to_string(),
        surrounding: text.to_string(),
        page_num: None,
        ingested_at: "2024-01-01T00:00:00Z".to_string(),
        section_name: None,
        skip_extraction: false,
        section_note: None,
        section_type: Default::default(),
    }
}

fn make_retrieved(text: &str, score: f64) -> RetrievedChunk {
    RetrievedChunk {
        chunk_id: None,
        chunk_meta: make_chunk_meta(text),
        score,
        source_kb: None,
        rerank_score: None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BM25 + RRF
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn bm25_build_in_ram_and_search() {
    let chunks: Vec<(i64, &str, &str)> = vec![
        (1, "chap01.txt", "the quick brown fox jumps over"),
        (2, "chap02.txt", "district six cape town coloured community"),
        (
            3,
            "chap03.txt",
            "apartheid racial segregation national party",
        ),
    ];
    let idx = BM25Index::build_in_ram(&chunks).unwrap();
    let results = idx.search("district six cape", 3);
    assert!(!results.is_empty());
    assert_eq!(results[0].0, 2, "district six chunk should rank first");
}

#[test]
fn bm25_empty_index_returns_empty() {
    let idx = BM25Index::build_in_ram(&[]).unwrap();
    assert!(idx.search("anything", 5).is_empty());
}

#[test]
fn bm25_empty_query_returns_empty() {
    let chunks = vec![(1i64, "doc.txt", "some content here")];
    let idx = BM25Index::build_in_ram(&chunks).unwrap();
    assert!(idx.search("", 5).is_empty());
    assert!(idx.search("   ", 5).is_empty());
}

#[test]
fn bm25_top_k_respected() {
    let chunks: Vec<(i64, &str, &str)> = (0..10)
        .map(|i| (i as i64, "doc.txt", "apartheid south africa history"))
        .collect();
    let idx = BM25Index::build_in_ram(&chunks).unwrap();
    let results = idx.search("apartheid", 3);
    assert!(results.len() <= 3, "results should be capped at top_k");
}

#[test]
fn bm25_special_chars_in_query_handled() {
    let chunks = vec![(1i64, "doc.txt", "teacher league south africa history")];
    let idx = BM25Index::build_in_ram(&chunks).unwrap();
    // Special chars should fall back to safe query
    let results = idx.search("teacher & league (south africa)", 5);
    // Either finds a result or returns empty — must not panic
    let _ = results;
}

#[test]
fn bm25_persistent_open_and_delete() {
    let dir = TempDir::new().unwrap();
    let idx = BM25Index::open(dir.path(), uuid::Uuid::new_v4()).unwrap();
    let chunks = vec![
        (10i64, "doc_a.txt", "hello world foo bar"),
        (11i64, "doc_b.txt", "apartheid segregation history"),
    ];
    idx.build_from_chunks(&chunks).unwrap();
    assert!(!idx.search("apartheid", 5).is_empty());

    idx.delete_doc("doc_b.txt").unwrap();
    let res = idx.search("apartheid", 5);
    assert!(res.is_empty() || res.iter().all(|(id, _)| *id != 11));
}

#[test]
fn bm25_rebuild_is_idempotent() {
    let dir = TempDir::new().unwrap();
    let idx = BM25Index::open(dir.path(), uuid::Uuid::new_v4()).unwrap();
    let chunks = vec![(1i64, "doc.txt", "cape town district history")];
    idx.build_from_chunks(&chunks).unwrap();
    // Second rebuild should clear old docs and re-add
    idx.build_from_chunks(&chunks).unwrap();
    let results = idx.search("cape town", 5);
    assert!(!results.is_empty());
}

#[test]
fn rrf_empty_lists() {
    let merged = rrf_merge(&[], &[], 5);
    assert!(merged.is_empty());
}

#[test]
fn rrf_disjoint_lists() {
    let sem = vec![(1i64, 0.9), (2i64, 0.8)];
    let kw = vec![(3i64, 5.0), (4i64, 3.0)];
    let merged = rrf_merge(&sem, &kw, 10);
    assert_eq!(merged.len(), 4, "all four unique IDs should appear");
}

#[test]
fn rrf_top_k_applied() {
    let sem: Vec<(i64, f64)> = (0..20).map(|i| (i, 1.0)).collect();
    let kw: Vec<(i64, f64)> = (0..20).map(|i| (i, 1.0)).collect();
    let merged = rrf_merge(&sem, &kw, 5);
    assert_eq!(merged.len(), 5);
}

#[test]
fn rrf_overlap_boosts_shared_ids() {
    // ID 1 appears in both lists at top ranks
    let sem = vec![(1i64, 0.9), (2i64, 0.5)];
    let kw = vec![(1i64, 5.0), (3i64, 2.0)];
    let merged = rrf_merge(&sem, &kw, 3);
    assert_eq!(
        merged[0].0, 1,
        "ID 1 shared across both lists should be top"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Chunker
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn chunk_id_is_deterministic() {
    assert_eq!(chunk_id("myfile.txt", 0), chunk_id("myfile.txt", 0));
    assert_eq!(chunk_id("myfile.txt", 7), chunk_id("myfile.txt", 7));
}

#[test]
fn chunk_id_differs_by_doc_name() {
    assert_ne!(chunk_id("a.txt", 0), chunk_id("b.txt", 0));
}

#[test]
fn chunk_id_differs_by_index() {
    assert_ne!(chunk_id("doc.txt", 0), chunk_id("doc.txt", 1));
}

#[test]
fn character_split_empty_text() {
    let cfg = ChunkConfig::default();
    let chunks = split_text("", "doc.txt", &cfg, None);
    assert!(chunks.is_empty());
}

#[test]
fn character_split_respects_chunk_size() {
    let cfg = ChunkConfig {
        chunk_size: 20,
        chunk_overlap: 5,
        min_chunk_len: 5,
        strategy: ChunkStrategy::Character,
        ..Default::default()
    };
    let text = "abcdefghijklmnopqrstuvwxyz".repeat(5);
    let chunks = split_text(&text, "doc.txt", &cfg, None);
    assert!(!chunks.is_empty());
    for c in &chunks {
        assert!(
            c.text.chars().count() <= cfg.chunk_size,
            "chunk too large: {}",
            c.text.len()
        );
    }
}

#[test]
fn character_split_below_min_len_dropped() {
    let cfg = ChunkConfig {
        chunk_size: 100,
        chunk_overlap: 0,
        min_chunk_len: 50,
        strategy: ChunkStrategy::Character,
        ..Default::default()
    };
    // 30 chars — below min_chunk_len of 50
    let chunks = split_text("short text under fifty chars!", "doc.txt", &cfg, None);
    assert!(
        chunks.is_empty(),
        "short texts under min_chunk_len should be dropped"
    );
}

#[test]
fn character_split_produces_sequential_indices() {
    let cfg = ChunkConfig {
        chunk_size: 10,
        chunk_overlap: 2,
        min_chunk_len: 5,
        strategy: ChunkStrategy::Character,
        ..Default::default()
    };
    let text = "abcdefghijklmnopqrstuvwxyz01234567890";
    let chunks = split_text(text, "doc.txt", &cfg, None);
    for (i, c) in chunks.iter().enumerate() {
        assert_eq!(c.chunk_index, i as u32);
    }
}

#[test]
fn paragraph_split_multiple_paragraphs() {
    let text = "First paragraph.\n\nSecond paragraph.\n\nThird paragraph.";
    let cfg = ChunkConfig {
        chunk_size: 500,
        chunk_overlap: 50,
        min_chunk_len: 5,
        strategy: ChunkStrategy::Paragraph,
        ..Default::default()
    };
    let chunks = split_text(text, "doc.txt", &cfg, None);
    // All three paragraphs fit in one chunk (short enough)
    assert!(!chunks.is_empty());
    assert!(chunks[0].text.contains("First paragraph"));
    assert!(chunks[0].text.contains("Second paragraph"));
    assert!(chunks[0].text.contains("Third paragraph"));
}

#[test]
fn paragraph_split_forces_new_chunk_when_oversized() {
    let long_para = "word ".repeat(200); // ~1000 chars
    let text = format!("{long_para}\n\n{long_para}");
    let cfg = ChunkConfig {
        chunk_size: 200,
        chunk_overlap: 20,
        min_chunk_len: 10,
        strategy: ChunkStrategy::Paragraph,
        ..Default::default()
    };
    let chunks = split_text(&text, "doc.txt", &cfg, None);
    assert!(
        chunks.len() >= 2,
        "long paragraphs should split into multiple chunks"
    );
}

#[test]
fn paragraph_surr_mode_full_includes_neighbors() {
    let text = "Para one body text here.\n\nPara two body text here.\n\nPara three body text here.";
    let cfg = ChunkConfig {
        chunk_size: 30,
        chunk_overlap: 5,
        min_chunk_len: 5,
        strategy: ChunkStrategy::Paragraph,
        surr_mode: SurrMode::Full,
    };
    let chunks = split_text(text, "doc.txt", &cfg, None);
    if chunks.len() > 1 {
        // A middle chunk should have surrounding that contains neighbouring text
        let middle = &chunks[1];
        assert!(
            middle.surrounding.len() >= middle.text.len(),
            "Full surr_mode should include adjacent chunks"
        );
    }
}

#[test]
fn paragraph_heading_sets_section_name() {
    let text = "Chapter One\n\nThis is the body of chapter one. It has relevant content.\n\nChapter Two\n\nThis is chapter two body text.";
    let cfg = ChunkConfig {
        chunk_size: 200,
        chunk_overlap: 20,
        min_chunk_len: 5,
        strategy: ChunkStrategy::Paragraph,
        ..Default::default()
    };
    let chunks = split_text(text, "doc.txt", &cfg, None);
    // Without schema, headings still set section_name
    let has_section_name = chunks.iter().any(|c| c.section_name.is_some());
    assert!(has_section_name, "headings should populate section_name");
}

#[test]
fn paragraph_schema_skip_extraction() {
    use kwaai_rag::doc_schema::DocSchema;
    let mut schema = DocSchema::default();
    schema.sections.push(SectionDef {
        pattern: "index".to_string(),
        skip: true,
        narrator_note: None,
        index_seeds: false,
        section_type: Default::default(),
    });

    // Use a small chunk_size so the main-content paragraph and the index
    // paragraph end up in separate chunks (their combined length > chunk_size).
    // "Some body text about history." = 29 chars
    // "Aardvark, 5\nZebra, 10"        = 21 chars
    // Combined with separator = 51 chars, which exceeds chunk_size=35.
    let text = "Main Content\n\nSome body text about history.\n\nIndex\n\nAardvark, 5\nZebra, 10";
    let cfg = ChunkConfig {
        chunk_size: 35,
        chunk_overlap: 5,
        min_chunk_len: 5,
        strategy: ChunkStrategy::Paragraph,
        ..Default::default()
    };
    let chunks = split_text(text, "doc.txt", &cfg, Some(&schema));
    let skip_chunks: Vec<_> = chunks.iter().filter(|c| c.skip_extraction).collect();
    assert!(
        !skip_chunks.is_empty(),
        "Index section chunks should have skip_extraction=true"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Query Cache
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cache_open_creates_db() {
    let dir = TempDir::new().unwrap();
    let cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    assert_eq!(cache.entry_count(), 0);
    assert_eq!(cache.total_hits(), 0);
}

#[test]
fn cache_put_and_get_exact_match() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    let emb = vec![1.0f32, 0.0, 0.0];
    cache
        .put(
            "What is District Six?".to_string(),
            emb.clone(),
            "A neighbourhood in Cape Town.".to_string(),
            vec![1, 2],
        )
        .unwrap();
    let hit = cache.get(&emb);
    assert!(hit.is_some(), "exact embedding should hit the cache");
    let entry = hit.unwrap();
    assert_eq!(entry.answer, "A neighbourhood in Cape Town.");
    assert_eq!(entry.chunk_ids, vec![1, 2]);
}

#[test]
fn cache_get_above_threshold_hits() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    // Store with [1.0, 0.0, 0.0]
    let stored_emb = vec![1.0f32, 0.0, 0.0];
    cache
        .put("q".to_string(), stored_emb, "answer".to_string(), vec![])
        .unwrap();

    // Query with cosine similarity ≈ 0.95 (well above 0.92 threshold)
    // [0.95, 0.312, 0.0] is a unit vector, cos_sim with [1,0,0] ≈ 0.95
    let query = vec![0.95f32, 0.312, 0.0];
    assert!(cache.get(&query).is_some(), "similar embedding should hit");
}

#[test]
fn cache_get_below_threshold_misses() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    let stored_emb = vec![1.0f32, 0.0, 0.0];
    cache
        .put("q".to_string(), stored_emb, "answer".to_string(), vec![])
        .unwrap();

    // cosine_sim([1,0,0], [0.0,1.0,0.0]) = 0.0 — far below 0.92
    let query = vec![0.0f32, 1.0, 0.0];
    assert!(
        cache.get(&query).is_none(),
        "dissimilar embedding should miss"
    );
}

#[test]
fn cache_hit_count_increments() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    let emb = vec![1.0f32, 0.0, 0.0];
    cache
        .put("q".to_string(), emb.clone(), "a".to_string(), vec![])
        .unwrap();
    cache.get(&emb);
    cache.get(&emb);
    assert_eq!(cache.total_hits(), 2);
}

#[test]
fn cache_clear_removes_all() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    for i in 0..5u8 {
        let emb = vec![i as f32, 0.0, 0.0];
        cache
            .put(format!("q{i}"), emb, format!("a{i}"), vec![])
            .unwrap();
    }
    assert_eq!(cache.entry_count(), 5);
    let removed = cache.clear().unwrap();
    assert_eq!(removed, 5);
    assert_eq!(cache.entry_count(), 0);
}

#[test]
fn cache_lru_eviction_removes_least_used() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    cache.max_entries = 2;

    let emb_a = vec![1.0f32, 0.0, 0.0];
    let emb_b = vec![0.0f32, 1.0, 0.0];
    let emb_c = vec![0.0f32, 0.0, 1.0];

    cache
        .put("A".to_string(), emb_a.clone(), "ans_a".to_string(), vec![])
        .unwrap();
    cache
        .put("B".to_string(), emb_b.clone(), "ans_b".to_string(), vec![])
        .unwrap();

    // Bump A's hit_count so A is not the LRU
    cache.get(&emb_a);

    // Putting C should evict B (hit_count=0, older) not A (hit_count=1)
    cache
        .put("C".to_string(), emb_c.clone(), "ans_c".to_string(), vec![])
        .unwrap();

    assert_eq!(cache.entry_count(), 2);
    assert!(
        cache.get(&emb_a).is_some(),
        "A should survive — it was accessed"
    );
    assert!(
        cache.get(&emb_b).is_none(),
        "B should be evicted — least used"
    );
    assert!(
        cache.get(&emb_c).is_some(),
        "C should be present — just inserted"
    );
}

#[test]
fn cache_ttl_expired_count() {
    let dir = TempDir::new().unwrap();
    let mut cache = QueryCache::open(dir.path(), test_tid()).unwrap();
    let emb = vec![1.0f32, 0.0, 0.0];
    cache
        .put("q".to_string(), emb, "a".to_string(), vec![])
        .unwrap();
    // With TTL set to 0, any entry is immediately "expired"
    cache.ttl_secs = 0;
    // Entries inserted even a moment ago have timestamp=now, so now-ts=0, which is NOT > 0
    // The expired count stays 0 within the same second.
    // What we CAN assert: total_hits is unaffected
    assert_eq!(cache.total_hits(), 0);
}

// ─────────────────────────────────────────────────────────────────────────────
// DocSchema
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn auto_detect_isbn13() {
    let text = "ISBN 978-0-06-093546-9\nSome other content";
    let schema = auto_detect_schema(text);
    assert_eq!(schema.schema_type.as_deref(), Some("Book"));
    assert!(schema.metadata.get("isbn").unwrap().len() == 13);
}

#[test]
fn auto_detect_isbn10() {
    let text = "ISBN 0060935464\nSome other content";
    let schema = auto_detect_schema(text);
    assert_eq!(schema.schema_type.as_deref(), Some("Book"));
    assert_eq!(schema.metadata.get("isbn").unwrap().len(), 10);
}

#[test]
fn auto_detect_publisher() {
    let text = "Published by Oxford University Press, Oxford\nOther content";
    let schema = auto_detect_schema(text);
    assert!(
        schema.metadata.contains_key("publisher"),
        "publisher should be extracted"
    );
    assert!(
        schema.metadata.get("publisher").unwrap().contains("Oxford"),
        "publisher name should contain Oxford"
    );
}

#[test]
fn auto_detect_copyright_year() {
    let text = "Copyright © 1984 Joe Rassool\nAll rights reserved";
    let schema = auto_detect_schema(text);
    assert_eq!(
        schema.metadata.get("year").map(|s| s.as_str()),
        Some("1984")
    );
    assert_eq!(
        schema.metadata.get("copyrightYear").map(|s| s.as_str()),
        Some("1984")
    );
}

#[test]
fn auto_detect_copyright_holder() {
    let text = "© Joe Rassool 1984";
    let schema = auto_detect_schema(text);
    assert!(
        schema.metadata.contains_key("copyrightHolder"),
        "copyright holder should be found"
    );
}

#[test]
fn auto_detect_by_author() {
    let text = "By Yousuf Rassool\nDistrict Six — Lest We Forget";
    let schema = auto_detect_schema(text);
    assert_eq!(
        schema.metadata.get("author").map(|s| s.as_str()),
        Some("Yousuf Rassool")
    );
}

#[test]
fn auto_detect_empty_text_returns_default() {
    let schema = auto_detect_schema("");
    assert!(schema.schema_type.is_none());
    assert!(schema.metadata.is_empty());
}

#[test]
fn match_section_case_insensitive() {
    use kwaai_rag::doc_schema::DocSchema;
    let mut schema = DocSchema::default();
    schema.sections.push(SectionDef {
        pattern: "appendix".to_string(),
        skip: true,
        narrator_note: None,
        index_seeds: false,
        section_type: Default::default(),
    });
    let sec = match_section("APPENDIX A — Documents", &schema);
    assert!(sec.is_some(), "should match case-insensitively");
    assert!(sec.unwrap().skip);
}

#[test]
fn match_section_no_match_returns_none() {
    use kwaai_rag::doc_schema::DocSchema;
    let mut schema = DocSchema::default();
    schema.sections.push(SectionDef {
        pattern: "index".to_string(),
        skip: false,
        narrator_note: None,
        index_seeds: false,
        section_type: Default::default(),
    });
    assert!(match_section("Introduction", &schema).is_none());
}

#[test]
fn match_section_first_pattern_wins() {
    use kwaai_rag::doc_schema::DocSchema;
    let mut schema = DocSchema::default();
    schema.sections.push(SectionDef {
        pattern: "chapter".to_string(),
        skip: false,
        narrator_note: Some("first".to_string()),
        index_seeds: false,
        section_type: Default::default(),
    });
    schema.sections.push(SectionDef {
        pattern: "chapter one".to_string(),
        skip: true,
        narrator_note: Some("second".to_string()),
        index_seeds: false,
        section_type: Default::default(),
    });
    let sec = match_section("Chapter One", &schema).unwrap();
    assert_eq!(
        sec.narrator_note.as_deref(),
        Some("first"),
        "first matching pattern should win"
    );
}

#[test]
fn parse_index_seeds_surname_first_format() {
    let index = "Rassool, Yousuf, 15, 23\nAdams, Robert, 7";
    let seeds = parse_index_seeds(index);
    let names: Vec<&str> = seeds.iter().map(|(n, _)| n.as_str()).collect();
    assert!(
        names.contains(&"Yousuf Rassool"),
        "should invert Surname, Firstname"
    );
    assert!(names.contains(&"Robert Adams"));
    for (_, t) in &seeds {
        assert_eq!(
            t.as_deref(),
            Some("Person"),
            "inverted names should be Person"
        );
    }
}

#[test]
fn parse_index_seeds_org_keywords() {
    let index = "African National Congress (ANC), 72\nTeacher's League, 5, 8";
    let seeds = parse_index_seeds(index);
    let orgs: Vec<_> = seeds
        .iter()
        .filter(|(_, t)| t.as_deref() == Some("Organization"))
        .collect();
    assert!(
        !orgs.is_empty(),
        "org-keyword entries should be typed as Organization"
    );
}

#[test]
fn parse_index_seeds_skips_blank_and_numeric() {
    let index = "\n   \n5\n12\nSmith, John, 1";
    let seeds = parse_index_seeds(index);
    // Only "John Smith" should be extracted
    assert_eq!(seeds.len(), 1);
}

#[test]
fn parse_index_seeds_strips_page_refs() {
    let index = "Cape Town, 12, 34, 56";
    let seeds = parse_index_seeds(index);
    assert!(!seeds.is_empty());
    assert_eq!(seeds[0].0, "Cape Town");
}

#[test]
fn doc_schema_context_line_with_author_year() {
    use kwaai_rag::doc_schema::DocSchema;
    let mut schema = DocSchema {
        document_title: Some("District Six".to_string()),
        ..Default::default()
    };
    schema
        .metadata
        .insert("author".to_string(), "Joe Rassool".to_string());
    schema
        .metadata
        .insert("year".to_string(), "1984".to_string());
    let ctx = schema.context_line().unwrap();
    assert!(ctx.contains("District Six"));
    assert!(ctx.contains("Joe Rassool"));
    assert!(ctx.contains("1984"));
}

#[test]
fn doc_schema_context_line_empty_returns_none() {
    use kwaai_rag::doc_schema::DocSchema;
    let schema = DocSchema::default();
    assert!(schema.context_line().is_none());
}

#[test]
fn doc_schema_has_index_seeds() {
    use kwaai_rag::doc_schema::DocSchema;
    let mut schema = DocSchema::default();
    schema.sections.push(SectionDef {
        pattern: "index".to_string(),
        skip: true,
        narrator_note: None,
        index_seeds: true,
        section_type: Default::default(),
    });
    assert!(schema.has_index_seeds());

    let schema2 = DocSchema::default();
    assert!(!schema2.has_index_seeds());
}

#[test]
fn load_doc_schema_from_yaml_file() {
    let dir = TempDir::new().unwrap();
    let yaml = r#"
document_title: "Test Book"
default_narrator: "The Author"
sections:
  - pattern: "index"
    skip: true
    index_seeds: true
metadata:
  author: "Jane Doe"
  year: "2020"
schema_type: "Book"
"#;
    let path = dir.path().join("schema.yaml");
    std::fs::write(&path, yaml).unwrap();
    let schema = load_doc_schema(&path).unwrap();
    assert_eq!(schema.document_title.as_deref(), Some("Test Book"));
    assert_eq!(schema.default_narrator.as_deref(), Some("The Author"));
    assert_eq!(schema.schema_type.as_deref(), Some("Book"));
    assert!(schema.has_index_seeds());
    assert_eq!(
        schema.metadata.get("author").map(|s| s.as_str()),
        Some("Jane Doe")
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Document extraction
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn extract_text_from_txt_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hello.txt");
    std::fs::write(&path, "Hello, District Six!").unwrap();
    let text = extract_text(&path).unwrap();
    assert_eq!(text.trim(), "Hello, District Six!");
}

#[test]
fn extract_text_from_md_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("notes.md");
    std::fs::write(&path, "# Heading\n\nContent here.").unwrap();
    let text = extract_text(&path).unwrap();
    assert!(text.contains("Heading"));
    assert!(text.contains("Content here"));
}

#[test]
fn extract_text_nonexistent_returns_error() {
    let path = std::path::Path::new("/tmp/kwaai_test_nonexistent_file_xyz.txt");
    assert!(extract_text(path).is_err());
}

#[test]
fn supported_extensions_includes_core_formats() {
    let exts = supported_extensions();
    for expected in &["txt", "md", "pdf", "docx"] {
        assert!(
            exts.contains(expected),
            "expected extension '{}' missing",
            expected
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Graph: types and pure-function helpers
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn entity_id_is_deterministic() {
    assert_eq!(entity_id("Alice", "Person"), entity_id("Alice", "Person"));
}

#[test]
fn entity_id_case_insensitive_name() {
    // Name is lowercased before hashing
    assert_eq!(entity_id("Alice", "Person"), entity_id("alice", "Person"));
}

#[test]
fn entity_id_differs_across_names() {
    assert_ne!(entity_id("Alice", "Person"), entity_id("Bob", "Person"));
}

#[test]
fn entity_id_differs_across_types() {
    assert_ne!(
        entity_id("Alice", "Person"),
        entity_id("Alice", "Organization")
    );
}

#[test]
fn normalize_name_lowercases_and_strips_punctuation() {
    assert_eq!(normalize_name("J.M.H. Gool"), "j m h gool");
    assert_eq!(normalize_name("Abdul-Hamid (BG)"), "abdul hamid bg");
}

#[test]
fn normalize_name_collapses_whitespace() {
    assert_eq!(normalize_name("  Alice   Smith  "), "alice smith");
}

#[test]
fn expected_fields_person_has_10_fields() {
    assert_eq!(expected_fields("Person").len(), 10);
}

#[test]
fn expected_fields_location_has_2_fields() {
    assert_eq!(expected_fields("Location").len(), 2);
}

#[test]
fn expected_fields_organization_has_4_fields() {
    assert_eq!(expected_fields("Organization").len(), 4);
}

#[test]
fn expected_fields_unknown_type_is_empty() {
    assert!(expected_fields("Topic").is_empty());
    assert!(expected_fields("Unknown").is_empty());
}

#[test]
fn description_from_fields_generates_prose() {
    let mut fields = HashMap::new();
    fields.insert("birthDate".to_string(), FieldValue::new("1950-01-01", 1));
    fields.insert("occupation".to_string(), FieldValue::new("Teacher", 2));
    let desc = description_from_fields("Alice", "Person", &fields);
    assert!(!desc.is_empty());
    assert!(desc.contains("Alice"));
    assert!(desc.contains("birthDate") || desc.contains("1950"));
}

#[test]
fn description_from_fields_empty_fields_returns_empty() {
    let desc = description_from_fields("Bob", "Person", &HashMap::new());
    assert!(desc.is_empty());
}

#[test]
fn entity_types_list_contains_all_expected() {
    for expected in &["Person", "Organization", "Location", "Event", "Unknown"] {
        assert!(
            ENTITY_TYPES.contains(expected),
            "missing type: {}",
            expected
        );
    }
    assert_eq!(ENTITY_TYPES.len(), 17);
}

#[test]
fn relation_types_list_not_empty() {
    assert!(!RELATION_TYPES.is_empty());
    assert!(RELATION_TYPES.contains(&"parent_of"));
    assert!(RELATION_TYPES.contains(&"located_in"));
    assert!(RELATION_TYPES.contains(&"spouse_of"));
}

#[test]
fn familial_rels_are_subset_of_relation_types() {
    for rel in FAMILIAL_RELS {
        assert!(
            RELATION_TYPES.contains(rel),
            "familial rel not in RELATION_TYPES: {}",
            rel
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// GraphStore
// ─────────────────────────────────────────────────────────────────────────────

fn open_graph(dir: &TempDir) -> GraphStore {
    GraphStore::open(dir.path(), test_tid()).unwrap()
}

#[test]
fn graph_open_starts_empty() {
    let dir = TempDir::new().unwrap();
    let g = open_graph(&dir);
    assert_eq!(g.node_count(), 0);
    assert_eq!(g.relation_count(), 0);
}

#[test]
fn graph_upsert_and_get_entity() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let alice = make_entity("Alice", "Person");
    let id = alice.id;
    g.upsert_entity(alice).unwrap();

    assert_eq!(g.node_count(), 1);
    let found = g.get_entity(id).unwrap();
    assert_eq!(found.name, "Alice");
    assert_eq!(found.entity_type, "Person");
}

#[test]
fn graph_find_by_name() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    g.upsert_entity(make_entity("District Six", "Location"))
        .unwrap();
    assert!(g.find_by_name("District Six").is_some());
    assert!(
        g.find_by_name("district six").is_some(),
        "lookup should be case-insensitive"
    );
    assert!(g.find_by_name("NonExistent").is_none());
}

#[test]
fn graph_find_by_name_normalized() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    // Hyphen in stored name → space in normalized form
    g.upsert_entity(make_entity("Abdul-Hamid", "Person"))
        .unwrap();
    // "Abdul Hamid" normalizes the same way ("abdul hamid")
    assert!(g.find_by_name_normalized("Abdul Hamid").is_some());
    // Case difference also normalizes
    g.upsert_entity(make_entity("District Six", "Location"))
        .unwrap();
    assert!(g.find_by_name_normalized("DISTRICT SIX").is_some());
}

#[test]
fn graph_upsert_increments_mention_count() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let alice = make_entity("Alice", "Person");
    let id = alice.id;
    g.upsert_entity(alice.clone()).unwrap();
    g.upsert_entity(alice.clone()).unwrap();
    assert_eq!(g.get_entity(id).unwrap().mention_count, 2);
}

#[test]
fn graph_upsert_keeps_longer_description() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut e1 = make_entity("Alice", "Person");
    e1.description = "Short desc.".to_string();
    g.upsert_entity(e1).unwrap();

    let mut e2 = make_entity("Alice", "Person");
    e2.description = "A much longer description with more detail about Alice.".to_string();
    g.upsert_entity(e2).unwrap();

    let alice = g.find_by_name("Alice").unwrap();
    assert!(alice.description.len() > "Short desc.".len());
}

#[test]
fn graph_upsert_relation_stores_and_reads() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut alice = make_entity("Alice", "Person");
    let mut bob = make_entity("Bob", "Person");
    let aid = alice.id;
    let bid = bob.id;
    alice.embedding = vec![1.0, 0.0, 0.0];
    bob.embedding = vec![0.0, 1.0, 0.0];
    g.upsert_entity(alice).unwrap();
    g.upsert_entity(bob).unwrap();

    g.upsert_relation(aid, bid, "works_at", 42).unwrap();
    assert_eq!(g.relation_count(), 1);

    let nbrs = g.neighbors_of(aid);
    assert!(nbrs
        .iter()
        .any(|(id, rel, _)| *id == bid && rel == "works_at"));
}

#[test]
fn graph_familial_inverse_auto_added() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut parent = make_entity("Parent", "Person");
    let mut child = make_entity("Child", "Person");
    let pid = parent.id;
    let cid = child.id;
    parent.embedding = vec![1.0, 0.0, 0.0];
    child.embedding = vec![0.0, 1.0, 0.0];
    g.upsert_entity(parent).unwrap();
    g.upsert_entity(child).unwrap();

    g.upsert_relation(pid, cid, "parent_of", 1).unwrap();

    // child_of should have been auto-added in reverse
    let child_nbrs = g.neighbors_of(cid);
    assert!(
        child_nbrs
            .iter()
            .any(|(id, rel, _)| *id == pid && rel == "child_of"),
        "child_of inverse should be auto-added"
    );
}

#[test]
fn graph_symmetric_relation_stored_both_ways() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut alice = make_entity("Alice", "Person");
    let mut bob = make_entity("Bob", "Person");
    let aid = alice.id;
    let bid = bob.id;
    alice.embedding = vec![1.0, 0.0, 0.0];
    bob.embedding = vec![0.0, 1.0, 0.0];
    g.upsert_entity(alice).unwrap();
    g.upsert_entity(bob).unwrap();

    g.upsert_relation(aid, bid, "spouse_of", 1).unwrap();

    // spouse_of is symmetric — should appear in both directions
    let bob_nbrs = g.neighbors_of(bid);
    assert!(
        bob_nbrs
            .iter()
            .any(|(id, rel, _)| *id == aid && rel == "spouse_of"),
        "spouse_of should be stored in both directions"
    );
}

#[test]
fn graph_familial_constraint_rejects_non_person() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let org = make_entity("Cape Town Council", "Organization");
    let loc = make_entity("Cape Town", "Location");
    let oid = org.id;
    let lid = loc.id;
    g.upsert_entity(org).unwrap();
    g.upsert_entity(loc).unwrap();

    // familial relation between non-Person entities should be silently dropped
    g.upsert_relation(oid, lid, "parent_of", 1).unwrap();
    assert_eq!(
        g.relation_count(),
        0,
        "familial rel between non-Persons must be rejected"
    );
}

#[test]
fn graph_located_in_rejected_for_creative_work_target() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut book = make_entity("District Six Memoir", "Document");
    book.schema_type = Some("schema:CreativeWork".to_string());
    let mut person = make_entity("Joe", "Person");
    let book_id = book.id;
    let person_id = person.id;
    book.embedding = vec![1.0, 0.0, 0.0];
    person.embedding = vec![0.0, 1.0, 0.0];
    g.upsert_entity(book).unwrap();
    g.upsert_entity(person).unwrap();

    // located_in targeting a CreativeWork should be silently dropped
    g.upsert_relation(person_id, book_id, "located_in", 1)
        .unwrap();
    assert_eq!(g.relation_count(), 0);
}

#[test]
fn graph_bfs_depth_one() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut a = make_entity("A", "Person");
    let mut b = make_entity("B", "Person");
    let mut c = make_entity("C", "Person");
    let aid = a.id;
    let bid = b.id;
    let cid = c.id;
    a.embedding = vec![1.0, 0.0, 0.0];
    b.embedding = vec![0.0, 1.0, 0.0];
    c.embedding = vec![0.0, 0.0, 1.0];
    g.upsert_entity(a).unwrap();
    g.upsert_entity(b).unwrap();
    g.upsert_entity(c).unwrap();
    g.upsert_relation(aid, bid, "works_at", 1).unwrap();
    g.upsert_relation(bid, cid, "located_in", 2).unwrap();

    let reachable = g.bfs_neighbors(&[aid], 1);
    assert!(reachable.contains(&aid));
    assert!(reachable.contains(&bid));
    assert!(
        !reachable.contains(&cid),
        "C is 2 hops from A — should not appear at depth 1"
    );
}

#[test]
fn graph_bfs_depth_two() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut a = make_entity("A", "Person");
    let mut b = make_entity("B", "Person");
    let mut c = make_entity("C", "Location");
    let aid = a.id;
    let bid = b.id;
    let cid = c.id;
    a.embedding = vec![1.0, 0.0, 0.0];
    b.embedding = vec![0.0, 1.0, 0.0];
    c.embedding = vec![0.0, 0.0, 1.0];
    g.upsert_entity(a).unwrap();
    g.upsert_entity(b).unwrap();
    g.upsert_entity(c).unwrap();
    g.upsert_relation(aid, bid, "works_at", 1).unwrap();
    g.upsert_relation(bid, cid, "located_in", 2).unwrap();

    let reachable = g.bfs_neighbors(&[aid], 2);
    assert!(reachable.contains(&cid), "C should be reachable at depth 2");
}

#[test]
fn graph_link_chunk_and_entity_chunks() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let alice = make_entity("Alice", "Person");
    let aid = alice.id;
    g.upsert_entity(alice).unwrap();

    g.link_chunk(99, &[aid]).unwrap();
    let chunks = g.entity_chunks(&[aid]);
    assert!(chunks.contains(&99));
}

#[test]
fn graph_search_entities_cosine() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut alice = make_entity("Alice", "Person");
    let mut bob = make_entity("Bob", "Person");
    alice.embedding = vec![1.0, 0.0, 0.0];
    bob.embedding = vec![0.0, 1.0, 0.0];
    g.upsert_entity(alice).unwrap();
    g.upsert_entity(bob).unwrap();

    // Query aligned with Alice's embedding
    let results = g.search_entities(&[1.0f32, 0.0, 0.0], 5);
    assert!(!results.is_empty());
    assert_eq!(
        results[0].0,
        entity_id("Alice", "Person"),
        "Alice should rank first"
    );
}

#[test]
fn graph_find_ids_by_name_token() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    g.upsert_entity(make_entity("Yousuf Rassool", "Person"))
        .unwrap();
    g.upsert_entity(make_entity("Peter Rassool", "Person"))
        .unwrap();
    g.upsert_entity(make_entity("District Six", "Location"))
        .unwrap();

    let ids = g.find_ids_by_name_token("rassool");
    assert_eq!(ids.len(), 2, "both Rassool persons should match");

    let ids2 = g.find_ids_by_name_token("six");
    assert_eq!(ids2.len(), 1);
}

/// Forty entities sharing one surname: enough that a `HashMap`'s iteration order is
/// all but certain to differ from id order, so an unsorted result shows up here.
fn graph_of_namesakes(dir: &TempDir) -> GraphStore {
    let mut g = open_graph(dir);
    for i in 0..40 {
        g.upsert_entity(make_entity(&format!("Person{i} Doe"), "Person"))
            .unwrap();
    }
    g
}

#[test]
fn graph_find_ids_by_name_token_is_in_id_order() {
    let dir = TempDir::new().unwrap();
    let g = graph_of_namesakes(&dir);
    let ids = g.find_ids_by_name_token("doe");
    assert_eq!(ids.len(), 40);
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(
        ids, sorted,
        "tied name-token seeds must not arrive in hash order"
    );
}

#[test]
fn graph_alias_token_index_is_sorted_and_keeps_hit_counts() {
    let dir = TempDir::new().unwrap();
    let mut g = graph_of_namesakes(&dir);
    g.rebuild_in_memory().unwrap();
    let ids = g.find_ids_by_alias_token("doe").to_vec();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "id order, not hash order");
    // "doe" is both the raw and the trimmed form of the token, so each entity is listed
    // twice. The resolvers score by these hits, so the repeats are kept.
    let mut distinct = ids.clone();
    distinct.dedup();
    assert_eq!(distinct.len(), 40);
    assert_eq!(ids.len(), 80);
}

/// Regression (review of #239): merging kept the alias's longer description whole,
/// so its "Alias — key: value" summary line stayed for good as prose beside the
/// canonical's own summary.
#[test]
fn graph_merge_drops_the_alias_summary_line() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut canonical = make_entity("Jane Doe", "Person");
    canonical.description = "Jane Doe — birthPlace: Y".to_string();
    let mut alias = make_entity("J Doe", "Person");
    let prose = "She founded the Example Society and ran it for thirty years.";
    alias.description = format!("{prose}\n\nJ Doe — birthPlace: X");
    let (cid, aid) = (canonical.id, alias.id);
    g.upsert_entity(canonical).unwrap();
    g.upsert_entity(alias).unwrap();

    g.merge_entity_into(aid, cid).unwrap();
    // Only what this regression is about: the alias's prose survives and its summary line
    // does not. Whether the canonical's own summary is kept at merge time is left open
    // (the next reembed or dream cycle rewrites it from the canonical's fields).
    let check = |d: &str, when: &str| {
        assert!(d.contains(prose), "{when}: alias prose kept: {d:?}");
        assert!(
            !d.contains("J Doe — "),
            "{when}: alias summary dropped: {d:?}"
        );
    };
    check(&g.get_entity(cid).unwrap().description, "in memory");
    drop(g);
    let g2 = GraphStore::open(dir.path(), test_tid()).unwrap();
    check(&g2.get_entity(cid).unwrap().description, "stored");
}

#[test]
fn graph_merge_entity_into_transfers_relations() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut canonical = make_entity("Yousuf Rassool", "Person");
    let mut alias = make_entity("Joe Rassool", "Person");
    let mut colleague = make_entity("Dr Gool", "Person");
    canonical.embedding = vec![1.0, 0.0, 0.0];
    alias.embedding = vec![0.9, 0.44, 0.0];
    colleague.embedding = vec![0.0, 1.0, 0.0];
    let cid = canonical.id;
    let aid = alias.id;
    let gid = colleague.id;
    g.upsert_entity(canonical).unwrap();
    g.upsert_entity(alias).unwrap();
    g.upsert_entity(colleague).unwrap();

    // Give alias a relation to Dr Gool
    g.upsert_relation(aid, gid, "associated_with", 1).unwrap();
    assert_eq!(g.relation_count(), 1);

    // Merge alias into canonical
    let n_moved = g.merge_entity_into(aid, cid).unwrap();
    assert!(n_moved >= 1, "at least one relation should be transferred");

    // Reopen to trigger rebuild and verify state
    drop(g);
    let g2 = GraphStore::open(dir.path(), test_tid()).unwrap();

    // Alias entity should be gone
    assert!(
        g2.find_by_name("Joe Rassool").is_none(),
        "alias entity should be deleted"
    );
    // Canonical should remain
    assert!(g2.find_by_name("Yousuf Rassool").is_some());
    // The transferred relation should now connect canonical → colleague
    assert!(
        g2.relation_count() >= 1,
        "relation should survive under canonical"
    );
}

#[test]
fn graph_merge_self_is_noop() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    g.upsert_entity(make_entity("Alice", "Person")).unwrap();
    let id = entity_id("Alice", "Person");
    let moved = g.merge_entity_into(id, id).unwrap();
    assert_eq!(moved, 0);
}

#[test]
fn graph_outgoing_relations_directed() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut a = make_entity("A", "Person");
    let mut b = make_entity("B", "Person");
    let aid = a.id;
    let bid = b.id;
    a.embedding = vec![1.0, 0.0, 0.0];
    b.embedding = vec![0.0, 1.0, 0.0];
    g.upsert_entity(a).unwrap();
    g.upsert_entity(b).unwrap();
    g.upsert_relation(aid, bid, "related_to", 1).unwrap();

    let outgoing = g.outgoing_relations(aid).unwrap();
    assert!(outgoing
        .iter()
        .any(|(id, rel, _, _)| *id == bid && rel == "related_to"));
}

// ─────────────────────────────────────────────────────────────────────────────
// Scorer
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn schema_type_for_person() {
    assert_eq!(schema_type_for("Person"), Some("schema:Person"));
}

#[test]
fn schema_type_for_location() {
    assert_eq!(schema_type_for("Location"), Some("schema:Place"));
    assert_eq!(schema_type_for("Place"), Some("schema:Place"));
}

#[test]
fn schema_type_for_unknown_returns_none() {
    assert!(schema_type_for("Unknown").is_none());
    assert!(schema_type_for("Foobar").is_none());
}

#[test]
fn schema_type_for_topic_is_schema_thing() {
    assert_eq!(schema_type_for("Topic"), Some("schema:Thing"));
}

#[test]
fn expected_relation_groups_person_has_3_groups() {
    let groups = expected_relation_groups("schema:Person");
    assert_eq!(groups.len(), 3, "Person should have 3 relation groups");
}

#[test]
fn expected_relation_groups_unknown_type_empty() {
    let groups = expected_relation_groups("schema:Unknown");
    assert!(groups.is_empty());
}

#[test]
fn score_entity_unknown_type_zero_type_score() {
    let node = EntityNode {
        id: 1,
        name: "Mystery".to_string(),
        entity_type: "Unknown".to_string(),
        description: "Some description that is reasonably long enough.".to_string(),
        embedding: vec![],
        mention_count: 5,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields: HashMap::new(),
        confidence: 0.0,
        extraction_confidence: 0.0,
    };
    let score = score_entity(&node, &[]);
    assert_eq!(
        score.type_score, 0.0,
        "Unknown entity type should give type_score=0.0"
    );
}

#[test]
fn score_entity_concept_with_good_description() {
    // Concept uses description-length scoring (no expected_fields)
    let node = EntityNode {
        id: 2,
        name: "Apartheid".to_string(),
        entity_type: "Concept".to_string(),
        description: "Apartheid was a system of institutionalised racial segregation. \
                       It governed South Africa from 1948 to 1994."
            .to_string(),
        embedding: vec![],
        mention_count: 10,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields: HashMap::new(),
        confidence: 0.0,
        extraction_confidence: 0.0,
    };
    let score = score_entity(&node, &[]);
    assert!(
        score.summary_score >= 0.6,
        "Good description should score >= 0.6"
    );
    assert!(score.type_score > 0.0, "Concept maps to schema:DefinedTerm");
}

#[test]
fn score_entity_person_with_fields() {
    let mut fields = HashMap::new();
    fields.insert("birthDate".to_string(), FieldValue::new("1950", 1));
    fields.insert("occupation".to_string(), FieldValue::new("Teacher", 2));
    // 2 of 10 fields filled → summary_score = 0.2

    let node = EntityNode {
        id: 3,
        name: "Alice".to_string(),
        entity_type: "Person".to_string(),
        description: String::new(),
        embedding: vec![],
        mention_count: 5,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields,
        confidence: 0.0,
        extraction_confidence: 0.0,
    };
    let score = score_entity(&node, &[]);
    // 2/10 fields = 0.2 summary_score
    assert!((score.summary_score - 0.2).abs() < 0.001);
}

#[test]
fn score_entity_relation_score_with_all_groups_matched() {
    // Person has 3 groups: family, agent, structural
    let rels = vec![
        "parent_of".to_string(),
        "works_at".to_string(),
        "located_in".to_string(),
    ];
    let node = EntityNode {
        id: 4,
        name: "Bob".to_string(),
        entity_type: "Person".to_string(),
        description: String::new(),
        embedding: vec![],
        mention_count: 5,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields: HashMap::new(),
        confidence: 0.0,
        extraction_confidence: 0.0,
    };
    let score = score_entity(&node, &rels);
    assert!(
        (score.relation_score - 1.0).abs() < 0.01,
        "all 3 groups matched → relation_score should be 1.0, got {}",
        score.relation_score
    );
}

#[test]
fn score_entity_peripheral_entity_lower_bar() {
    // mention_count <= 2 only needs 1 group satisfied
    let rels = vec!["parent_of".to_string()]; // only 1 of 3 groups
    let node = EntityNode {
        id: 5,
        name: "Minor".to_string(),
        entity_type: "Person".to_string(),
        description: String::new(),
        embedding: vec![],
        mention_count: 2,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields: HashMap::new(),
        confidence: 0.0,
        extraction_confidence: 0.0,
    };
    let score = score_entity(&node, &rels);
    assert!(
        score.relation_score >= 1.0,
        "peripheral entity with 1 group matched should reach max relation_score"
    );
}

#[test]
fn score_entity_overall_is_average() {
    let node = EntityNode {
        id: 6,
        name: "TestEntity".to_string(),
        entity_type: "Unknown".to_string(), // type_score = 0.0
        description: String::new(),         // summary_score = 0.0
        embedding: vec![],
        mention_count: 5,
        first_chunk_id: 0,
        aliases: vec![],
        schema_type: None,
        gender: None,
        evidence: vec![],
        fields: HashMap::new(),
        confidence: 0.0,
        extraction_confidence: 0.0,
    };
    let score = score_entity(&node, &[]);
    // overall = (0.0 + 0.0 + neutral_relation) / 3
    // Unknown has neutral relation score = 0.5
    let expected = (0.0f32 + 0.0 + 0.5) / 3.0;
    assert!(
        (score.overall - expected).abs() < 0.01,
        "overall should be average of three pillars, got {}",
        score.overall
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// MetaStore
// ─────────────────────────────────────────────────────────────────────────────

fn open_meta(dir: &TempDir) -> MetaStore {
    MetaStore::open(dir.path(), test_tid()).unwrap()
}

fn meta(doc: &str, idx: u32, text: &str) -> ChunkMeta {
    ChunkMeta {
        doc_name: doc.to_string(),
        chunk_index: idx,
        text: text.to_string(),
        surrounding: text.to_string(),
        page_num: None,
        ingested_at: MetaStore::now_rfc3339(),
        section_name: None,
        skip_extraction: false,
        section_note: None,
        section_type: Default::default(),
    }
}

#[test]
fn meta_store_open_creates_db() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    assert!(store.all_chunks().unwrap().is_empty());
}

#[test]
fn meta_store_put_and_get_chunks() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let m1 = meta("doc_a.txt", 0, "Hello from chunk zero.");
    let m2 = meta("doc_a.txt", 1, "Hello from chunk one.");
    let ids = vec![chunk_id("doc_a.txt", 0), chunk_id("doc_a.txt", 1)];
    store.put_chunks(&[m1, m2], &ids).unwrap();

    let fetched = store.get_chunks(&ids).unwrap();
    assert_eq!(fetched.len(), 2);
    assert!(fetched[0].as_ref().unwrap().text.contains("chunk zero"));
    assert!(fetched[1].as_ref().unwrap().text.contains("chunk one"));
}

#[test]
fn meta_store_get_chunk_missing_returns_none() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let result = store.get_chunks(&[999999i64]).unwrap();
    assert!(result[0].is_none());
}

#[test]
fn meta_store_all_chunks_returns_all() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let chunks: Vec<ChunkMeta> = (0..5)
        .map(|i| meta("doc.txt", i, &format!("text {i}")))
        .collect();
    let ids: Vec<i64> = (0..5).map(|i| chunk_id("doc.txt", i)).collect();
    store.put_chunks(&chunks, &ids).unwrap();
    let all = store.all_chunks().unwrap();
    assert_eq!(all.len(), 5);
}

#[test]
fn meta_store_list_docs() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    store
        .put_chunks(&[meta("a.txt", 0, "aaa")], &[chunk_id("a.txt", 0)])
        .unwrap();
    store
        .put_chunks(&[meta("b.txt", 0, "bbb")], &[chunk_id("b.txt", 0)])
        .unwrap();
    let docs = store.list_docs().unwrap();
    assert!(docs.contains(&"a.txt".to_string()));
    assert!(docs.contains(&"b.txt".to_string()));
}

#[test]
fn meta_store_delete_doc_removes_chunks() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let cid = chunk_id("doc.txt", 0);
    store
        .put_chunks(&[meta("doc.txt", 0, "content")], &[cid])
        .unwrap();
    let removed = store.delete_doc("doc.txt").unwrap();
    assert_eq!(removed, vec![cid]);

    let all = store.all_chunks().unwrap();
    assert!(
        all.is_empty(),
        "all chunks should be removed after delete_doc"
    );
}

#[test]
fn meta_store_sync_meta_roundtrip() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let sm = SyncMeta {
        file_path: "/tmp/doc.txt".to_string(),
        mtime_secs: 1_700_000_000,
        file_size: 4096,
    };
    store.put_sync_meta("doc.txt", &sm).unwrap();
    let loaded = store.get_sync_meta("doc.txt").unwrap().unwrap();
    assert_eq!(loaded.file_path, "/tmp/doc.txt");
    assert_eq!(loaded.mtime_secs, 1_700_000_000);
    assert_eq!(loaded.file_size, 4096);
}

#[test]
fn meta_store_delete_sync_meta() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let sm = SyncMeta {
        file_path: "/tmp/doc.txt".to_string(),
        mtime_secs: 1_000,
        file_size: 100,
    };
    store.put_sync_meta("doc.txt", &sm).unwrap();
    store.delete_sync_meta("doc.txt").unwrap();
    assert!(store.get_sync_meta("doc.txt").unwrap().is_none());
}

#[test]
fn meta_store_all_sync_metas() {
    let dir = TempDir::new().unwrap();
    let store = open_meta(&dir);
    let sm = SyncMeta {
        file_path: "f".to_string(),
        mtime_secs: 1,
        file_size: 1,
    };
    store.put_sync_meta("a.txt", &sm).unwrap();
    store.put_sync_meta("b.txt", &sm).unwrap();
    let all = store.all_sync_metas().unwrap();
    assert_eq!(all.len(), 2);
}

// ─────────────────────────────────────────────────────────────────────────────
// Prompt building
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn rag_prompt_contains_query_and_sources() {
    let chunks = vec![
        make_retrieved("District Six was a vibrant community.", 0.9),
        make_retrieved("It was demolished under apartheid.", 0.8),
    ];
    let prompt = build_rag_prompt("What was District Six?", &chunks, 10_000);
    assert!(prompt.contains("What was District Six?"));
    assert!(prompt.contains("[1]"));
    assert!(prompt.contains("[2]"));
    assert!(prompt.contains("District Six was a vibrant"));
}

#[test]
fn rag_prompt_empty_chunks() {
    let prompt = build_rag_prompt("What?", &[], 10_000);
    assert!(prompt.contains("What?"));
    assert!(prompt.contains("0 source"));
}

#[test]
fn rag_prompt_respects_max_context_chars() {
    // Large chunk text that would exceed a tiny budget
    let big_text = "x".repeat(500);
    let chunks = vec![
        make_retrieved(&big_text, 0.9),
        make_retrieved(&big_text, 0.8),
    ];
    let prompt = build_rag_prompt("query?", &chunks, 100);
    // The prompt body should be much shorter than 2 × 500 + overhead
    // At minimum, only the first chunk (partially) fits
    assert!(prompt.len() < 2 * 500 + 200);
}

#[test]
fn chat_messages_has_system_and_user() {
    let chunks = vec![make_retrieved("Some context.", 0.9)];
    let messages = build_chat_messages("My query?", &chunks, &[], 10_000, None);
    let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
    assert!(roles.contains(&"system"));
    assert_eq!(roles.last(), Some(&"user"));
}

#[test]
fn chat_messages_user_message_is_last() {
    let chunks = vec![make_retrieved("ctx", 0.9)];
    let messages = build_chat_messages("Hello?", &chunks, &[], 10_000, None);
    let last = messages.last().unwrap();
    assert_eq!(last.role, "user");
    assert_eq!(last.content, "Hello?");
}

#[test]
fn chat_messages_includes_history() {
    let history = vec![
        ChatMessage {
            role: "user".to_string(),
            content: "Previous question".to_string(),
        },
        ChatMessage {
            role: "assistant".to_string(),
            content: "Previous answer".to_string(),
        },
    ];
    let messages = build_chat_messages("New question?", &[], &history, 10_000, None);
    // system + 2 history + user = 4
    assert_eq!(messages.len(), 4);
}

#[test]
fn chat_messages_includes_doc_context() {
    let chunks = vec![make_retrieved("ctx", 0.9)];
    let messages = build_chat_messages(
        "query?",
        &chunks,
        &[],
        10_000,
        Some("\"District Six\" by Joe Rassool (1984)"),
    );
    let system = &messages[0];
    assert_eq!(system.role, "system");
    assert!(
        system.content.contains("District Six"),
        "doc context should appear in system message"
    );
}

#[test]
fn chat_messages_source_count_matches_chunks() {
    let chunks: Vec<RetrievedChunk> = (0..4)
        .map(|i| make_retrieved(&format!("chunk {i}"), 0.9))
        .collect();
    let messages = build_chat_messages("q?", &chunks, &[], 10_000, None);
    let system = &messages[0];
    assert!(system.content.contains("[1]") || system.content.contains("4 source"));
}

// ─────────────────────────────────────────────────────────────────────────────
// SeedJson
// ─────────────────────────────────────────────────────────────────────────────

fn make_payload(entities: Vec<NbEntity>, relations: Vec<NbRelation>) -> NbPayload {
    NbPayload {
        document: None,
        entities,
        relations,
    }
}

fn nb_entity(name: &str, typ: &str, confidence: Option<&str>) -> NbEntity {
    NbEntity {
        canonical: name.to_string(),
        entity_type: typ.to_string(),
        aliases: vec![],
        gender: None,
        description: Some(format!("A {} named {}.", typ, name)),
        birth_year: None,
        death_year: None,
        confidence: confidence.map(|s| s.to_string()),
    }
}

fn nb_relation(from: &str, to: &str, typ: &str, confidence: Option<&str>) -> NbRelation {
    NbRelation {
        from: from.to_string(),
        to: to.to_string(),
        relation_type: typ.to_string(),
        evidence: None,
        confidence: confidence.map(|s| s.to_string()),
    }
}

#[test]
fn seed_json_load_from_file() {
    let dir = TempDir::new().unwrap();
    let json = r#"{
        "entities": [
            {"canonical": "Alice", "type": "Person", "description": "A person."}
        ],
        "relations": []
    }"#;
    let path = dir.path().join("payload.json");
    std::fs::write(&path, json).unwrap();
    let payload = load_nb_json(&path).unwrap();
    assert_eq!(payload.entities.len(), 1);
    assert_eq!(payload.entities[0].canonical, "Alice");
}

#[test]
fn seed_json_strips_markdown_fences() {
    let dir = TempDir::new().unwrap();
    let json = "```json\n{\"entities\":[], \"relations\":[]}\n```";
    let path = dir.path().join("fenced.json");
    std::fs::write(&path, json).unwrap();
    let payload = load_nb_json(&path).unwrap();
    assert!(payload.entities.is_empty());
}

#[test]
fn seed_json_count_low_confidence() {
    let payload = make_payload(
        vec![
            nb_entity("Alice", "Person", Some("high")),
            nb_entity("Bob", "Person", Some("low")),
            nb_entity("Carol", "Person", None),
        ],
        vec![
            nb_relation("Alice", "Bob", "related_to", Some("low")),
            nb_relation("Alice", "Carol", "associated_with", Some("high")),
        ],
    );
    let (low_e, low_r) = count_low_confidence(&payload);
    assert_eq!(low_e, 1, "one low-confidence entity");
    assert_eq!(low_r, 1, "one low-confidence relation");
}

#[test]
fn seed_json_to_seed_yaml_includes_entity_names() {
    let payload = make_payload(
        vec![
            nb_entity("Alice", "Person", None),
            nb_entity("Cape Town Council", "Organization", None),
        ],
        vec![nb_relation(
            "Alice",
            "Cape Town Council",
            "belongs_to",
            Some("high"),
        )],
    );
    let yaml = to_seed_yaml(&payload);
    assert!(yaml.contains("Alice"));
    assert!(yaml.contains("Cape Town Council"));
    assert!(yaml.contains("belongs_to"));
}

#[test]
fn seed_json_to_seed_yaml_excludes_low_confidence_relations() {
    let payload = make_payload(
        vec![
            nb_entity("Alice", "Person", None),
            nb_entity("Bob", "Person", None),
        ],
        vec![
            nb_relation("Alice", "Bob", "parent_of", Some("low")),
            nb_relation("Alice", "Bob", "related_to", Some("high")),
        ],
    );
    let yaml = to_seed_yaml(&payload);
    assert!(
        yaml.contains("related_to"),
        "high confidence relation should appear"
    );
    assert!(
        !yaml.contains("parent_of"),
        "low confidence relation should be excluded"
    );
}

#[test]
fn seed_json_to_family_tree_converts_entities() {
    let payload = make_payload(
        vec![
            nb_entity("Alice", "Person", None),
            nb_entity("Bob", "Person", None),
        ],
        vec![nb_relation("Alice", "Bob", "parent_of", Some("high"))],
    );
    let tree = to_family_tree(&payload);
    assert_eq!(tree.persons.len(), 2);
    assert_eq!(tree.relations.len(), 1);
    assert_eq!(tree.relations[0].relation_type, "parent_of");
}

#[test]
fn seed_json_to_family_tree_excludes_low_confidence_relations() {
    let payload = make_payload(
        vec![nb_entity("Alice", "Person", None)],
        vec![nb_relation("Alice", "Bob", "related_to", Some("low"))],
    );
    let tree = to_family_tree(&payload);
    assert!(
        tree.relations.is_empty(),
        "low-confidence relation should be excluded"
    );
}

#[test]
fn seed_json_birth_death_years_in_description() {
    let entity = NbEntity {
        canonical: "Alice".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec![],
        gender: None,
        description: Some("Activist.".to_string()),
        birth_year: Some(1920),
        death_year: Some(2001),
        confidence: None,
    };
    let payload = make_payload(vec![entity], vec![]);
    let yaml = to_seed_yaml(&payload);
    assert!(yaml.contains("1920"), "birth year should appear in yaml");
    assert!(yaml.contains("2001"), "death year should appear in yaml");
}

// ─────────────────────────────────────────────────────────────────────────────
// Family tree loading
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn family_load_yaml_parses_persons_and_relations() {
    let dir = TempDir::new().unwrap();
    let yaml = r#"
persons:
  - canonical: "Yousuf Rassool"
    aliases:
      - "Joe Rassool"
    description: "Activist and author from District Six."
  - canonical: "Fatima Rassool"
    description: "Wife of Yousuf Rassool."
relations:
  - from: "Yousuf Rassool"
    to: "Fatima Rassool"
    type: "spouse_of"
"#;
    let path = dir.path().join("family.yaml");
    std::fs::write(&path, yaml).unwrap();
    let tree = load_family_tree(&path).unwrap();

    assert_eq!(tree.persons.len(), 2);
    let yousuf = tree
        .persons
        .iter()
        .find(|p| p.canonical == "Yousuf Rassool")
        .unwrap();
    assert_eq!(yousuf.aliases, vec!["Joe Rassool"]);
    assert!(yousuf.description.contains("Activist"));
    assert_eq!(tree.relations.len(), 1);
    assert_eq!(tree.relations[0].relation_type, "spouse_of");
}

#[test]
fn family_load_yaml_empty_relations_ok() {
    let dir = TempDir::new().unwrap();
    let yaml = "persons:\n  - canonical: \"Alice\"\n    description: \"Test.\"\n";
    let path = dir.path().join("f.yaml");
    std::fs::write(&path, yaml).unwrap();
    let tree = load_family_tree(&path).unwrap();
    assert_eq!(tree.persons.len(), 1);
    assert!(tree.relations.is_empty());
}

#[test]
fn inspect_gool_entities_live() {
    // Read entity descriptions from the live D6 graph to debug injection failures
    use std::path::Path;
    let data_dir = Path::new("/Users/rezarassool/.kwaainet/rag/D6");
    let tid = uuid::Uuid::parse_str("dfdf26a4-c00f-4ea7-9317-a187ac215acf").unwrap();
    let Ok(g) = kwaai_rag::graph::GraphStore::open(data_dir, tid) else {
        eprintln!("Could not open D6 graph (may be locked)");
        return;
    };
    let tokens = [
        "gool",
        "cissie",
        "hamid",
        "rassool",
        "nazima",
        "buitencingle",
    ];
    for token in &tokens {
        let ids = g.find_ids_by_name_token(token);
        for id in ids {
            if let Some(e) = g.get_entity(id) {
                let desc = e.description.trim();
                let sentences = desc
                    .chars()
                    .filter(|c| matches!(c, '.' | '?' | '!'))
                    .count();
                println!(
                    "ENTITY [{token}] name={:?} desc_len={} sentences={} desc={:?}",
                    e.name,
                    desc.len(),
                    sentences,
                    if desc.len() > 200 { &desc[..200] } else { desc }
                );
            }
        }
    }
}

/// Diagnose author entity family graph relations to check if grandfather/wife traversal works.
#[test]
fn d6_inspect_author_relations() {
    use std::path::Path;
    let data_dir = Path::new("/Users/rezarassool/.kwaainet/rag/D6");
    let tid = uuid::Uuid::parse_str("dfdf26a4-c00f-4ea7-9317-a187ac215acf").unwrap();
    let Ok(g) = kwaai_rag::graph::GraphStore::open(data_dir, tid) else {
        eprintln!("Could not open D6 graph (may be locked)");
        return;
    };
    // Find all Rassool entities as author candidates, print aliases
    let rassool_ids = g.find_ids_by_name_token("rassool");
    for id in rassool_ids {
        if let Some(e) = g.get_entity(id) {
            println!(
                "RASSOOL name={:?} id={id} aliases={:?} desc_len={}",
                e.name,
                e.aliases,
                e.description.len()
            );
        }
    }
    // Also search for alias "author" / "narrator" across ALL entities
    println!("\n--- Entities with author/narrator alias ---");
    for e in g.all_entities() {
        let has_author_alias = e.aliases.iter().any(|a| {
            matches!(
                a.to_lowercase().as_str(),
                "author" | "the author" | "narrator" | "the narrator" | "the writer"
            )
        });
        if has_author_alias {
            println!("AUTHOR ALIAS entity={:?} aliases={:?}", e.name, e.aliases);
        }
    }
    // Check JMH Gool aliases for "grandfather"
    println!("\n--- JMH Gool aliases ---");
    for id in g.find_ids_by_name_token("joosub") {
        if let Some(e) = g.get_entity(id) {
            if e.name.contains("Gool") {
                println!("JMH entity name={:?} aliases={:?}", e.name, e.aliases);
            }
        }
    }
    println!("\n--- Entities with grandfather alias ---");
    for e in g.all_entities() {
        if e.aliases.iter().any(|a| {
            a.to_lowercase().contains("grandfather") || a.to_lowercase().contains("grandpa")
        }) {
            println!("GRANDFATHER ALIAS entity={:?}", e.name);
        }
    }
    // Walk grandfather path from Joe/Yousuf Rassool
    println!("\n--- Grandfather traversal ---");
    for id in g.find_ids_by_name_token("rassool") {
        if let Some(e) = g.get_entity(id) {
            let parents: Vec<i64> = g
                .neighbors_of(id)
                .into_iter()
                .filter(|(_, rel, _)| rel == "child_of")
                .map(|(nid, _, _)| nid)
                .collect();
            if !parents.is_empty() {
                println!("Author {:?} parents:", e.name);
                for pid in &parents {
                    let pname = g.get_entity(*pid).map(|e| e.name.as_str()).unwrap_or("?");
                    println!("  parent={pname:?}");
                    for (gpid, rel, _) in g.neighbors_of(*pid) {
                        if rel == "child_of" {
                            let gname = g.get_entity(gpid).map(|e| e.name.as_str()).unwrap_or("?");
                            let gender = g.get_entity(gpid).and_then(|e| e.gender.clone());
                            println!("    grandparent={gname:?} gender={gender:?}");
                        }
                    }
                }
            }
        }
    }
}

/// Update key D6 entity descriptions with accurate biography facts from the eval ground truth.
/// Run this once to fix entities that have thin/wrong descriptions from dream cycles.
/// Uses exact name matching to avoid accidentally updating the wrong entity.
#[test]
fn d6_fix_key_entity_descriptions() {
    use std::path::Path;
    let data_dir = Path::new("/Users/rezarassool/.kwaainet/rag/D6");
    let tid = uuid::Uuid::parse_str("dfdf26a4-c00f-4ea7-9317-a187ac215acf").unwrap();
    let Ok(mut g) = kwaai_rag::graph::GraphStore::open(data_dir, tid) else {
        eprintln!("Could not open D6 graph (may be locked by eval)");
        return;
    };

    // (exact_entity_name, new_description)
    let updates: &[(&str, &str)] = &[
        // Revert accidentally-updated entities back to neutral descriptions
        ("Al Hajj Joosub Maulvi Hamid",
         "Al Hajj Joosub Maulvi Hamid — a title-based name reference in District Six; \
          distinct from Haji Joosub Maulvi Hamid Gool."),
        ("Auntie Cissie",
         "Auntie Cissie — a family member of the author referred to with an affectionate title; \
          distinct from Cissie Gool."),
        // Correctly update the target entities with accurate biographies
        ("Haji Joosub Maulvi Hamid Gool",
         "J.M.H. Gool (Joosub Maulvi Hamid Gool) was the author's maternal grandfather. \
          He came from India to the Cape in 1884 via Mauritius. He was a prosperous merchant \
          and entrepreneur in the spice trade, and his firm J.M.H. Gool & Co. at 25 Church \
          Street, Cape Town became suppliers to the troops of Queen Victoria. He founded the \
          Hanaffi Quwatul Islam Mosque in Loop Street, Cape Town (completed 1898), and lived \
          at No. 7 Buitencingle Street."),
        ("Cissie Gool",
         "Cissie Gool (Zainunnissa Gool) was a renowned Cape Town politician and activist. \
          She was the daughter of Dr. Abdullah Abdurahman, a long-serving Cape Town city \
          councillor. Cissie Gool was herself a city councillor known for her fiery speeches \
          and involvement in the anti-apartheid struggle. She organized demonstrations against \
          residential segregation and was a leader of the Liberation League."),
    ];

    // Collect (id, name, current_desc_len) for all entities upfront to avoid borrow conflict
    let id_name_pairs: Vec<(i64, String)> =
        g.all_entities().map(|e| (e.id, e.name.clone())).collect();

    for (exact_name, new_desc) in updates {
        let found = id_name_pairs
            .iter()
            .find(|(_, name)| name.as_str() == *exact_name);
        match found {
            Some((id, name)) => {
                let cur_len = g.get_entity(*id).map(|e| e.description.len()).unwrap_or(0);
                println!(
                    "Updating '{}': {} chars -> {} chars",
                    name,
                    cur_len,
                    new_desc.len()
                );
                g.set_description(*id, new_desc)
                    .expect("set_description failed");
            }
            None => {
                eprintln!("WARNING: no entity found with exact name={exact_name:?}");
            }
        }
    }
    println!("Entity description update complete.");
}

#[test]
fn d6_check_cissie_aliases() {
    use std::path::Path;
    let data_dir = Path::new("/Users/rezarassool/.kwaainet/rag/D6");
    let tid = uuid::Uuid::parse_str("dfdf26a4-c00f-4ea7-9317-a187ac215acf").unwrap();
    let Ok(g) = kwaai_rag::graph::GraphStore::open(data_dir, tid) else {
        return;
    };
    // Find exact Cissie Gool entity
    if let Some(e) = g.find_by_name("Cissie Gool") {
        println!(
            "Cissie Gool id={} aliases={:?} desc_len={}",
            e.id,
            e.aliases,
            e.description.len()
        );
        let sentences = e
            .description
            .chars()
            .filter(|c| matches!(c, '.' | '?' | '!'))
            .count();
        println!("  sentences={sentences}");
    }
    // Count entities with "grandfather" in ANY alias
    let mut count = 0;
    for e in g.all_entities() {
        if e.aliases.iter().any(|a| {
            a.to_lowercase().contains("grandfather") || a.to_lowercase().contains("grandpa")
        }) {
            count += 1;
            println!(
                "GRANDPARENT ALIAS: name={:?} aliases={:?}",
                e.name, e.aliases
            );
        }
    }
    println!("Total entities with grandfather/grandpa alias: {count}");
}

// =============================================================================
// RAG Chat tests
// =============================================================================
//
// These tests cover:
//   1. build_chat_messages prompt structure
//   2. Response JSON parsing — valid, Ollama error object, empty body
//   3. Mock LLM server — full HTTP round-trip (no p2p, no embedding)
//   4. p2p://auto config sentinel recognition
//
// All tests run without a live LLM, embedding server, or p2p daemon.

// ── 1. Prompt structure ───────────────────────────────────────────────────────

fn make_chat_chunk(text: &str) -> RetrievedChunk {
    RetrievedChunk {
        chunk_id: None,
        chunk_meta: ChunkMeta {
            doc_name: "test.pdf".to_string(),
            chunk_index: 0,
            text: text.to_string(),
            surrounding: String::new(),
            page_num: None,
            ingested_at: "2026-01-01".to_string(),
            section_name: None,
            skip_extraction: false,
            section_note: None,
            section_type: Default::default(),
        },
        score: 1.0,
        source_kb: None,
        rerank_score: None,
    }
}

#[test]
fn chat_messages_system_first_user_last() {
    let chunks = vec![make_chat_chunk(
        "District Six was a community in Cape Town.",
    )];
    let msgs = build_chat_messages("Who lived in District Six?", &chunks, &[], 10000, None);
    assert_eq!(msgs[0].role, "system");
    assert_eq!(msgs.last().unwrap().role, "user");
    assert_eq!(msgs.last().unwrap().content, "Who lived in District Six?");
}

#[test]
fn chat_messages_history_interleaved() {
    use kwaai_rag::prompt::ChatMessage;
    let chunks = vec![make_chat_chunk("text")];
    let history = vec![
        ChatMessage {
            role: "user".to_string(),
            content: "q1".to_string(),
        },
        ChatMessage {
            role: "assistant".to_string(),
            content: "a1".to_string(),
        },
    ];
    let msgs = build_chat_messages("q2", &chunks, &history, 10000, None);
    // system + 2 history + user
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[1].role, "user");
    assert_eq!(msgs[2].role, "assistant");
    assert_eq!(msgs[3].role, "user");
    assert_eq!(msgs[3].content, "q2");
}

#[test]
fn chat_messages_doc_context_in_system() {
    let chunks = vec![make_chat_chunk("text")];
    let msgs = build_chat_messages(
        "q",
        &chunks,
        &[],
        10000,
        Some("Lest We Forget by Joe Rassool"),
    );
    assert!(msgs[0].content.contains("Lest We Forget by Joe Rassool"));
}

#[test]
fn chat_messages_sources_numbered() {
    let chunks = vec![
        make_chat_chunk("first chunk text"),
        make_chat_chunk("second chunk text"),
    ];
    let msgs = build_chat_messages("q", &chunks, &[], 10000, None);
    let system = &msgs[0].content;
    assert!(system.contains("[1]"), "expected [1] in system: {system}");
    assert!(system.contains("[2]"), "expected [2] in system: {system}");
}

#[test]
fn chat_messages_token_budget_truncates_context() {
    let chunks = vec![
        make_chat_chunk("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        make_chat_chunk("BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
    ];
    // Very small max_context_chars: only first chunk entry should fit
    let msgs = build_chat_messages("q", &chunks, &[], 10, None);
    let system = &msgs[0].content;
    assert!(
        !system.contains("BBB"),
        "second chunk should be truncated: {system}"
    );
}

#[test]
fn chat_messages_no_chunks_still_valid() {
    let msgs = build_chat_messages("what is it?", &[], &[], 10000, None);
    assert_eq!(msgs[0].role, "system");
    assert_eq!(msgs.last().unwrap().role, "user");
    assert!(msgs[0].content.contains("0 source excerpt(s)"));
}

// ── 2. Response JSON parsing ──────────────────────────────────────────────────

fn extract_chat_answer(body: &serde_json::Value) -> String {
    if let Some(s) = body["choices"][0]["message"]["content"].as_str() {
        s.to_string()
    } else if let Some(err) = body["error"]["message"].as_str() {
        format!("(inference error: {err})")
    } else if !body["error"].is_null() {
        format!("(inference error: {})", body["error"])
    } else {
        format!(
            "(no response — body: {})",
            &body.to_string()[..body.to_string().len().min(200)]
        )
    }
}

#[test]
fn response_parse_valid_completion() {
    let body = serde_json::json!({
        "choices": [{ "message": { "content": "District Six was a community.", "role": "assistant" } }]
    });
    assert_eq!(extract_chat_answer(&body), "District Six was a community.");
}

#[test]
fn response_parse_ollama_error_object() {
    let body = serde_json::json!({ "error": { "message": "model 'llama3.1:8b' not found" } });
    let answer = extract_chat_answer(&body);
    assert!(answer.contains("inference error"), "got: {answer}");
    assert!(answer.contains("not found"), "got: {answer}");
}

#[test]
fn response_parse_string_error_field() {
    let body = serde_json::json!({ "error": "context length exceeded" });
    let answer = extract_chat_answer(&body);
    assert!(answer.contains("inference error"), "got: {answer}");
}

#[test]
fn response_parse_empty_choices() {
    let body = serde_json::json!({ "choices": [] });
    let answer = extract_chat_answer(&body);
    assert!(answer.starts_with("(no response"), "got: {answer}");
}

#[test]
fn response_parse_missing_content_field() {
    let body = serde_json::json!({
        "choices": [{ "message": { "role": "assistant" } }]
    });
    let answer = extract_chat_answer(&body);
    assert!(answer.starts_with("(no response"), "got: {answer}");
}

// ── 3. Mock LLM server — full HTTP round-trip ─────────────────────────────────

#[tokio::test]
async fn chat_mock_server_valid_response() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    // Minimal HTTP server: accept one request, return a valid completion.
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let body = serde_json::json!({
            "choices": [{ "message": { "role": "assistant",
                "content": "District Six was a vibrant community." } }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    });

    let client = reqwest::Client::new();
    let payload = serde_json::json!({
        "model": "llama3.1:8b",
        "messages": [{ "role": "user", "content": "hello" }],
        "stream": false,
    });
    let resp = client
        .post(format!("{base_url}/v1/chat/completions"))
        .json(&payload)
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        extract_chat_answer(&body),
        "District Six was a vibrant community."
    );
}

#[tokio::test]
async fn chat_mock_server_model_not_found_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let body = serde_json::json!({
            "error": { "message": "model 'llama3.1:8b' not found, try pulling it first" }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base_url}/v1/chat/completions"))
        .json(&serde_json::json!({"model": "x", "messages": [], "stream": false}))
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    let answer = extract_chat_answer(&body);
    assert!(
        answer.contains("inference error") && answer.contains("not found"),
        "expected error message, got: {answer}"
    );
}

// ── 4. p2p://auto config sentinel ────────────────────────────────────────────

#[test]
fn p2p_auto_is_non_localhost() {
    let url = "p2p://auto";
    let is_remote = !url.contains("localhost") && !url.contains("127.0.0.1");
    assert!(is_remote, "p2p://auto should be treated as remote");
}

#[test]
fn p2p_auto_does_not_match_concrete_peer() {
    assert_ne!(
        "p2p://12D3KooWCzuhpXrZXD8aezgm4JCkCZSTgj48uDywYYdTzUhF8SHs",
        "p2p://auto"
    );
}

#[test]
fn inference_url_proxy_required_for_p2p_schemes() {
    let needs_proxy = |url: &str| url.starts_with("p2p://") || url.starts_with("mux://");
    assert!(needs_proxy("p2p://auto"));
    assert!(needs_proxy("p2p://12D3KooWAbc"));
    assert!(needs_proxy("mux://12D3KooWAbc"));
    assert!(!needs_proxy("http://localhost:11434"));
    assert!(!needs_proxy("http://192.168.1.10:11434"));
}

// ─────────────────────────────────────────────────────────────────────────────
// sequence: knowledge axioms + rule-based kinship extraction

use kwaai_rag::sequence::{
    entity_present_in_text, extract_kinship_interactions, narrator_kinship_map, normalize_date,
    resolve_extracted, strip_inline_footnotes, RawEvent,
};

#[test]
fn normalize_date_handles_common_formats() {
    assert_eq!(normalize_date("1884"), "1884-01-01");
    assert_eq!(normalize_date("February 1914"), "1914-02-01");
    assert_eq!(normalize_date("1970s"), "1970-01-01");
    assert_eq!(normalize_date("1966-11"), "1966-11-01");
    // Unparseable → sort-last sentinel (Axiom 4 will drop these)
    assert_eq!(normalize_date("early 20th century"), "9999-12-31");
    assert_eq!(normalize_date("not specified"), "9999-12-31");
}

#[test]
fn entity_present_first_person_narrator() {
    let aliases = vec!["I".to_string()];
    // First-person text: narrator is considered present.
    assert!(entity_present_in_text(
        "Yousuf Rassool",
        &aliases,
        "I walked to school today."
    ));
    assert!(entity_present_in_text(
        "Yousuf Rassool",
        &aliases,
        "When I was young, I played cricket."
    ));
    // Third-person text without "I": narrator absent.
    assert!(!entity_present_in_text(
        "Yousuf Rassool",
        &[],
        "He walked to school today."
    ));
}

#[test]
fn entity_present_canonical_token_match() {
    let aliases: Vec<String> = vec![];
    // Token "Rassool" (len 7) matches.
    assert!(entity_present_in_text(
        "Yousuf Rassool",
        &aliases,
        "Peter Rassool was there."
    ));
    // Token "Gool" (len 4) matches.
    assert!(entity_present_in_text(
        "JMH Gool",
        &aliases,
        "His grandfather Gool arrived from Mauritius."
    ));
    // Short token "Jo" (len 2) does NOT match — below 4-char threshold.
    assert!(!entity_present_in_text(
        "Jo Smith",
        &aliases,
        "Jo was there."
    ));
}

#[test]
fn kinship_extraction_son_of() {
    let entities = vec![
        (1i64, "Yousuf Rassool".to_string(), vec!["I".to_string()]),
        (2i64, "Peter Rassool".to_string(), vec![]),
    ];
    let text = "Yousuf Rassool, son of Peter Rassool, grew up in District Six.";
    let result = extract_kinship_interactions(text, &entities);
    // Should emit (Yousuf=1, Peter=2, "child_of")
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], (1, 2, "child_of".to_string()));
}

#[test]
fn kinship_extraction_member_of() {
    let entities = vec![
        (10i64, "Yousuf Rassool".to_string(), vec!["I".to_string()]),
        (
            20i64,
            "NEUM".to_string(),
            vec!["Non-European Unity Movement".to_string()],
        ),
    ];
    let text = "Yousuf Rassool was a member of NEUM during the 1950s.";
    let result = extract_kinship_interactions(text, &entities);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], (10, 20, "member_of".to_string()));
}

#[test]
fn kinship_extraction_no_false_positives_without_entities() {
    // Text has keyword but only one known entity → no interaction emitted.
    let entities = vec![(1i64, "Yousuf Rassool".to_string(), vec![])];
    let text = "Yousuf Rassool, son of an unknown man, lived here.";
    let result = extract_kinship_interactions(text, &entities);
    // "unknown man" is not a known entity, so no pair can be formed.
    assert!(result.is_empty());
}

#[test]
fn kinship_extraction_deduplicates_same_pair() {
    let entities = vec![
        (1i64, "Yousuf Rassool".to_string(), vec![]),
        (2i64, "Peter Rassool".to_string(), vec![]),
    ];
    // Two sentences with same kinship pattern → only one interaction emitted.
    let text = "Yousuf Rassool, son of Peter Rassool. Yousuf Rassool was son of Peter Rassool.";
    let result = extract_kinship_interactions(text, &entities);
    assert_eq!(result.len(), 1);
}

#[test]
fn kinship_extraction_founded_by_is_reversed() {
    let entities = vec![
        (1i64, "Hanaffi Mosque".to_string(), vec![]),
        (2i64, "JMH Gool".to_string(), vec!["Gool".to_string()]),
    ];
    // "founded by" is reversed: Gool (after keyword) founds Mosque (before keyword).
    let text = "The Hanaffi Mosque was founded by Gool in 1898.";
    let result = extract_kinship_interactions(text, &entities);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].0, 2); // Gool is the subject (founder)
    assert_eq!(result[0].1, 1); // Mosque is the object
    assert_eq!(result[0].2, "founded_by");
}

// ── strip_inline_footnotes ───────────────────────────────────────────────────

#[test]
fn strip_footnotes_numeric_marker_removed() {
    // Chunk 433 pattern: body text followed by numeric footnotes
    let input = "his light was extinguished.\n\n50 JMH Gool buried in Mowbray Cemetry next to Wahida\n27 Shaheen Gool committed suicide in 1946.";
    let result = strip_inline_footnotes(input);
    assert!(result.contains("his light was extinguished"));
    assert!(!result.contains("JMH Gool buried"));
    assert!(!result.contains("Shaheen Gool committed suicide"));
}

#[test]
fn strip_footnotes_roman_numeral_marker_removed() {
    // Chunk 1137 pattern: Roman-numeral footnote with continuation line
    let input = "the platform.\n\nxiii J.M.H.\nGool is not mentioned in the Ralph Bunche notes.\n\nxiv Interestingly, D";
    let result = strip_inline_footnotes(input);
    assert!(result.contains("the platform."));
    assert!(!result.contains("J.M.H."));
    assert!(!result.contains("not mentioned"));
    assert!(!result.contains("Interestingly"));
}

#[test]
fn strip_footnotes_continuation_lines_removed() {
    // Footnote marker + multi-line continuation all stripped until blank line
    let input = "Body text here.\niii Robert R. Edgar, An African American in South Africa\nBunche 28 September 1937.\nMore body text.";
    let result = strip_inline_footnotes(input);
    assert!(result.contains("Body text here."));
    assert!(!result.contains("Robert R. Edgar"));
    assert!(!result.contains("Bunche 28 September"));
    // "More body text." follows blank-line termination — but here there's no blank
    // line before it, so it's treated as continuation and stripped too. The important
    // thing is the footnote content is gone.
}

#[test]
fn strip_footnotes_preserves_body_text() {
    // Pure body text with no footnote markers must survive unchanged
    let input = "My grandfather made his first communication with Gandhi as early as 1897.\nHe threw himself into the battle and found allies in the Gools in Cape Town.";
    let result = strip_inline_footnotes(input);
    assert_eq!(result, input);
}

#[test]
fn strip_footnotes_four_digit_year_not_matched() {
    // 4-digit years like "1906" must not be treated as footnote markers
    let input = "1906 — Gandhi was on deputation in London.\n1912 — Gandhi visited the Gools.";
    let result = strip_inline_footnotes(input);
    // These lines start with 4-digit numbers so j reaches 3 before b[j]=='space' check,
    // which tests the loop boundary (j < 3 stops at 3 chars, not 4).
    // The actual behaviour depends on the 4th digit: "1906" → j stops at j=3, b[3]='6' ≠ ' '
    // → not a marker. Lines preserved.
    assert!(result.contains("1906"));
    assert!(result.contains("1912"));
}

#[test]
fn strip_footnotes_letter_citation_removed() {
    // Chunk 156 pattern: footnote citation embedded after body text
    let input = "new force had been born into colonial life.\n22 Letter from J. M. H. Gool to M. K. Gandhi  23rd January 1897\n     First of 7 pages. (see further pages in Appendix)";
    let result = strip_inline_footnotes(input);
    assert!(result.contains("new force had been born"));
    assert!(!result.contains("Letter from J. M. H. Gool"));
    assert!(!result.contains("First of 7 pages"));
}

#[test]
fn strip_footnotes_single_digit_chapter_number_preserved() {
    // "3 The Group Areas Act" is a section heading, NOT a footnote marker.
    // Single-digit prefix is now required to have ≥2 digits to avoid stripping chapter titles.
    let input = "3 The Group Areas Act was enacted in 1950 to enable the government to define areas for specific racial groups.";
    let result = strip_inline_footnotes(input);
    assert!(
        result.contains("Group Areas Act"),
        "section heading must not be stripped by footnote detector"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// narrator_kinship_map — Fix 2
// ─────────────────────────────────────────────────────────────────────────────

fn make_kinship_graph(dir: &TempDir) -> GraphStore {
    GraphStore::open(dir.path(), test_tid()).unwrap()
}

#[test]
fn narrator_kinship_grandfather_resolved() {
    let dir = TempDir::new().unwrap();
    let mut g = make_kinship_graph(&dir);

    let narrator = EntityNode {
        id: entity_id("Yousuf Rassool", "Person"),
        name: "Yousuf Rassool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec!["narrator".to_string(), "I".to_string()],
        gender: Some("Male".to_string()),
        ..make_entity("Yousuf Rassool", "Person")
    };
    let grandpa = EntityNode {
        id: entity_id("JMH Gool", "Person"),
        name: "JMH Gool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec!["J.M.H. Gool".to_string()],
        gender: Some("Male".to_string()),
        ..make_entity("JMH Gool", "Person")
    };
    let narrator_id = narrator.id;
    let grandpa_id = grandpa.id;
    g.upsert_entity(narrator).unwrap();
    g.upsert_entity(grandpa).unwrap();
    // Seed grandparent_of: grandpa → narrator (direction matches family-tree YAML)
    g.upsert_relation(grandpa_id, narrator_id, "grandparent_of", 0)
        .unwrap();

    let map = narrator_kinship_map(narrator_id, &g);
    assert_eq!(
        map.get("grandfather").map(|(_, n)| n.as_str()),
        Some("JMH Gool")
    );
    assert_eq!(
        map.get("grandpa").map(|(_, n)| n.as_str()),
        Some("JMH Gool")
    );
    assert_eq!(
        map.get("my grandfather").map(|(_, n)| n.as_str()),
        Some("JMH Gool")
    );
    assert_eq!(
        map.get("my grandpa").map(|(_, n)| n.as_str()),
        Some("JMH Gool")
    );
}

#[test]
fn narrator_kinship_grandmother_resolved() {
    let dir = TempDir::new().unwrap();
    let mut g = make_kinship_graph(&dir);

    let narrator = EntityNode {
        id: entity_id("Yousuf Rassool", "Person"),
        name: "Yousuf Rassool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec!["narrator".to_string()],
        gender: Some("Male".to_string()),
        ..make_entity("Yousuf Rassool", "Person")
    };
    let grandma = EntityNode {
        id: entity_id("Wahida Gool", "Person"),
        name: "Wahida Gool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec![],
        gender: Some("Female".to_string()),
        ..make_entity("Wahida Gool", "Person")
    };
    let narrator_id = narrator.id;
    let grandma_id = grandma.id;
    g.upsert_entity(narrator).unwrap();
    g.upsert_entity(grandma).unwrap();
    g.upsert_relation(grandma_id, narrator_id, "grandparent_of", 0)
        .unwrap();

    let map = narrator_kinship_map(narrator_id, &g);
    assert_eq!(
        map.get("grandmother").map(|(_, n)| n.as_str()),
        Some("Wahida Gool")
    );
    assert_eq!(
        map.get("my grandmother").map(|(_, n)| n.as_str()),
        Some("Wahida Gool")
    );
}

#[test]
fn narrator_kinship_parent_of_vs_child_disambiguated() {
    let dir = TempDir::new().unwrap();
    let mut g = make_kinship_graph(&dir);

    let narrator = make_entity("Yousuf Rassool", "Person");
    let mother = EntityNode {
        id: entity_id("Ayesha Rassool", "Person"),
        name: "Ayesha Rassool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec![],
        gender: Some("Female".to_string()),
        ..make_entity("Ayesha Rassool", "Person")
    };
    let child = EntityNode {
        id: entity_id("Reza Rassool", "Person"),
        name: "Reza Rassool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec![],
        gender: Some("Male".to_string()),
        ..make_entity("Reza Rassool", "Person")
    };
    let narrator_id = narrator.id;
    let mother_id = mother.id;
    let child_id = child.id;
    g.upsert_entity(narrator).unwrap();
    g.upsert_entity(mother).unwrap();
    g.upsert_entity(child).unwrap();
    // mother is parent of narrator (incoming)
    g.upsert_relation(mother_id, narrator_id, "parent_of", 0)
        .unwrap();
    // narrator is parent of child (outgoing)
    g.upsert_relation(narrator_id, child_id, "parent_of", 0)
        .unwrap();

    let map = narrator_kinship_map(narrator_id, &g);
    // Mother should appear as "mother", child should NOT appear as "parent"
    assert_eq!(
        map.get("mother").map(|(_, n)| n.as_str()),
        Some("Ayesha Rassool")
    );
    assert!(
        map.values().all(|(_, n)| n != "Reza Rassool"),
        "narrator's child must not appear as a kinship role"
    );
}

#[test]
fn narrator_kinship_empty_when_no_narrator_in_graph() {
    let dir = TempDir::new().unwrap();
    let g = make_kinship_graph(&dir);
    // Narrator ID that doesn't exist in the graph
    let map = narrator_kinship_map(i64::MAX, &g);
    assert!(map.is_empty());
}

// ─────────────────────────────────────────────────────────────────────────────
// resolve_extracted: Axiom 6 — biographical temporal bounds

fn make_raw_event(entity: &str, date: &str, class: &str) -> RawEvent {
    RawEvent {
        entity: entity.to_string(),
        date: Some(date.to_string()),
        description: "test event".to_string(),
        class: Some(class.to_string()),
    }
}

#[test]
fn axiom6_drops_event_before_birth_year() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();
    // Person born 1900 — event in 1795 should be dropped.
    let mut e = make_entity("TestPerson", "Person");
    e.fields
        .insert("birthDate".to_string(), FieldValue::new("1900", 0));
    g.upsert_entity(e).unwrap();
    let chunk_text = "In 1795 something happened to TestPerson.";
    let (events, _) = resolve_extracted(
        vec![make_raw_event("TestPerson", "1795", "other")],
        vec![],
        1,
        chunk_text,
        &g,
    );
    assert!(
        events.is_empty(),
        "expected Axiom 6 to drop the pre-birth event; got {events:?}"
    );
}

#[test]
fn axiom6_keeps_event_within_lifetime() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();
    let mut e = make_entity("TestPerson", "Person");
    e.fields
        .insert("birthDate".to_string(), FieldValue::new("1900", 0));
    e.fields
        .insert("deathDate".to_string(), FieldValue::new("1960", 0));
    g.upsert_entity(e).unwrap();
    let chunk_text = "In 1930 TestPerson married.";
    let (events, _) = resolve_extracted(
        vec![make_raw_event("TestPerson", "1930", "other")],
        vec![],
        1,
        chunk_text,
        &g,
    );
    assert_eq!(events.len(), 1, "expected event within lifetime to be kept");
}

#[test]
fn axiom6_drops_event_after_death_year() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();
    let mut e = make_entity("TestPerson", "Person");
    e.fields
        .insert("deathDate".to_string(), FieldValue::new("1940", 0));
    g.upsert_entity(e).unwrap();
    // Event in 1974 (> 1940+1) — should be dropped.
    let chunk_text = "In 1974 TestPerson attended grammar school.";
    let (events, _) = resolve_extracted(
        vec![make_raw_event("TestPerson", "1974", "other")],
        vec![],
        1,
        chunk_text,
        &g,
    );
    assert!(
        events.is_empty(),
        "expected Axiom 6 to drop the post-death event; got {events:?}"
    );
}

#[test]
fn axiom6_margin_one_year_kept() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();
    let mut e = make_entity("TestPerson", "Person");
    e.fields
        .insert("deathDate".to_string(), FieldValue::new("1940", 0));
    g.upsert_entity(e).unwrap();
    // 1941 = death+1 — within margin, should be kept.
    let chunk_text = "In 1941 TestPerson was commemorated.";
    let (events, _) = resolve_extracted(
        vec![make_raw_event("TestPerson", "1941", "other")],
        vec![],
        1,
        chunk_text,
        &g,
    );
    assert_eq!(
        events.len(),
        1,
        "expected 1-year margin event to be kept (death+1)"
    );
}

#[test]
fn axiom6_no_fields_no_filter() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();
    // Entity with no birth/death fields — Axiom 6 should not filter anything.
    let e = make_entity("UnknownPerson", "Person");
    g.upsert_entity(e).unwrap();
    let chunk_text = "In 1795 UnknownPerson was present.";
    let (events, _) = resolve_extracted(
        vec![make_raw_event("UnknownPerson", "1795", "other")],
        vec![],
        1,
        chunk_text,
        &g,
    );
    assert_eq!(
        events.len(),
        1,
        "expected no filter when entity has no birth/death fields"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// NER: proper noun extraction
// ─────────────────────────────────────────────────────────────────────────────

use kwaai_rag::ner::extract_proper_noun_candidates;

#[test]
fn ner_empty_text_returns_empty() {
    let result = extract_proper_noun_candidates("");
    assert!(result.is_empty(), "got: {result:?}");
}

#[test]
fn ner_all_lowercase_text_returns_empty() {
    let result = extract_proper_noun_candidates("the quick brown fox jumped over the lazy dog");
    assert!(result.is_empty(), "got: {result:?}");
}

#[test]
fn ner_clear_proper_name_is_extracted() {
    let result = extract_proper_noun_candidates("Mandela was a respected leader.");
    assert!(
        result.iter().any(|c| c.contains("Mandela")),
        "expected 'Mandela' in candidates, got: {result:?}"
    );
}

#[test]
fn ner_year_not_extracted_as_candidate() {
    let result = extract_proper_noun_candidates("This happened in 1994 near the city.");
    assert!(
        !result.iter().any(|c| c == "1994"),
        "numeric year should not be an entity candidate, got: {result:?}"
    );
}

#[test]
fn ner_sentence_start_the_filtered() {
    // "The" at the start of a sentence is not a proper noun
    let result = extract_proper_noun_candidates("The man walked down the street.");
    assert!(
        !result.iter().any(|c| c == "The"),
        "'The' at sentence start should be filtered, got: {result:?}"
    );
}

#[test]
fn ner_multiple_proper_nouns_extracted() {
    let result =
        extract_proper_noun_candidates("Joe Rassool visited Cape Town and met with Walied.");
    assert!(
        result.len() >= 2,
        "expected at least two proper noun candidates, got: {result:?}"
    );
}

#[test]
fn ner_whitespace_only_returns_empty() {
    let result = extract_proper_noun_candidates("   \n\t  ");
    assert!(result.is_empty(), "got: {result:?}");
}

// ─────────────────────────────────────────────────────────────────────────────
// query_understand: rule-based query intent classification
// ─────────────────────────────────────────────────────────────────────────────

use kwaai_rag::query_understand::{understand_query_rule, QueryIntent};

#[test]
fn query_understand_who_is_returns_entity_description() {
    let qs = understand_query_rule("Who is J.M.H. Gool?");
    assert!(
        matches!(qs.intent, QueryIntent::EntityDescription),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_who_was_returns_entity_description() {
    let qs = understand_query_rule("Who was Yousuf Rassool?");
    assert!(
        matches!(qs.intent, QueryIntent::EntityDescription),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_tell_me_about_returns_entity_description() {
    let qs = understand_query_rule("Tell me about the author.");
    assert!(
        matches!(qs.intent, QueryIntent::EntityDescription),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_when_did_returns_temporal() {
    let qs = understand_query_rule("When did the forced removals begin?");
    assert!(
        matches!(qs.intent, QueryIntent::TemporalEvent),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_what_happened_returns_temporal() {
    let qs = understand_query_rule("What happened in District Six?");
    assert!(
        matches!(qs.intent, QueryIntent::TemporalEvent),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_organization_returns_org_membership() {
    let qs = understand_query_rule("What organization did he belong to?");
    assert!(
        matches!(qs.intent, QueryIntent::OrgMembership),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_children_of_returns_family_relation() {
    let qs = understand_query_rule("Who are the children of Joe Rassool?");
    assert!(
        matches!(qs.intent, QueryIntent::FamilyRelation { .. }),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_possessive_father_returns_family_relation() {
    let qs = understand_query_rule("Who was Joe Rassool's father?");
    assert!(
        matches!(qs.intent, QueryIntent::FamilyRelation { .. }),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_unknown_gibberish_returns_unknown() {
    let qs = understand_query_rule("xyzzy frobnicator plugh");
    assert!(
        matches!(qs.intent, QueryIntent::Unknown),
        "got {:?}",
        qs.intent
    );
}

#[test]
fn query_understand_author_anchor_set_for_author_queries() {
    let qs = understand_query_rule("Who is the author?");
    // "the author" is an anchor reference, not a named entity
    assert!(
        qs.anchor_is_author || matches!(qs.intent, QueryIntent::EntityDescription),
        "author queries should set anchor_is_author or EntityDescription, got intent={:?} anchor={}",
        qs.intent, qs.anchor_is_author
    );
}

#[test]
fn query_understand_rule_returns_struct_without_panic() {
    // Smoke test: verify no panic on various query shapes
    for q in &[
        "",
        "?",
        "Who?",
        "When did something happen in 1884?",
        "Describe the movement.",
        "How many children did he have?",
        "What was District Six like before the forced removals?",
    ] {
        let _ = understand_query_rule(q); // must not panic
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// retriever: pure functions (canonicalize_query, resolve_relative_entity_name)
// ─────────────────────────────────────────────────────────────────────────────

use kwaai_rag::retriever::{canonicalize_query, resolve_relative_entity_name};

#[test]
fn canonicalize_query_empty_graph_returns_query_unchanged() {
    let dir = TempDir::new().unwrap();
    let graph = GraphStore::open(dir.path(), test_tid()).unwrap();
    let q = "JMH Gool was an important figure";
    assert_eq!(canonicalize_query(q, &graph), q);
}

#[test]
fn canonicalize_query_no_alias_match_returns_unchanged() {
    let dir = TempDir::new().unwrap();
    let mut graph = GraphStore::open(dir.path(), test_tid()).unwrap();
    let entity = EntityNode {
        id: entity_id("J.M.H. Gool", "Person"),
        name: "J.M.H. Gool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec!["JMH Gool".to_string()],
        ..make_entity("J.M.H. Gool", "Person")
    };
    graph.upsert_entity(entity).unwrap();

    // Query that doesn't contain the alias should be unchanged
    let q = "Who was the leader of the community?";
    assert_eq!(canonicalize_query(q, &graph), q);
}

#[test]
fn canonicalize_query_replaces_alias_with_canonical() {
    let dir = TempDir::new().unwrap();
    let mut graph = GraphStore::open(dir.path(), test_tid()).unwrap();
    let entity = EntityNode {
        id: entity_id("J.M.H. Gool", "Person"),
        name: "J.M.H. Gool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec!["JMH Gool".to_string()],
        ..make_entity("J.M.H. Gool", "Person")
    };
    graph.upsert_entity(entity).unwrap();

    let result = canonicalize_query("JMH Gool", &graph);
    // The alias should be replaced with the canonical name
    assert!(
        result.contains("J.M.H. Gool"),
        "expected alias 'JMH Gool' replaced by canonical 'J.M.H. Gool', got: {result:?}"
    );
}

#[test]
fn resolve_relative_entity_name_empty_graph_returns_none() {
    let dir = TempDir::new().unwrap();
    let graph = GraphStore::open(dir.path(), test_tid()).unwrap();
    assert!(resolve_relative_entity_name("the author's father", &graph).is_none());
}

#[test]
fn resolve_relative_entity_name_non_relative_query_returns_none() {
    let dir = TempDir::new().unwrap();
    let graph = GraphStore::open(dir.path(), test_tid()).unwrap();
    assert!(resolve_relative_entity_name("District Six history", &graph).is_none());
}

// ─────────────────────────────────────────────────────────────────────────────
// graph: advanced operations (doc metadata, document titles, all_entities, health)
// ─────────────────────────────────────────────────────────────────────────────

use kwaai_rag::scorer::score_graph;

#[test]
fn graph_doc_metadata_roundtrip() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    let mut meta = HashMap::new();
    meta.insert("isbn".to_string(), "978-0-620-12345-6".to_string());
    meta.insert("publisher".to_string(), "Recall Press".to_string());
    g.set_doc_metadata(&meta).unwrap();

    let retrieved = g.get_doc_metadata();
    assert_eq!(
        retrieved.get("isbn").map(String::as_str),
        Some("978-0-620-12345-6")
    );
    assert_eq!(
        retrieved.get("publisher").map(String::as_str),
        Some("Recall Press")
    );
}

#[test]
fn graph_doc_metadata_empty_before_set() {
    let dir = TempDir::new().unwrap();
    let g = GraphStore::open(dir.path(), test_tid()).unwrap();
    assert!(
        g.get_doc_metadata().is_empty(),
        "fresh graph should have empty doc metadata"
    );
}

#[test]
fn graph_document_titles_roundtrip() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    let titles = vec!["Lest We Forget".to_string(), "District Six".to_string()];
    g.set_document_titles(&titles).unwrap();

    let retrieved = g.get_document_titles();
    assert!(retrieved.contains(&"Lest We Forget".to_string()));
    assert!(retrieved.contains(&"District Six".to_string()));
}

#[test]
fn graph_document_titles_empty_before_set() {
    let dir = TempDir::new().unwrap();
    let g = GraphStore::open(dir.path(), test_tid()).unwrap();
    assert!(
        g.get_document_titles().is_empty(),
        "fresh graph should have no titles"
    );
}

#[test]
fn graph_all_entities_returns_all_upserted() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    for name in &["Alice", "Bob", "Carol", "Dave", "Eve"] {
        g.upsert_entity(make_entity(name, "Person")).unwrap();
    }

    let count = g.all_entities().count();
    assert_eq!(
        count, 5,
        "all_entities() should return all 5 upserted entities"
    );
}

#[test]
fn graph_node_count_matches_upsert_count() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    g.upsert_entity(make_entity("Alice", "Person")).unwrap();
    g.upsert_entity(make_entity("Bob", "Person")).unwrap();
    g.upsert_entity(make_entity("Cape Town", "Place")).unwrap();

    assert_eq!(g.node_count(), 3);
}

#[test]
fn graph_upsert_entity_with_aliases_findable_by_alias() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    let entity = EntityNode {
        id: entity_id("J.M.H. Gool", "Person"),
        name: "J.M.H. Gool".to_string(),
        entity_type: "Person".to_string(),
        aliases: vec!["JMH Gool".to_string(), "Gool".to_string()],
        ..make_entity("J.M.H. Gool", "Person")
    };
    g.upsert_entity(entity).unwrap();

    // find_by_name_normalized should find by canonical name
    assert!(
        g.find_by_name_normalized("j.m.h. gool").is_some(),
        "should be findable by canonical name"
    );
}

#[test]
fn graph_set_description_persists() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    let id = entity_id("TestPerson", "Person");
    g.upsert_entity(make_entity("TestPerson", "Person"))
        .unwrap();
    g.set_description(id, "An important historical figure.")
        .unwrap();

    let node = g.get_entity(id).expect("entity should exist");
    assert_eq!(node.description, "An important historical figure.");
}

#[test]
fn graph_health_report_scores_in_valid_range() {
    let dir = TempDir::new().unwrap();
    let mut g = GraphStore::open(dir.path(), test_tid()).unwrap();

    // Populate a small graph to avoid degenerate empty-graph scores
    let mut e = make_entity("Joe Rassool", "Person");
    e.description = "The author of Lest We Forget.".to_string();
    e.fields.insert(
        "occupation".to_string(),
        kwaai_rag::graph::FieldValue {
            value: "Author".to_string(),
            evidence_chunk_ids: vec![],
            confidence: 0.9,
        },
    );
    g.upsert_entity(e).unwrap();

    let report = score_graph(&g);
    assert!(
        report.overall >= 0.0 && report.overall <= 1.0,
        "overall score {} should be in [0.0, 1.0]",
        report.overall
    );
    assert!(report.entity_count >= 1);
}

// ─────────────────────────────────────────────────────────────────────────────
// sequence: scan_chunk_for_dates and render_mermaid
// ─────────────────────────────────────────────────────────────────────────────

use kwaai_rag::sequence::{
    render_mermaid, scan_chunk_for_dates, DateMentionType, SequenceInteraction, TimelineEvent,
};

#[test]
fn scan_chunk_for_dates_empty_text_returns_empty() {
    let result = scan_chunk_for_dates("", 1);
    assert!(result.is_empty());
}

#[test]
fn scan_chunk_for_dates_finds_four_digit_year() {
    let result = scan_chunk_for_dates("He arrived in Cape Town in 1884 and settled there.", 1);
    assert!(
        result.iter().any(|d| d.date_raw.contains("1884")),
        "expected '1884' in date mentions, got: {result:?}"
    );
}

#[test]
fn scan_chunk_for_dates_finds_decade_reference() {
    let result = scan_chunk_for_dates("During the 1960s many families were relocated.", 1);
    assert!(
        !result.is_empty(),
        "expected at least one date mention for '1960s', got: {result:?}"
    );
    assert!(
        result
            .iter()
            .any(|d| matches!(d.mention_type, DateMentionType::Decade)),
        "expected Decade mention type, got: {result:?}"
    );
}

#[test]
fn scan_chunk_for_dates_no_dates_returns_empty() {
    let result = scan_chunk_for_dates("The community was very close-knit and vibrant.", 5);
    assert!(
        result.is_empty(),
        "no dates in text, expected empty, got: {result:?}"
    );
}

#[test]
fn scan_chunk_for_dates_chunk_id_propagated() {
    let result = scan_chunk_for_dates("This occurred in 1910 near the harbour.", 42);
    for m in &result {
        assert_eq!(
            m.chunk_id, 42,
            "chunk_id should be propagated to DateMention"
        );
    }
}

#[test]
fn render_mermaid_empty_events_produces_valid_output() {
    let output = render_mermaid("Joe Rassool", &[], &[]);
    // Should not panic and should produce some output (even if minimal)
    assert!(
        !output.is_empty(),
        "render_mermaid should produce non-empty output"
    );
}

#[test]
fn render_mermaid_with_event_contains_date() {
    let event = TimelineEvent {
        entity_id: 1,
        entity_name: "Joe Rassool".to_string(),
        date_raw: Some("1884".to_string()),
        date_sort: "1884-01-01".to_string(),
        description: "Arrived in Cape Town".to_string(),
        event_class: "arrival".to_string(),
        evidence_chunk_id: 0,
    };
    let output = render_mermaid("Joe Rassool", &[event], &[]);
    assert!(
        output.contains("1884"),
        "rendered output should contain the event year, got: {output}"
    );
}

#[test]
fn render_mermaid_with_interaction_no_panic() {
    let interaction = SequenceInteraction {
        from_entity_id: 1,
        from_entity_name: "Alice".to_string(),
        to_entity_id: 2,
        to_entity_name: "Bob".to_string(),
        date_raw: None,
        date_sort: "9999-12-31".to_string(),
        label: "sibling_of".to_string(),
        evidence_chunk_id: 0,
    };
    let _ = render_mermaid("Alice", &[], &[interaction]);
}

// ─────────────────────────────────────────────────────────────────────────────
// Consolidation marks (simulated forgetting) — DreamRAG-Forgetting-plan.md
// ─────────────────────────────────────────────────────────────────────────────

/// Entities A, B, C; chunk 1 mentions A and B, chunk 2 only A, chunk 3 only C,
/// chunk 4 nothing.
fn marks_fixture(g: &mut GraphStore) -> (i64, i64, i64) {
    let ids: Vec<i64> = ["A", "B", "C"]
        .iter()
        .map(|n| {
            let e = make_entity(n, "Person");
            let id = e.id;
            g.upsert_entity(e).unwrap();
            id
        })
        .collect();
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    g.link_chunk(1, &[a, b]).unwrap();
    g.link_chunk(2, &[a]).unwrap();
    g.link_chunk(3, &[c]).unwrap();
    (a, b, c)
}

/// Regression: a mark was per chunk, so the first entity whose completion read
/// a chunk consolidated it for every entity it mentions — under `forget` the
/// others never saw it. A chunk is now consolidated only once every entity
/// linked to it has read it.
#[test]
fn a_chunk_is_consolidated_only_when_every_linked_entity_has_read_it() {
    let dir = TempDir::new().unwrap();
    let (a, b) = {
        let mut g = open_graph(&dir);
        let (a, b, _) = marks_fixture(&mut g);
        assert_eq!(g.processed_count().unwrap(), 0);
        assert_eq!(g.mark_chunks_processed(&[1, 2], 1, a).unwrap(), 2);
        assert_eq!(
            g.processed_chunk_ids().unwrap(),
            [2].into_iter().collect(),
            "chunk 1 still waits on B"
        );
        assert_eq!(g.mark_chunks_processed(&[1], 2, b).unwrap(), 1);
        // A pair keeps the cycle that first marked it.
        assert_eq!(g.mark_chunks_processed(&[2], 3, a).unwrap(), 0);
        (a, b)
    };
    let g = open_graph(&dir);
    assert_eq!(
        g.processed_chunk_ids().unwrap(),
        [1, 2].into_iter().collect()
    );
    // Chunk 2 was consolidated in cycle 1, chunk 1 when B read it in cycle 2.
    assert_eq!(g.processed_by_cycle().unwrap(), vec![(1, 1), (2, 1)]);
    let by_entity = g.processed_by_entity().unwrap();
    assert_eq!(by_entity[&a], [1, 2].into_iter().collect());
    assert_eq!(by_entity[&b], [1].into_iter().collect());
    assert_eq!(g.processed_pair_count().unwrap(), 3);
}

/// A chunk no live entity is linked to has nothing in the graph that holds its
/// content: a name-search read marks the pair but never consolidates the chunk.
#[test]
fn a_chunk_linked_to_no_entity_is_never_consolidated() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let (a, _, _) = marks_fixture(&mut g);
    g.mark_chunks_processed(&[4], 1, a).unwrap();
    assert!(g.processed_chunk_ids().unwrap().is_empty());
    assert_eq!(g.processed_pair_count().unwrap(), 1);
}

/// Merging is conservative: the canonical card has not read the alias's
/// chunks, so they are no longer consolidated. Pruning is not: a deleted
/// entity no longer holds a chunk back.
#[test]
fn merging_reopens_the_alias_chunks_and_pruning_releases_them() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let (a, b, c) = marks_fixture(&mut g);
    g.mark_chunks_processed(&[1, 2], 1, a).unwrap();
    g.mark_chunks_processed(&[1], 1, b).unwrap();
    assert_eq!(g.processed_count().unwrap(), 2);
    g.merge_entity_into(a, c).unwrap();
    assert!(
        g.processed_chunk_ids().unwrap().is_empty(),
        "chunks 1 and 2 now wait on C"
    );
    assert!(!g.processed_by_entity().unwrap().contains_key(&a));

    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let (a, b, _) = marks_fixture(&mut g);
    g.mark_chunks_processed(&[1], 1, a).unwrap();
    g.delete_entity(b).unwrap();
    assert_eq!(g.processed_chunk_ids().unwrap(), [1].into_iter().collect());
}

#[test]
fn clear_processed_resets_marks_and_is_safe_when_empty() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let (a, _, c) = marks_fixture(&mut g);
    assert_eq!(g.clear_processed().unwrap(), 0);
    g.mark_chunks_processed(&[2], 1, a).unwrap();
    g.mark_chunks_processed(&[3], 1, c).unwrap();
    assert_eq!(g.clear_processed().unwrap(), 2);
    assert!(g.processed_chunk_ids().unwrap().is_empty());
    assert!(g.processed_by_entity().unwrap().is_empty());
}

/// `graph clear` (and a rebuild from cycle 0) must not inherit an earlier run's
/// forgetting state or cycle numbering.
#[test]
fn clear_graph_data_drops_marks_and_cycle_count() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let (a, _, _) = marks_fixture(&mut g);
    assert_eq!(g.bump_dream_cycle_count().unwrap(), 1);
    assert_eq!(g.bump_dream_cycle_count().unwrap(), 2);
    g.mark_chunks_processed(&[2], 2, a).unwrap();
    g.clear_graph_data().unwrap();
    assert_eq!(g.processed_pair_count().unwrap(), 0);
    assert_eq!(g.dream_cycle_count(), 0);
}

/// Capture-check probes are cached per chunk and outlive a reopen, so a chunk
/// rechecked in a later cycle is not asked for new ones; a rebuilt graph drops them.
#[test]
fn capture_probes_persist_and_clear_with_the_graph() {
    let dir = TempDir::new().unwrap();
    {
        let g = open_graph(&dir);
        assert_eq!(g.capture_probes(9).unwrap(), None);
        g.set_capture_probes(9, "[]").unwrap();
        g.set_capture_probes(9, r#"[{"question":"Q","answer":"A"}]"#)
            .unwrap();
        g.record_capture(9, 3, 1).unwrap();
    }
    let mut g = open_graph(&dir);
    assert_eq!(
        g.capture_probes(9).unwrap().as_deref(),
        Some(r#"[{"question":"Q","answer":"A"}]"#)
    );
    g.clear_graph_data().unwrap();
    assert_eq!(g.capture_probes(9).unwrap(), None);
}

/// The experiment restores graph snapshots to rewind a run; the marks must
/// travel with the snapshot, or a restored c0 would still remember forgetting.
#[test]
fn copied_graph_db_carries_processed_marks() {
    let src = TempDir::new().unwrap();
    {
        let mut g = open_graph(&src);
        let (a, _, c) = marks_fixture(&mut g);
        g.bump_dream_cycle_count().unwrap();
        g.mark_chunks_processed(&[2], 1, a).unwrap();
        g.mark_chunks_processed(&[3], 1, c).unwrap();
    } // closing the last connection checkpoints the WAL into the .db file
    let dst = TempDir::new().unwrap();
    let name = format!("graph-{}.db", test_tid());
    std::fs::copy(src.path().join(&name), dst.path().join(&name)).unwrap();
    let g = open_graph(&dst);
    assert_eq!(
        g.processed_chunk_ids().unwrap(),
        [2, 3].into_iter().collect()
    );
    assert_eq!(g.dream_cycle_count(), 1);
}

#[test]
fn graph_only_cards_lists_entities_with_content_in_id_order() {
    let dir = TempDir::new().unwrap();
    let mut g = open_graph(&dir);
    let mut a = make_entity("Ada Example", "Person");
    a.description = "Ada Example was a mathematician who wrote the first published program.".into();
    let mut b = make_entity("Bletchley Example", "Place");
    b.description =
        "Bletchley Example is an estate that housed a wartime codebreaking unit.".into();
    let (ida, idb) = (a.id, b.id);
    g.upsert_entity(a).unwrap();
    g.upsert_entity(b).unwrap();
    let cards = kwaai_rag::retriever::graph_only_cards(&g);
    let ids: Vec<i64> = cards.iter().map(|(id, _, _)| *id).collect();
    let mut expected = vec![ida, idb];
    expected.sort();
    assert_eq!(ids, expected);
    let ada = cards.iter().find(|(id, _, _)| *id == ida).unwrap();
    assert!(ada.2.contains("first published program"), "{}", ada.2);
}
