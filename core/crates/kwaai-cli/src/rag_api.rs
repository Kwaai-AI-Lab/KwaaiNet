use crate::config_ext::NodeConfigExt as _;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::response::{IntoResponse, Json};
use axum::routing::{delete, get, post};
use axum::Router;
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use kwaai_rag::{
    bm25::BM25Index,
    embedder::EmbedClient,
    graph::GraphStore,
    ingestion::{ingest_text, IngestConfig},
    meta_store::MetaStore,
    prompt::build_chat_messages,
    retriever::{retrieve_hybrid, RetrieveConfig},
};

use crate::display::*;

#[cfg(feature = "storage")]
use crate::storage_rpc::{
    http_delete_vectors, http_search_vectors, http_upload_vectors, rpc_delete_vectors,
    rpc_search_vectors, rpc_upload_vectors,
};
use kwaai_p2p_daemon::P2PClient;

// ── Shared state ──────────────────────────────────────────────────────────────

struct RagState {
    tenant_id: Uuid,
    /// "local" = in-process StorageDb; "http://..." = HTTP Eve; None = P2P RPC Eve.
    storage_url: Option<String>,
    /// Only set in local mode.
    #[cfg(feature = "storage")]
    local_vs: Option<kwaai_storage::VectorStore>,
    /// Only set in HTTP/RPC mode.
    eve_peer: Option<PeerId>,
    /// Only populated in P2P RPC mode.
    client: Option<Arc<Mutex<P2PClient>>>,
    embed: EmbedClient,
    meta: Arc<MetaStore>,
    /// Persistent keyword index; None means fall back to per-query in-RAM
    /// builds (never wrong, just slower).
    bm25: Option<Arc<BM25Index>>,
    inference_url: String,
    top_k: usize,
    http: reqwest::Client,
    /// Document context line loaded from persisted doc_metadata (if present).
    doc_context: Option<String>,
}

/// Which interfaces `rag serve` binds.
///
/// The routes this server exposes are unauthenticated — ingest, document
/// deletion, search over ingested documents, and OpenAI-compatible chat
/// completions — so the default is loopback, matching what the startup
/// banner has always claimed (`http://localhost:{port}`). Serving other
/// machines (OpenWebUI on another box is the design doc's use case) is an
/// explicit operator choice: set `KWAAI_RAG_BIND_NON_LOOPBACK=1`.
pub fn rag_bind_scope(non_loopback_env: Option<&str>) -> kwaai_rpc::net::Scope {
    match non_loopback_env.map(str::trim) {
        Some(v)
            if v.eq_ignore_ascii_case("1")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes") =>
        {
            kwaai_rpc::net::Scope::Any
        }
        _ => kwaai_rpc::net::Scope::Loopback,
    }
}

pub async fn run(port: u16, inference_url: String, top_k: usize, kb: String) -> Result<()> {
    #[cfg(not(feature = "storage"))]
    bail!("RAG requires the 'storage' feature. Rebuild with: cargo build --features storage");

    #[cfg(feature = "storage")]
    {
        use crate::config::KwaaiNetConfig;

        let cfg = KwaaiNetConfig::load_or_create()?;
        let rag = cfg.get_rag_kb(&kb).cloned().with_context(|| {
            format!("KB '{kb}' not initialised. Run: kwaainet rag init --kb {kb}")
        })?;

        let tenant_id: Uuid = rag.tenant_id.as_deref().context("no tenant_id")?.parse()?;
        let storage_url = rag.storage_url.clone();
        let is_local = storage_url.as_deref() == Some("local");

        let embed = EmbedClient::new(None, Some(rag.embed_model.clone()));
        print_info("Probing embedding model…");
        embed.check_dim_matches(rag.embed_dim).await?;

        let local_vs = if is_local {
            let db = kwaai_storage::StorageDb::open(&rag.data_dir())
                .context("opening local vector store")?;
            Some(kwaai_storage::VectorStore::new(db))
        } else {
            None
        };
        let eve_peer: Option<PeerId> = if !is_local {
            Some(
                rag.eve_peer_id
                    .as_deref()
                    .context("no eve_peer_id")?
                    .parse()?,
            )
        } else {
            None
        };
        let p2p_client = if storage_url.is_none() {
            let (c, _) = crate::vpk::p2p_connect().await?;
            Some(Arc::new(Mutex::new(c)))
        } else {
            None
        };
        let meta = Arc::new(MetaStore::open(&rag.data_dir(), tenant_id)?);

        let bm25 = match BM25Index::open_backfilled(&rag.data_dir(), &meta) {
            Ok(idx) => Some(Arc::new(idx)),
            Err(e) => {
                tracing::warn!("BM25 index unavailable ({e:#}); using in-RAM fallback");
                None
            }
        };

        let doc_context: Option<String> = GraphStore::open(&rag.data_dir(), tenant_id)
            .ok()
            .and_then(|g| {
                let meta = g.get_doc_metadata();
                if meta.is_empty() {
                    return None;
                }
                let schema = kwaai_rag::doc_schema::DocSchema {
                    metadata: meta,
                    document_title: g.get_document_titles().into_iter().next(),
                    ..Default::default()
                };
                schema.context_line()
            });

        let state = Arc::new(RagState {
            tenant_id,
            storage_url,
            local_vs,
            eve_peer,
            client: p2p_client,
            embed,
            meta,
            bm25,
            inference_url: inference_url.clone(),
            top_k,
            http: reqwest::Client::new(),
            doc_context,
        });

        let app = Router::new()
            .route("/v1/models", get(list_models))
            .route("/v1/chat/completions", post(chat_completions))
            .route("/api/ingest", post(api_ingest))
            .route("/api/search", post(api_search))
            .route("/api/docs", get(api_list_docs))
            .route("/api/docs/:name", delete(api_delete_doc))
            .route("/", get(serve_ui))
            .with_state(state);

        print_box_header("RAG Server");
        let scope = rag_bind_scope(std::env::var("KWAAI_RAG_BIND_NON_LOOPBACK").ok().as_deref());
        match scope {
            kwaai_rpc::net::Scope::Loopback => {
                println!("  Listening on http://localhost:{port}");
            }
            kwaai_rpc::net::Scope::Any => {
                println!("  Listening on ALL interfaces, port {port}");
                println!("  WARNING: these endpoints are unauthenticated — every device");
                println!("           on this network can ingest, delete, and read this KB.");
            }
        }
        println!("  Inference:  {inference_url}");
        println!("  Tenant:     {tenant_id}");
        print_separator();

        let ipv6 = crate::config_ext::configured_ipv6_mode();
        let listeners = kwaai_rpc::net::bind_dual_stack(scope, port, ipv6)
            .with_context(|| format!("binding port {port}"))?
            .into_tokio()?;
        kwaai_rpc::net::serve_all(listeners, app).await?;
        Ok(())
    }
}

// ── Route handlers ────────────────────────────────────────────────────────────

#[cfg(test)]
mod bind_scope_tests {
    use super::rag_bind_scope;
    use kwaai_rpc::net::Scope;

    /// F-018: `rag serve` exposed unauthenticated ingest/delete/search to
    /// every interface while the banner said `http://localhost:{port}`.
    /// Loopback unless the operator explicitly opts in; anything that is not
    /// an unambiguous yes leaves it on loopback.
    #[test]
    fn rag_serve_binds_loopback_unless_the_operator_opts_in() {
        let cases: &[(&str, Scope)] = &[
            // Not set at all — the default everyone gets.
            ("unset", Scope::Loopback),
            // Opt-in forms, accepted.
            ("1", Scope::Any),
            ("true", Scope::Any),
            ("TRUE", Scope::Any),
            (" yes ", Scope::Any),
            // Refused — anything not an explicit yes stays on loopback.
            ("", Scope::Loopback),
            ("0", Scope::Loopback),
            ("false", Scope::Loopback),
            ("no", Scope::Loopback),
            ("yess", Scope::Loopback),
            ("garbage", Scope::Loopback),
        ];
        for (label, expected) in cases {
            let env = if *label == "unset" {
                None
            } else {
                Some(*label)
            };
            let got = rag_bind_scope(env);
            assert_eq!(&got, expected, "KWAAI_RAG_BIND_NON_LOOPBACK={label:?}");
        }
    }
}

#[derive(Serialize)]
struct ModelsResponse {
    object: &'static str,
    data: Vec<ModelEntry>,
}

#[derive(Serialize)]
struct ModelEntry {
    id: &'static str,
    object: &'static str,
    owned_by: &'static str,
}

async fn list_models() -> Json<ModelsResponse> {
    Json(ModelsResponse {
        object: "list",
        data: vec![ModelEntry {
            id: "kwaai-rag",
            object: "model",
            owned_by: "kwaai",
        }],
    })
}

#[derive(Deserialize)]
struct ChatRequest {
    messages: Vec<serde_json::Value>,
    #[serde(default = "default_stream")]
    #[allow(dead_code)]
    stream: bool,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    /// When true, include retrieved chunks and latency breakdown in the response.
    #[serde(default)]
    include_sources: bool,
}

fn default_stream() -> bool {
    false
}

async fn chat_completions(
    State(state): State<Arc<RagState>>,
    Json(req): Json<ChatRequest>,
) -> impl IntoResponse {
    match do_chat(&state, req).await {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => {
            let body = serde_json::json!({"error": {"message": e.to_string()}});
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
    }
}

async fn do_chat(state: &RagState, req: ChatRequest) -> Result<serde_json::Value> {
    // Extract last user message.
    let query = req
        .messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content")?.as_str())
        .unwrap_or("")
        .to_string();

    let include_sources = req.include_sources;

    #[cfg(not(feature = "storage"))]
    bail!("storage feature required");

    #[cfg(feature = "storage")]
    {
        let tenant_id = state.tenant_id;
        let eve_peer = state.eve_peer;

        let cfg = RetrieveConfig {
            top_k: state.top_k,
            min_score: 0.0,
            use_sentence_window: false,
            hyde_inference_url: None,
            hyde_model: None,
            hyde_alpha: None,
            bm25: state.bm25.clone(),
            ..Default::default()
        };

        let retrieval_start = std::time::Instant::now();
        let chunks = match state.storage_url.as_deref() {
            Some("local") => {
                let vs = state.local_vs.as_ref().unwrap().clone();
                retrieve_hybrid(&query, &cfg, &state.embed, &state.meta, move |emb, k| {
                    let vs = vs.clone();
                    Box::pin(async move {
                        let raw = vs.search(tenant_id, &emb, k).await?;
                        Ok(raw.into_iter().map(|r| (r.id, r.score)).collect())
                    })
                        as Pin<
                            Box<dyn std::future::Future<Output = Result<Vec<(i64, f64)>>> + Send>,
                        >
                })
                .await?
            }
            Some(_) => {
                let http = state.http.clone();
                let url = state.storage_url.clone().unwrap();
                retrieve_hybrid(&query, &cfg, &state.embed, &state.meta, move |emb, k| {
                    let h = http.clone();
                    let u = url.clone();
                    Box::pin(async move {
                        let raw = http_search_vectors(&h, &u, tenant_id, emb, k).await?;
                        Ok(raw.into_iter().map(|r| (r.id, r.score)).collect())
                    })
                        as Pin<
                            Box<dyn std::future::Future<Output = Result<Vec<(i64, f64)>>> + Send>,
                        >
                })
                .await?
            }
            None => {
                let ep = eve_peer.unwrap();
                let client = state.client.as_ref().unwrap().clone();
                retrieve_hybrid(&query, &cfg, &state.embed, &state.meta, move |emb, k| {
                    let c = client.clone();
                    Box::pin(async move {
                        let guard = c.lock().await;
                        let raw = rpc_search_vectors(&guard, &ep, tenant_id, emb, k).await?;
                        Ok(raw.into_iter().map(|r| (r.id, r.score)).collect())
                    })
                        as Pin<
                            Box<dyn std::future::Future<Output = Result<Vec<(i64, f64)>>> + Send>,
                        >
                })
                .await?
            }
        };
        let retrieval_ms = retrieval_start.elapsed().as_millis() as u64;

        // Build history from prior messages (all but last).
        let history: Vec<kwaai_rag::prompt::ChatMessage> = req
            .messages
            .iter()
            .rev()
            .skip(1) // skip the user message we already extracted
            .rev()
            .filter_map(|m| {
                let role = m.get("role")?.as_str()?.to_string();
                let content = m.get("content")?.as_str()?.to_string();
                Some(kwaai_rag::prompt::ChatMessage { role, content })
            })
            .collect();

        let messages = build_chat_messages(
            &query,
            &chunks,
            &history,
            8192,
            state.doc_context.as_deref(),
        );

        // Forward to shard API.
        let mut payload = serde_json::json!({
            "model": "default",
            "messages": messages,
            "stream": false,
        });
        if let Some(t) = req.temperature {
            payload["temperature"] = serde_json::json!(t);
        }
        if let Some(m) = req.max_tokens {
            payload["max_tokens"] = serde_json::json!(m);
        }

        let generation_start = std::time::Instant::now();
        let resp = state
            .http
            .post(format!("{}/v1/chat/completions", state.inference_url))
            .json(&payload)
            .send()
            .await
            .context("calling shard API")?;
        let mut body: serde_json::Value = resp.json().await.context("parsing shard response")?;
        let generation_ms = generation_start.elapsed().as_millis() as u64;

        if include_sources {
            let sources: Vec<serde_json::Value> = chunks
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "doc": c.chunk_meta.doc_name,
                        "chunk": c.chunk_meta.chunk_index,
                        "score": c.score,
                        "text": c.chunk_meta.text,
                    })
                })
                .collect();
            body["sources"] = serde_json::json!(sources);
            body["usage"] = serde_json::json!({
                "retrieval_ms": retrieval_ms,
                "generation_ms": generation_ms,
            });
        }

        Ok(body)
    }
}

// ── /api/search ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct SearchRequest {
    q: String,
    #[serde(default = "default_top_k")]
    top_k: usize,
    #[serde(default)]
    min_score: f64,
}

fn default_top_k() -> usize {
    5
}

async fn api_search(
    State(state): State<Arc<RagState>>,
    Json(req): Json<SearchRequest>,
) -> impl IntoResponse {
    match do_search(&state, &req.q, req.top_k, req.min_score).await {
        Ok(results) => Json(results).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Pure retrieval — no LLM call. Returns the same JSON shape as `kwaainet rag query --json`.
async fn do_search(
    state: &RagState,
    query: &str,
    top_k: usize,
    min_score: f64,
) -> Result<Vec<serde_json::Value>> {
    #[cfg(not(feature = "storage"))]
    bail!("storage feature required");

    #[cfg(feature = "storage")]
    {
        use kwaai_rag::retriever::RetrieveConfig;
        let tenant_id = state.tenant_id;
        let cfg = RetrieveConfig {
            top_k,
            min_score,
            use_sentence_window: false,
            hyde_inference_url: None,
            hyde_model: None,
            hyde_alpha: None,
            bm25: state.bm25.clone(),
            ..Default::default()
        };
        let chunks = match state.storage_url.as_deref() {
            Some("local") => {
                let vs = state.local_vs.as_ref().unwrap().clone();
                retrieve_hybrid(query, &cfg, &state.embed, &state.meta, move |emb, k| {
                    let vs = vs.clone();
                    Box::pin(async move {
                        let raw = vs.search(tenant_id, &emb, k).await?;
                        Ok(raw.into_iter().map(|r| (r.id, r.score)).collect())
                    })
                        as Pin<
                            Box<dyn std::future::Future<Output = Result<Vec<(i64, f64)>>> + Send>,
                        >
                })
                .await?
            }
            Some(_) => {
                let http = state.http.clone();
                let url = state.storage_url.clone().unwrap();
                retrieve_hybrid(query, &cfg, &state.embed, &state.meta, move |emb, k| {
                    let h = http.clone();
                    let u = url.clone();
                    Box::pin(async move {
                        let raw = http_search_vectors(&h, &u, tenant_id, emb, k).await?;
                        Ok(raw.into_iter().map(|r| (r.id, r.score)).collect())
                    })
                        as Pin<
                            Box<dyn std::future::Future<Output = Result<Vec<(i64, f64)>>> + Send>,
                        >
                })
                .await?
            }
            None => {
                let ep = state.eve_peer.unwrap();
                let client = state.client.as_ref().unwrap().clone();
                retrieve_hybrid(query, &cfg, &state.embed, &state.meta, move |emb, k| {
                    let c = client.clone();
                    Box::pin(async move {
                        let guard = c.lock().await;
                        let raw = rpc_search_vectors(&guard, &ep, tenant_id, emb, k).await?;
                        Ok(raw.into_iter().map(|r| (r.id, r.score)).collect())
                    })
                        as Pin<
                            Box<dyn std::future::Future<Output = Result<Vec<(i64, f64)>>> + Send>,
                        >
                })
                .await?
            }
        };
        Ok(chunks
            .iter()
            .enumerate()
            .map(|(i, r)| {
                serde_json::json!({
                    "rank": i + 1,
                    "score": r.score,
                    "doc": r.chunk_meta.doc_name,
                    "chunk": r.chunk_meta.chunk_index,
                    "text": r.chunk_meta.text,
                })
            })
            .collect())
    }
}

#[derive(Serialize)]
struct DocsResponse {
    docs: Vec<String>,
}

async fn api_list_docs(State(state): State<Arc<RagState>>) -> impl IntoResponse {
    match state.meta.list_docs() {
        Ok(docs) => Json(DocsResponse { docs }).into_response(),
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn api_delete_doc(
    State(state): State<Arc<RagState>>,
    AxumPath(name): AxumPath<String>,
) -> impl IntoResponse {
    #[cfg(not(feature = "storage"))]
    return (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        "storage feature required",
    )
        .into_response();

    #[cfg(feature = "storage")]
    {
        let ids = match state.meta.delete_doc(&name) {
            Ok(ids) => ids,
            Err(e) => {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                    .into_response()
            }
        };
        if ids.is_empty() {
            return (axum::http::StatusCode::NOT_FOUND, "document not found").into_response();
        }
        // Best-effort: on failure the count drift makes the next
        // open_backfilled rebuild the index without the deleted doc.
        if let Some(ref idx) = state.bm25 {
            let _ = idx.delete_doc(&name);
        }
        match state.storage_url.as_deref() {
            Some("local") => {
                if let Some(ref vs) = state.local_vs {
                    let _ = vs.delete(state.tenant_id, &ids).await;
                }
            }
            Some(_) => {
                let url = state.storage_url.as_deref().unwrap();
                let _ = http_delete_vectors(&state.http, url, state.tenant_id, ids.clone()).await;
            }
            None => {
                let client = state.client.as_ref().unwrap().lock().await;
                let _ = rpc_delete_vectors(
                    &client,
                    &state.eve_peer.unwrap(),
                    state.tenant_id,
                    ids.clone(),
                )
                .await;
            }
        }
        Json(serde_json::json!({"deleted": ids.len()})).into_response()
    }
}

async fn api_ingest(
    State(state): State<Arc<RagState>>,
    mut multipart: Multipart,
) -> impl IntoResponse {
    #[cfg(not(feature = "storage"))]
    return (
        axum::http::StatusCode::NOT_IMPLEMENTED,
        "storage feature required",
    )
        .into_response();

    #[cfg(feature = "storage")]
    {
        if let Ok(Some(field)) = multipart.next_field().await {
            let doc_name = field.file_name().unwrap_or("upload.txt").to_string();
            let bytes = match field.bytes().await {
                Ok(b) => b,
                Err(e) => {
                    return (axum::http::StatusCode::BAD_REQUEST, e.to_string()).into_response()
                }
            };
            let text = match String::from_utf8(bytes.to_vec()) {
                Ok(t) => t,
                Err(_) => {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        "file must be valid UTF-8",
                    )
                        .into_response()
                }
            };

            let tenant_id = state.tenant_id;
            let meta = state.meta.clone();
            let mut cfg = IngestConfig::new(state.embed.clone());
            cfg.bm25 = state.bm25.clone();

            let result = match state.storage_url.as_deref() {
                Some("local") => {
                    let vs = Arc::new(state.local_vs.as_ref().unwrap().clone());
                    ingest_text(
                        &cfg,
                        &meta,
                        &doc_name,
                        &text,
                        move |vectors| {
                            let vs = vs.clone();
                            Box::pin(async move { vs.upload(tenant_id, &vectors).await })
                                as Pin<Box<dyn std::future::Future<Output = Result<usize>> + Send>>
                        },
                        None::<fn(usize, usize)>,
                    )
                    .await
                }
                Some(_) => {
                    let http = state.http.clone();
                    let url = state.storage_url.clone().unwrap();
                    ingest_text(
                        &cfg,
                        &meta,
                        &doc_name,
                        &text,
                        move |vectors| {
                            let h = http.clone();
                            let u = url.clone();
                            Box::pin(async move {
                                http_upload_vectors(&h, &u, tenant_id, vectors).await
                            })
                                as Pin<Box<dyn std::future::Future<Output = Result<usize>> + Send>>
                        },
                        None::<fn(usize, usize)>,
                    )
                    .await
                }
                None => {
                    let ep = state.eve_peer.unwrap();
                    let client = state.client.as_ref().unwrap().clone();
                    ingest_text(
                        &cfg,
                        &meta,
                        &doc_name,
                        &text,
                        move |vectors| {
                            let c = client.clone();
                            Box::pin(async move {
                                let guard = c.lock().await;
                                rpc_upload_vectors(&guard, &ep, tenant_id, vectors).await
                            })
                                as Pin<Box<dyn std::future::Future<Output = Result<usize>> + Send>>
                        },
                        None::<fn(usize, usize)>,
                    )
                    .await
                }
            };

            match result {
                Ok(r) => {
                    return Json(serde_json::json!({
                        "doc_name": doc_name,
                        "chunks": r.chunks_ingested,
                        "vectors": r.vectors_uploaded,
                    }))
                    .into_response()
                }
                Err(e) => {
                    return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
                        .into_response()
                }
            }
        }
        (axum::http::StatusCode::BAD_REQUEST, "no file in multipart").into_response()
    }
}

async fn serve_ui() -> impl IntoResponse {
    (
        axum::http::StatusCode::OK,
        [("content-type", "text/html; charset=utf-8")],
        RAG_UI_HTML,
    )
}

// Minimal embedded UI.
const RAG_UI_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>KwaaiNet RAG</title>
<style>
  body { font-family: system-ui, sans-serif; max-width: 800px; margin: 40px auto; padding: 0 20px; background: #0d1117; color: #c9d1d9; }
  h1 { color: #58a6ff; }
  textarea, input[type=text] { width: 100%; background: #161b22; color: #c9d1d9; border: 1px solid #30363d; border-radius: 6px; padding: 8px; font-size: 14px; }
  button { background: #238636; color: #fff; border: none; border-radius: 6px; padding: 8px 16px; cursor: pointer; margin: 4px 2px; }
  button:hover { background: #2ea043; }
  #chat { border: 1px solid #30363d; border-radius: 6px; padding: 12px; min-height: 300px; margin: 12px 0; white-space: pre-wrap; font-size: 14px; }
  .user { color: #58a6ff; } .assistant { color: #3fb950; }
  #upload-status { color: #3fb950; margin: 8px 0; font-size: 13px; }
  #docs-list { margin: 8px 0; font-size: 13px; }
</style>
</head>
<body>
<h1>KwaaiNet RAG</h1>

<h3>Upload Document</h3>
<input type="file" id="file-input" accept=".txt,.md">
<button onclick="uploadFile()">Ingest</button>
<div id="upload-status"></div>

<h3>Documents</h3>
<button onclick="loadDocs()">Refresh</button>
<div id="docs-list"></div>

<h3>Chat</h3>
<div id="chat"></div>
<textarea id="query" rows="2" placeholder="Ask a question…"></textarea>
<button onclick="sendChat()">Send</button>
<button onclick="document.getElementById('chat').textContent=''">Clear</button>

<script>
let history = [];

async function uploadFile() {
  const file = document.getElementById('file-input').files[0];
  if (!file) return alert('Select a file first');
  const fd = new FormData(); fd.append('file', file, file.name);
  const status = document.getElementById('upload-status');
  status.textContent = 'Uploading…';
  try {
    const r = await fetch('/api/ingest', { method: 'POST', body: fd });
    const j = await r.json();
    status.textContent = `✓ Ingested ${j.chunks} chunks from "${j.doc_name}"`;
    loadDocs();
  } catch(e) { status.textContent = '✗ ' + e; }
}

async function loadDocs() {
  const r = await fetch('/api/docs');
  const j = await r.json();
  const el = document.getElementById('docs-list');
  el.textContent = j.docs.length ? j.docs.map(d => '• ' + d).join('\n') : 'No documents ingested yet.';
}

async function sendChat() {
  const q = document.getElementById('query').value.trim();
  if (!q) return;
  const chat = document.getElementById('chat');
  chat.innerHTML += `<span class="user">You: ${q}\n</span>`;
  history.push({ role: 'user', content: q });
  document.getElementById('query').value = '';

  try {
    const r = await fetch('/v1/chat/completions', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ model: 'kwaai-rag', messages: history, stream: false })
    });
    const j = await r.json();
    const answer = j.choices?.[0]?.message?.content ?? JSON.stringify(j);
    chat.innerHTML += `<span class="assistant">Assistant: ${answer}\n\n</span>`;
    history.push({ role: 'assistant', content: answer });
    chat.scrollTop = chat.scrollHeight;
  } catch(e) { chat.innerHTML += `<span style="color:#f85149">Error: ${e}\n</span>`; }
}

document.getElementById('query').addEventListener('keydown', e => {
  if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendChat(); }
});

loadDocs();
</script>
</body>
</html>"#;
