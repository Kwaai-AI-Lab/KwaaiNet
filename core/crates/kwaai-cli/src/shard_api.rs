//! OpenAI-compatible HTTP API backed by KwaaiNet distributed shard inference.
//!
//! `kwaainet shard api --port 8080`
//!
//! Endpoints:
//!   GET  /v1/models
//!   POST /v1/chat/completions   (per-token SSE streaming + non-streaming)
//!   POST /v1/completions        (per-token SSE streaming + non-streaming)
//!
//! Each request is one `ShardRun` on the local daemon's gRPC API (#316 T3):
//! discovery, routing, retries and tokenization happen there, in the same
//! code that serves `kwaainet shard run` and the GUI. This server holds no
//! connection to the node between requests.

use anyhow::Result;
use axum::{
    extract::State,
    http::StatusCode,
    response::{
        sse::{Event, Sse},
        IntoResponse, Json, Response,
    },
    routing::{get, post},
    Router,
};
use futures::stream::{self, StreamExt as _};
use kwaai_rpc::v1::{client_frame, server_frame, ChatTurn, ShardRunRequest};
#[cfg(feature = "llama-cpp")]
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::{convert::Infallible, sync::Arc};

use crate::cli::ShardApiArgs;
use crate::config::KwaaiNetConfig;
#[cfg(feature = "llama-cpp")]
use crate::config::LocalRoute;
use crate::display::*;
use crate::rpc_client::RpcClient;
use crate::shard_cmd::{load_circuit_by_id, BlockServerEntry};

// ── llama.cpp fast path (macOS Metal acceleration) ──────────────────────────

/// Holds a pre-loaded llama.cpp model for reuse across requests.
#[cfg(feature = "llama-cpp")]
pub(crate) struct LlamaModelHolder {
    pub backend: llama_cpp_2::llama_backend::LlamaBackend,
    pub model: llama_cpp_2::model::LlamaModel,
}

// LlamaModel is Send+Sync; LlamaBackend is an empty struct (init guard).
// We only read the model from spawn_blocking threads via shared reference.
#[cfg(feature = "llama-cpp")]
unsafe impl Send for LlamaModelHolder {}
#[cfg(feature = "llama-cpp")]
unsafe impl Sync for LlamaModelHolder {}

// ── Shared server state ───────────────────────────────────────────────────────

pub(crate) struct AppState {
    /// Where the node's gRPC API is: this process's KWAAINET_HOME in
    /// production, a stand-in daemon in a test.
    locator: crate::rpc_client::Locator,
    model_id: String,
    default_temp: f32,
    /// What every request's `ShardRun` carries besides its own prompt and
    /// sampling: `--model`, `--total-blocks`, `--circuit`, `--name-filter`,
    /// `--peer` and `--model-path`, unset where the flag was not given.
    run_template: ShardRunRequest,
    /// When set, use llama.cpp GPU inference instead of P2P chain.
    /// Only populated when: llama-cpp feature + all blocks local + GGUF available.
    #[cfg(feature = "llama-cpp")]
    llama_model: Option<Arc<LlamaModelHolder>>,
}

// ── OpenAI request types ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ChatRequest {
    #[allow(dead_code)]
    model: String,
    messages: Vec<ChatMsg>,
    #[serde(default)]
    stream: bool,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct CompletionRequest {
    #[allow(dead_code)]
    model: String,
    prompt: String,
    #[serde(default)]
    stream: bool,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct ChatMsg {
    role: String,
    content: String,
}

// ── OpenAI response types ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct ModelsResponse {
    object: &'static str,
    data: Vec<ModelObject>,
}

#[derive(Serialize)]
struct ModelObject {
    id: String,
    object: &'static str,
    created: u64,
    owned_by: &'static str,
}

#[derive(Serialize)]
struct ChatCompletionResponse {
    id: String,
    object: &'static str,
    created: u64,
    model: String,
    choices: Vec<ChatChoice>,
    usage: Usage,
}

#[derive(Serialize)]
struct ChatChoice {
    index: u32,
    message: ChatMsg,
    finish_reason: &'static str,
}

#[derive(Serialize)]
struct ChatChunk {
    id: String,
    object: &'static str,
    created: u64,
    model: String,
    choices: Vec<ChunkChoice>,
}

#[derive(Serialize)]
struct ChunkChoice {
    index: u32,
    delta: Delta,
    finish_reason: Option<&'static str>,
}

#[derive(Serialize)]
struct Delta {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
}

#[derive(Serialize)]
struct CompletionResponse {
    id: String,
    object: &'static str,
    created: u64,
    model: String,
    choices: Vec<CompletionChoice>,
    usage: Usage,
}

#[derive(Serialize)]
struct CompletionChoice {
    text: String,
    index: u32,
    finish_reason: &'static str,
}

#[derive(Serialize)]
struct Usage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
}

// ── Inference via the daemon ──────────────────────────────────────────────────

/// What a request asks the model for.
enum Prompt {
    /// A conversation, templated by the daemon for the model it runs.
    Chat(Vec<ChatMsg>),
    /// Plain text to continue, sent untemplated.
    Raw(String),
}

/// Sampling and length for one request.
struct Sampling {
    max_tokens: usize,
    temperature: f32,
    top_k: usize,
    top_p: f32,
}

/// An OpenAI message list as the alternating conversation the node accepts
/// (an optional leading system turn, then user/assistant turns in turn).
///
/// OpenAI clients send more than that: `developer` for the system prompt,
/// several system messages, `tool` results, or two user messages in a row.
/// The old in-process server templated anything, so these keep working:
/// system and developer messages merge into one leading system turn, any
/// other non-assistant role counts as the user, consecutive turns of one
/// role merge, and assistant turns before the first user turn are dropped.
/// A list that still ends on the assistant is left for the node to refuse.
fn conversation(messages: &[ChatMsg]) -> Vec<ChatTurn> {
    let join = |a: &mut String, b: &str| {
        if !a.is_empty() {
            a.push_str("\n\n");
        }
        a.push_str(b);
    };
    let mut system = String::new();
    let mut turns: Vec<ChatTurn> = Vec::new();
    for m in messages {
        let role = match m.role.as_str() {
            "system" | "developer" => {
                join(&mut system, &m.content);
                continue;
            }
            "assistant" => "assistant",
            _ => "user",
        };
        match turns.last_mut() {
            Some(t) if t.role == role => join(&mut t.content, &m.content),
            None if role == "assistant" => {}
            _ => turns.push(ChatTurn {
                role: role.to_string(),
                content: m.content.clone(),
            }),
        }
    }
    if !system.is_empty() {
        turns.insert(
            0,
            ChatTurn {
                role: "system".to_string(),
                content: system,
            },
        );
    }
    turns
}

/// The `ShardRun` for one request: the server's template plus this request's
/// prompt and sampling.
fn shard_run_request(state: &AppState, prompt: &Prompt, s: &Sampling) -> ShardRunRequest {
    let mut req = state.run_template.clone();
    match prompt {
        Prompt::Chat(messages) => {
            req.messages = conversation(messages);
            // An older daemon ignores `messages` and answers role/content.
            if let Some(last) = messages.iter().rev().find(|m| m.role == "user") {
                req.role = "user".into();
                req.content = last.content.clone();
            }
        }
        Prompt::Raw(text) => {
            req.role = "user".into();
            req.content = text.clone();
            req.raw_prompt = true;
        }
    }
    req.max_tokens = Some(u32::try_from(s.max_tokens).unwrap_or(u32::MAX));
    req.temperature = Some(s.temperature);
    req.top_k = Some(u32::try_from(s.top_k).unwrap_or(u32::MAX));
    req.top_p = Some(s.top_p);
    req
}

/// Run one request as a `ShardRun` on the daemon, sending each generated
/// piece via `tx`. A client that goes away cancels the run.
async fn run_inference(
    state: Arc<AppState>,
    prompt: Prompt,
    sampling: Sampling,
    tx: tokio::sync::mpsc::Sender<Piece>,
) {
    let req = shard_run_request(&state, &prompt, &sampling);
    let mut client = match RpcClient::connect_with(&state.locator).await {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Piece::Error(e.to_string())).await;
            return;
        }
    };
    let mut op = match client.open(client_frame::Body::ShardRun(req)).await {
        Ok(op) => op,
        Err(e) => {
            let _ = tx.send(Piece::Error(e.to_string())).await;
            return;
        }
    };
    loop {
        let reply = tokio::select! {
            reply = op.next() => reply,
            // The HTTP client hung up: stop the run rather than generate
            // for nobody.
            _ = tx.closed() => {
                op.cancel(std::time::Duration::from_secs(3)).await;
                return;
            }
        };
        match reply {
            Ok(Some(server_frame::Body::Token(t))) if !t.done && !t.text.is_empty() => {
                if tx.send(Piece::Text(t.text)).await.is_err() {
                    op.cancel(std::time::Duration::from_secs(3)).await;
                    return;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                let piece = match e {
                    crate::rpc_client::RpcError::Op {
                        code: kwaai_rpc::v1::error::Code::InvalidArgument,
                        ..
                    } => Piece::Rejected(e.to_string()),
                    e => Piece::Error(e.to_string()),
                };
                let _ = tx.send(piece).await;
                return;
            }
        }
    }
    // tx dropped here → channel closes → SSE stream ends
}

// ── llama.cpp local fast path ────────────────────────────────────────────────

#[cfg(feature = "llama-cpp")]
async fn run_inference_local(
    holder: Arc<LlamaModelHolder>,
    prompt: String,
    s: Sampling,
    tx: tokio::sync::mpsc::Sender<Piece>,
) {
    let Sampling {
        max_tokens,
        temperature,
        top_k,
        top_p,
    } = s;
    let err_tx = tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::llama_local::run_inference_streaming(
            &holder.backend,
            &holder.model,
            &prompt,
            max_tokens,
            temperature,
            top_k,
            top_p,
            |piece| tx.blocking_send(Piece::Text(piece)).is_ok(),
        )
    })
    .await;

    let failure = match result {
        Ok(Ok(_)) => return,
        Ok(Err(e)) => format!("llama.cpp inference error: {e}"),
        Err(e) => format!("llama.cpp inference panicked: {e}"),
    };
    tracing::error!("{failure}");
    let _ = err_tx.send(Piece::Error(failure)).await;
}

/// The Llama 3 chat template the llama.cpp fast path has always used; the
/// daemon path templates for the model it actually runs.
#[cfg(feature = "llama-cpp")]
fn build_prompt(messages: &[ChatMsg]) -> String {
    let mut s = String::from("<|begin_of_text|>");
    for msg in messages {
        s.push_str(&format!(
            "<|start_header_id|>{}<|end_header_id|>\n\n{}<|eot_id|>",
            msg.role, msg.content
        ));
    }
    s.push_str("<|start_header_id|>assistant<|end_header_id|>\n\n");
    s
}

/// Spawn the appropriate inference backend for a request.
fn spawn_inference(
    state: Arc<AppState>,
    prompt: Prompt,
    sampling: Sampling,
    tx: tokio::sync::mpsc::Sender<Piece>,
) {
    #[cfg(feature = "llama-cpp")]
    if let Some(ref holder) = state.llama_model {
        let holder = holder.clone();
        let text = match prompt {
            Prompt::Chat(messages) => build_prompt(&messages),
            Prompt::Raw(text) => text,
        };
        tokio::spawn(async move {
            run_inference_local(holder, text, sampling, tx).await;
        });
        return;
    }

    tokio::spawn(async move {
        run_inference(state, prompt, sampling, tx).await;
    });
}

// ── Handlers ──────────────────────────────────────────────────────────────────

async fn list_models(State(state): State<Arc<AppState>>) -> Json<ModelsResponse> {
    Json(ModelsResponse {
        object: "list",
        data: vec![ModelObject {
            id: state.model_id.clone(),
            object: "model",
            created: unix_now(),
            owned_by: "kwaai",
        }],
    })
}

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ChatRequest>,
) -> Response {
    let model_id = state.model_id.clone();
    let sampling = Sampling {
        max_tokens: req.max_tokens.unwrap_or(200) as usize,
        temperature: req.temperature.unwrap_or(state.default_temp),
        top_k: req.top_k.unwrap_or(0) as usize,
        top_p: req.top_p.unwrap_or(1.0),
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<Piece>(512);
    spawn_inference(state, Prompt::Chat(req.messages), sampling, tx);

    if req.stream {
        make_chat_sse(rx, model_id)
    } else {
        collect_chat(rx, model_id).await
    }
}

async fn completions(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CompletionRequest>,
) -> Response {
    let model_id = state.model_id.clone();
    let sampling = Sampling {
        max_tokens: req.max_tokens.unwrap_or(200) as usize,
        temperature: req.temperature.unwrap_or(state.default_temp),
        top_k: req.top_k.unwrap_or(0) as usize,
        top_p: req.top_p.unwrap_or(1.0),
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<Piece>(512);
    spawn_inference(state, Prompt::Raw(req.prompt), sampling, tx);

    if req.stream {
        make_completion_sse(rx, model_id)
    } else {
        collect_completion(rx, model_id).await
    }
}

// ── Generated output ──────────────────────────────────────────────────────────

/// What the inference task sends the response builder: generated text, or the
/// failure that ended generation. Failures used to be sent as text, so a client
/// got HTTP 200 with `[inference error: …]` as the model's answer (#297).
#[derive(Debug)]
enum Piece {
    Text(String),
    Error(String),
    /// The node refused the request itself (INVALID_ARGUMENT): the caller's
    /// fault, so a 400 rather than a 503.
    Rejected(String),
}

/// OpenAI's error shape, so clients surface the message as an error.
fn error_body(message: &str) -> serde_json::Value {
    serde_json::json!({
        "error": { "message": message, "type": "server_error", "code": "inference_failed" }
    })
}

/// A non-streaming request that failed: 503, whatever was generated before the
/// failure is dropped — a truncated answer must not read as a complete one.
fn error_response((status, message): (StatusCode, String)) -> Response {
    let mut body = error_body(&message);
    if status == StatusCode::BAD_REQUEST {
        body["error"]["type"] = "invalid_request_error".into();
        body["error"]["code"] = "invalid_request".into();
    }
    (status, Json(body)).into_response()
}

/// Gather a non-streaming request's output, or the failure that ended it.
async fn collect_text(
    rx: &mut tokio::sync::mpsc::Receiver<Piece>,
) -> Result<String, (StatusCode, String)> {
    let mut text = String::new();
    while let Some(piece) = rx.recv().await {
        match piece {
            Piece::Text(t) => text.push_str(&t),
            Piece::Error(e) => return Err((StatusCode::SERVICE_UNAVAILABLE, e)),
            Piece::Rejected(e) => return Err((StatusCode::BAD_REQUEST, e)),
        }
    }
    Ok(text)
}

/// A streamed failure: the status line has already gone out as 200, so the
/// error travels as its own event, in OpenAI's shape, before `[DONE]`.
fn error_event(message: &str) -> Event {
    Event::default().data(error_body(message).to_string())
}

// ── SSE helpers ───────────────────────────────────────────────────────────────

/// State threaded through `stream::unfold` for SSE.
struct SseCtx {
    rx: tokio::sync::mpsc::Receiver<Piece>,
    id: String,
    model_id: String,
    created: u64,
}

fn make_chat_sse(rx: tokio::sync::mpsc::Receiver<Piece>, model_id: String) -> Response {
    let ctx = SseCtx {
        rx,
        id: make_id("chatcmpl"),
        model_id,
        created: unix_now(),
    };

    let token_stream = stream::unfold(ctx, |mut ctx| async move {
        ctx.rx.recv().await.map(|piece| {
            let piece = match piece {
                Piece::Text(t) => t,
                Piece::Error(e) | Piece::Rejected(e) => return (Ok(error_event(&e)), ctx),
            };
            let chunk = ChatChunk {
                id: ctx.id.clone(),
                object: "chat.completion.chunk",
                created: ctx.created,
                model: ctx.model_id.clone(),
                choices: vec![ChunkChoice {
                    index: 0,
                    delta: Delta {
                        role: None,
                        content: Some(piece),
                    },
                    finish_reason: None,
                }],
            };
            let data = serde_json::to_string(&chunk).unwrap_or_default();
            let event: Result<Event, Infallible> = Ok(Event::default().data(data));
            (event, ctx)
        })
    });

    let done = stream::once(async { Ok::<Event, Infallible>(Event::default().data("[DONE]")) });

    Sse::new(token_stream.chain(done)).into_response()
}

fn make_completion_sse(rx: tokio::sync::mpsc::Receiver<Piece>, model_id: String) -> Response {
    let ctx = SseCtx {
        rx,
        id: make_id("cmpl"),
        model_id,
        created: unix_now(),
    };

    let token_stream = stream::unfold(ctx, |mut ctx| async move {
        ctx.rx.recv().await.map(|piece| {
            let piece = match piece {
                Piece::Text(t) => t,
                Piece::Error(e) | Piece::Rejected(e) => return (Ok(error_event(&e)), ctx),
            };
            let data = serde_json::json!({
                "id":      ctx.id,
                "object":  "text_completion",
                "created": ctx.created,
                "model":   ctx.model_id,
                "choices": [{ "text": piece, "index": 0, "finish_reason": null }],
            })
            .to_string();
            let event: Result<Event, Infallible> = Ok(Event::default().data(data));
            (event, ctx)
        })
    });

    let done = stream::once(async { Ok::<Event, Infallible>(Event::default().data("[DONE]")) });

    Sse::new(token_stream.chain(done)).into_response()
}

async fn collect_chat(mut rx: tokio::sync::mpsc::Receiver<Piece>, model_id: String) -> Response {
    let text = match collect_text(&mut rx).await {
        Ok(t) => t,
        Err(e) => return error_response(e),
    };
    let n = estimate_tokens(&text);
    Json(ChatCompletionResponse {
        id: make_id("chatcmpl"),
        object: "chat.completion",
        created: unix_now(),
        model: model_id,
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMsg {
                role: "assistant".into(),
                content: text,
            },
            finish_reason: "stop",
        }],
        usage: Usage {
            prompt_tokens: 0,
            completion_tokens: n,
            total_tokens: n,
        },
    })
    .into_response()
}

async fn collect_completion(
    mut rx: tokio::sync::mpsc::Receiver<Piece>,
    model_id: String,
) -> Response {
    let text = match collect_text(&mut rx).await {
        Ok(t) => t,
        Err(e) => return error_response(e),
    };
    let n = estimate_tokens(&text);
    Json(CompletionResponse {
        id: make_id("cmpl"),
        object: "text_completion",
        created: unix_now(),
        model: model_id,
        choices: vec![CompletionChoice {
            text,
            index: 0,
            finish_reason: "stop",
        }],
        usage: Usage {
            prompt_tokens: 0,
            completion_tokens: n,
            total_tokens: n,
        },
    })
    .into_response()
}

// ── Utilities ─────────────────────────────────────────────────────────────────

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn make_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!("{}-{}{:05}", prefix, unix_now(), nanos % 100_000)
}

fn estimate_tokens(text: &str) -> u32 {
    ((text.len() as u32) / 4).max(1)
}

// ── llama.cpp GGUF detection ─────────────────────────────────────────────────

/// Detect whether we can use llama.cpp for full-model local inference.
///
/// Returns `Some(path)` when: all blocks are hosted by our peer AND a GGUF
/// model file is available (via CLI args, Ollama, or ~/.kwaainet/models/).
/// `shard.local_route: never` rules out auto-detection; an explicit
/// `--gguf-path` or `--ollama-model` still wins, with a warning.
#[cfg(feature = "llama-cpp")]
fn detect_gguf_path(
    chain: &[BlockServerEntry],
    total_blocks: usize,
    our_peer_id: &PeerId,
    args: &ShardApiArgs,
    model_ref: &str,
    local_route: LocalRoute,
) -> Option<std::path::PathBuf> {
    let never = local_route == LocalRoute::Never;
    let overrides = |flag: &str| {
        if never {
            print_warning(&format!(
                "{flag} overrides shard.local_route: never — running the model on this node"
            ));
        }
    };
    // Explicit --gguf-path always wins (user override, skip coverage check)
    if let Some(ref p) = args.gguf_path {
        if p.exists() {
            overrides("--gguf-path");
            return Some(p.clone());
        }
    }

    // Explicit --ollama-model also overrides coverage check
    if let Some(ref name) = args.ollama_model {
        if let Ok(path) = crate::ollama::resolve_model_blob(name) {
            overrides("--ollama-model");
            return Some(path);
        }
    }

    if never {
        print_info("shard.local_route: never — not running the model on this node");
        return None;
    }

    // For auto-detection, require our own entries alone to cover every block.
    let ours: Vec<BlockServerEntry> = chain
        .iter()
        .filter(|e| e.peer_id == *our_peer_id)
        .cloned()
        .collect();
    let none = std::collections::HashSet::new();
    let covers_all = crate::shard_cmd::build_pinned_path_ranked(
        &ours,
        total_blocks,
        &none,
        &none,
        Some((our_peer_id, LocalRoute::Neutral)),
    )
    .is_ok();

    if !covers_all {
        return None;
    }

    // Auto-detect via Ollama (try the config model name)
    if let Ok(path) = crate::ollama::resolve_model_blob(model_ref) {
        return Some(path);
    }

    // Scan ~/.kwaainet/models/ for a matching .gguf file
    if let Some(home) = dirs::home_dir() {
        let models_dir = home.join(".kwaainet/models");
        if models_dir.is_dir() {
            let base = model_ref
                .split('/')
                .last()
                .unwrap_or(model_ref)
                .to_lowercase();
            if let Ok(entries) = std::fs::read_dir(&models_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if name.ends_with(".gguf") && name.contains(&base) {
                        return Some(entry.path());
                    }
                }
            }
        }
    }

    None
}

/// The OpenAI-compatible routes over `state`. Split out so a test can serve
/// them against a stand-in daemon without the startup discovery.
pub(crate) fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/completions", post(completions))
        .with_state(state)
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub async fn run(args: ShardApiArgs) -> Result<()> {
    // Guard before any expensive work (DHT discovery)
    if crate::daemon::port_in_use(args.port, crate::net::configured_ipv6_mode()) {
        print_warning(&format!(
            "Port {} is already in use — shard API may already be running.",
            args.port
        ));
        print_info("Stop it: Ctrl-C on the existing process");
        print_separator();
        return Ok(());
    }

    let cfg = KwaaiNetConfig::load_or_create()?;
    let model_ref = args.model.as_deref().unwrap_or(&cfg.model).to_string();
    let dht_prefix = match &cfg.model_dht_prefix {
        Some(p) => p.clone(),
        None => {
            let base = model_ref.split('/').next_back().unwrap_or(&model_ref);
            base.replace('.', "-")
        }
    };
    let total_blocks = args
        .total_blocks
        .unwrap_or_else(|| cfg.model_total_blocks() as usize);

    // The node runs every request; with none there is nothing to serve.
    let mut client = crate::shard_client::connect_or_explain().await?;

    print_box_header("🌐 KwaaiNet Shard API");
    println!("  Model:        {}", model_ref);
    println!("  DHT prefix:   {}", dht_prefix);
    println!("  Total blocks: {}", total_blocks);
    println!("  Port:         {}", args.port);
    println!();

    // What the network looks like now. Informational, and the input to the
    // llama.cpp check: every request discovers afresh in the daemon (or
    // routes over the circuit it names).
    let chain: Vec<BlockServerEntry> = if let Some(ref circuit_id) = args.circuit {
        let circuit = load_circuit_by_id(circuit_id)?;
        let entries: Vec<BlockServerEntry> =
            circuit.chain.iter().filter_map(|e| e.to_entry()).collect();
        if entries.is_empty() {
            return Err(anyhow::anyhow!(
                "Circuit '{}' loaded but contains no usable entries",
                circuit_id
            ));
        }
        println!(
            "  Circuit:      {} ({} nodes, skipping DHT)",
            circuit.id,
            entries.len()
        );
        entries
    } else {
        use std::io::Write as _;
        print!("  Discovering block circuit…");
        std::io::stdout().flush().ok();
        let update = client
            .block_coverage(Some(&dht_prefix), Some(total_blocks as u32))
            .await
            .map_err(crate::rpc_client::fail)?;
        let discovered: Vec<BlockServerEntry> = update
            .peers
            .iter()
            .filter_map(crate::shard_client::entry_from_peer)
            .collect();
        if discovered.is_empty() {
            println!("no nodes found");
            println!();
            print_warning("No block servers found — start serving first: kwaainet shard serve");
            print_separator();
            return Ok(());
        }
        println!("{} node(s)", discovered.len());
        discovered
    };

    // Apply --name-filter (substring match on public_name).
    let chain = if let Some(ref f) = args.name_filter {
        let filtered: Vec<_> = chain
            .into_iter()
            .filter(|e| e.public_name.contains(f.as_str()))
            .collect();
        if filtered.is_empty() {
            return Err(anyhow::anyhow!(
                "--name-filter '{}' matched no block servers",
                f
            ));
        }
        println!("  Name filter:  '{}' → {} nodes", f, filtered.len());
        filtered
    } else {
        chain
    };

    // Apply --peer (pin to a single explicit peer ID).
    let chain = if let Some(ref peer_str) = args.peer {
        let filtered: Vec<_> = chain
            .into_iter()
            .filter(|e| e.peer_id.to_base58() == peer_str.as_str())
            .collect();
        if filtered.is_empty() {
            return Err(anyhow::anyhow!(
                "--peer '{}' not found in discovered chain",
                peer_str
            ));
        }
        println!("  Peer pin:     {}", peer_str);
        filtered
    } else {
        chain
    };

    for (i, entry) in chain.iter().enumerate() {
        println!(
            "  [{:>2}] blocks {:>3}–{:>3}  {}",
            i + 1,
            entry.start_block,
            entry.end_block - 1,
            entry.public_name,
        );
    }
    println!();

    // Detect llama.cpp fast path (full model on this node + GGUF available)
    #[cfg(feature = "llama-cpp")]
    let llama_model: Option<Arc<LlamaModelHolder>> = {
        let status = client.status().await.map_err(crate::rpc_client::fail)?;
        let our_peer_id: Option<PeerId> = status.peer_id.parse().ok();
        match our_peer_id.and_then(|p| {
            detect_gguf_path(
                &chain,
                total_blocks,
                &p,
                &args,
                &model_ref,
                cfg.shard.local_route(),
            )
        }) {
            Some(gguf_path) => {
                print_info(&format!("Loading llama.cpp model: {}", gguf_path.display()));
                match crate::llama_local::load_model(&gguf_path) {
                    Ok((backend, model)) => {
                        print_success(
                            "llama.cpp fast path ACTIVE — GPU-accelerated local inference",
                        );
                        Some(Arc::new(LlamaModelHolder { backend, model }))
                    }
                    Err(e) => {
                        print_warning(&format!("llama.cpp load failed, falling back to P2P: {e}"));
                        None
                    }
                }
            }
            None => {
                println!("  Inference: P2P distributed chain");
                None
            }
        }
    };
    drop(client);

    // The daemon resolves paths against its own working directory.
    let model_path = match &args.model_path {
        Some(p) => Some(std::path::absolute(p)?.display().to_string()),
        None => None,
    };
    let run_template = ShardRunRequest {
        model: args.model.clone(),
        total_blocks: args
            .total_blocks
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
        circuit_id: args.circuit.clone(),
        name_filter: args.name_filter.clone(),
        peer_id: args.peer.clone(),
        model_path,
        ..Default::default()
    };

    let state: Arc<AppState> = Arc::new(AppState {
        locator: crate::rpc_client::Locator::from_env(),
        model_id: model_ref.clone(),
        default_temp: args.temperature,
        run_template,
        #[cfg(feature = "llama-cpp")]
        llama_model,
    });

    let app = router(state);

    let ipv6 = crate::net::configured_ipv6_mode();
    let listeners =
        crate::net::bind_dual_stack(crate::net::Scope::Any, args.port, ipv6)?.into_tokio()?;

    // Advertise our port so the shard-proxy P2P handler can find us.
    let _ = std::fs::create_dir_all(crate::config::run_dir());
    if let Err(e) = std::fs::write(
        crate::shard_cmd::shard_api_port_file(),
        args.port.to_string(),
    ) {
        tracing::warn!("Could not write shard_api.port: {e}");
    }

    print_success(&format!(
        "API server ready — http://localhost:{}/v1",
        args.port
    ));
    println!("  Model:  {}", model_ref);
    println!();
    println!("  Try:");
    println!("    curl http://localhost:{}/v1/models", args.port);
    println!(
        "    curl http://localhost:{}/v1/chat/completions \\",
        args.port
    );
    println!("      -H 'Content-Type: application/json' \\");
    println!(
        "      -d '{{\"model\":\"{model_ref}\",\"messages\":[{{\"role\":\"user\",\"content\":\"Hello!\"}}]}}'"
    );
    println!();
    print_separator();

    crate::api::serve_all(listeners, app).await?;
    let _ = std::fs::remove_file(crate::shard_cmd::shard_api_port_file());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `never` skips auto-detection, but an explicit `--gguf-path` the user
    /// typed still wins.
    #[cfg(feature = "llama-cpp")]
    #[test]
    fn an_explicit_gguf_path_wins_over_local_route_never() {
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            a: ShardApiArgs,
        }
        let dir = tempfile::tempdir().unwrap();
        let gguf = dir.path().join("m.gguf");
        std::fs::write(&gguf, b"GGUF").unwrap();
        let us = PeerId::random();
        let detect = |argv: &[&str], mode| {
            let w = W::try_parse_from(argv).unwrap();
            detect_gguf_path(&[], 32, &us, &w.a, "no/such-model", mode)
        };
        let flag = ["x", "--gguf-path", gguf.to_str().unwrap()];
        assert_eq!(detect(&flag, LocalRoute::Never), Some(gguf.clone()));
        assert_eq!(detect(&flag, LocalRoute::Prefer), Some(gguf));
        assert_eq!(detect(&["x"], LocalRoute::Never), None);
    }

    async fn body_text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn channel_with(pieces: Vec<Piece>) -> tokio::sync::mpsc::Receiver<Piece> {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        for p in pieces {
            tx.try_send(p).unwrap();
        }
        rx
    }

    /// #297: a failed request must not come back as a 200 whose "answer" is the
    /// error text — OpenAI clients would show it as the model's reply.
    #[tokio::test]
    async fn a_failed_chat_is_a_503_with_an_openai_error_body() {
        let rx = channel_with(vec![
            Piece::Text("partial ".into()),
            Piece::Error("inference error: All 1 candidate(s) for block 8 failed".into()),
        ]);
        let resp = collect_chat(rx, "m".into()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(
            body["error"]["message"],
            "inference error: All 1 candidate(s) for block 8 failed"
        );
        assert!(body.get("choices").is_none(), "no partial answer: {body}");
    }

    #[tokio::test]
    async fn a_failed_completion_is_a_503_too() {
        let rx = channel_with(vec![Piece::Error("chain error: no path".into())]);
        let resp = collect_completion(rx, "m".into()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(body_text(resp).await.contains("chain error: no path"));
    }

    #[tokio::test]
    async fn a_successful_chat_is_unchanged() {
        let rx = channel_with(vec![Piece::Text("Hello".into()), Piece::Text("!".into())]);
        let resp = collect_chat(rx, "m".into()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "Hello!");
    }

    /// A stream has already sent 200, so the failure arrives as an error event
    /// rather than as more content.
    #[tokio::test]
    async fn a_failed_stream_sends_an_error_event_not_content() {
        let rx = channel_with(vec![
            Piece::Text("Hi".into()),
            Piece::Error("inference error: boom".into()),
        ]);
        let text = body_text(make_chat_sse(rx, "m".into())).await;
        let events: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .collect();
        assert_eq!(events.len(), 3, "content, error, [DONE]: {text}");
        assert!(events[0].contains("\"content\":\"Hi\""), "{}", events[0]);
        let err: serde_json::Value = serde_json::from_str(events[1]).unwrap();
        assert_eq!(err["error"]["message"], "inference error: boom");
        assert_eq!(events[2], "[DONE]");
    }

    // ── router(state) against a stand-in daemon ──────────────────────────────

    use kwaai_rpc::v1::{
        client_frame, error::Code, kwaai_net_server::KwaaiNet, kwaai_net_server::KwaaiNetServer,
        ChatMessage as WireChatMessage, ChatToken, ClientFrame, PingReply, PingRequest,
        ServerFrame,
    };
    use tower::ServiceExt as _;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A daemon whose every ShardRun streams "Hello", " world" and ends, and
    /// rejects one whose prompt is "reject" the way the daemon rejects a bad
    /// request (INVALID_ARGUMENT). It records each ShardRun.
    #[derive(Clone, Default)]
    struct StubDaemon {
        runs: Arc<std::sync::Mutex<Vec<ShardRunRequest>>>,
    }

    #[tonic::async_trait]
    impl KwaaiNet for StubDaemon {
        type SessionStream =
            tokio_stream::wrappers::ReceiverStream<Result<ServerFrame, tonic::Status>>;
        type ChatStream = tokio_stream::wrappers::ReceiverStream<Result<ChatToken, tonic::Status>>;

        async fn session(
            &self,
            request: tonic::Request<tonic::Streaming<ClientFrame>>,
        ) -> Result<tonic::Response<Self::SessionStream>, tonic::Status> {
            let mut inbound = request.into_inner();
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let runs = self.runs.clone();
            tokio::spawn(async move {
                while let Ok(Some(f)) = inbound.message().await {
                    let send = |body| {
                        tx.send(Ok(ServerFrame {
                            id: f.id,
                            body: Some(body),
                        }))
                    };
                    let error = |code: Code, message: &str| {
                        server_frame::Body::Error(kwaai_rpc::v1::Error {
                            code: code as i32,
                            message: message.into(),
                        })
                    };
                    let token = |text: &str, done: bool| {
                        server_frame::Body::Token(ChatToken {
                            text: text.into(),
                            done,
                            finish_reason: done.then(|| "stop".into()),
                        })
                    };
                    match f.body {
                        Some(client_frame::Body::ShardRun(req)) => {
                            let reject = req.content == "reject";
                            runs.lock().unwrap().push(req);
                            if reject {
                                let _ = send(error(Code::InvalidArgument, "bad request")).await;
                                continue;
                            }
                            for t in ["Hello", " world"] {
                                let _ = send(token(t, false)).await;
                            }
                            let _ = send(token("", true)).await;
                            let _ = send(server_frame::Body::Done(kwaai_rpc::v1::Done {})).await;
                        }
                        _ => {
                            let _ = send(error(Code::Unimplemented, "not in the stand-in")).await;
                        }
                    }
                }
            });
            Ok(tonic::Response::new(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            ))
        }

        async fn chat(
            &self,
            _request: tonic::Request<tonic::Streaming<WireChatMessage>>,
        ) -> Result<tonic::Response<Self::ChatStream>, tonic::Status> {
            Err(tonic::Status::unimplemented("not in the stand-in"))
        }

        async fn ping(
            &self,
            _request: tonic::Request<PingRequest>,
        ) -> Result<tonic::Response<PingReply>, tonic::Status> {
            Ok(tonic::Response::new(PingReply::default()))
        }
    }

    /// The API's state for a home served by `stub` (or by nothing).
    struct Bed {
        state: Arc<AppState>,
        _home: tempfile::TempDir,
        _shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    fn state_for(home: &std::path::Path, port: u16) -> AppState {
        AppState {
            locator: crate::rpc_client::Locator {
                home: home.to_path_buf(),
                port_override: Some(port),
            },
            model_id: "kwaai-test/model".into(),
            default_temp: 0.7,
            run_template: ShardRunRequest {
                model: Some("kwaai-test/model".into()),
                name_filter: Some("alpha".into()),
                ..Default::default()
            },
            #[cfg(feature = "llama-cpp")]
            llama_model: None,
        }
    }

    async fn bed(stub: Option<StubDaemon>) -> Bed {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        kwaai_rpc::auth::write_token_file(&kwaai_rpc::auth::token_path(&run), TOKEN).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut port = listener.local_addr().unwrap().port();
        let shutdown = match stub {
            Some(stub) => {
                let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                let svc = KwaaiNetServer::with_interceptor(
                    stub,
                    kwaai_rpc::auth::RequireBearer::new(TOKEN),
                );
                tokio::spawn(
                    tonic::transport::Server::builder()
                        .add_service(svc)
                        .serve_with_incoming_shutdown(
                            tokio_stream::wrappers::TcpListenerStream::new(listener),
                            async {
                                let _ = rx.await;
                            },
                        ),
                );
                Some(tx)
            }
            // A port nobody listens on: the daemon is not running. Taken
            // from below every OS's ephemeral range, so no parallel test's
            // port-0 bind is given it.
            None => {
                drop(listener);
                port = (21_000..32_000)
                    .find(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
                    .expect("a free port below the ephemeral range");
                None
            }
        };
        Bed {
            state: Arc::new(state_for(home.path(), port)),
            _home: home,
            _shutdown: shutdown,
        }
    }

    async fn post(state: Arc<AppState>, path: &str, body: serde_json::Value) -> Response {
        let req = axum::http::Request::post(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        router(state).oneshot(req).await.unwrap()
    }

    fn chat_body(stream: bool) -> serde_json::Value {
        serde_json::json!({
            "model": "kwaai-test/model",
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "hi"}
            ],
            "max_tokens": 7,
            "temperature": 0.2,
            "stream": stream
        })
    }

    #[tokio::test]
    async fn a_chat_completion_is_a_shard_run_on_the_daemon() {
        let stub = StubDaemon::default();
        let runs = stub.runs.clone();
        let b = bed(Some(stub)).await;
        let resp = post(b.state.clone(), "/v1/chat/completions", chat_body(false)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(body["model"], "kwaai-test/model");
        assert_eq!(body["choices"][0]["message"]["role"], "assistant");
        assert_eq!(body["choices"][0]["message"]["content"], "Hello world");
        assert_eq!(body["choices"][0]["finish_reason"], "stop");

        // One ShardRun carrying the conversation, the request's sampling and
        // the server's own flags.
        let runs = runs.lock().unwrap();
        let [req] = runs.as_slice() else {
            panic!("expected one ShardRun, got {runs:?}")
        };
        let turns: Vec<(&str, &str)> = req
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect();
        assert_eq!(turns, [("system", "Be brief."), ("user", "hi")]);
        assert_eq!((req.role.as_str(), req.content.as_str()), ("user", "hi"));
        assert_eq!(req.max_tokens, Some(7));
        assert_eq!(req.temperature, Some(0.2));
        assert_eq!(req.model.as_deref(), Some("kwaai-test/model"));
        assert_eq!(req.name_filter.as_deref(), Some("alpha"));
        assert!(!req.raw_prompt);
    }

    #[tokio::test]
    async fn a_streamed_chat_sends_each_token_then_done() {
        let b = bed(Some(StubDaemon::default())).await;
        let resp = post(b.state.clone(), "/v1/chat/completions", chat_body(true)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = body_text(resp).await;
        let events: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .collect();
        let content: String = events
            .iter()
            .filter_map(|e| serde_json::from_str::<serde_json::Value>(e).ok())
            .filter_map(|v| {
                v["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(String::from)
            })
            .collect();
        assert_eq!(content, "Hello world", "{text}");
        assert_eq!(events.last(), Some(&"[DONE]"), "{text}");
    }

    #[tokio::test]
    async fn a_completion_is_a_raw_prompt_shard_run() {
        let stub = StubDaemon::default();
        let runs = stub.runs.clone();
        let b = bed(Some(stub)).await;
        let resp = post(
            b.state.clone(),
            "/v1/completions",
            serde_json::json!({"model": "m", "prompt": "Once upon"}),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_text(resp).await.contains("Hello world"));
        let runs = runs.lock().unwrap();
        let [req] = runs.as_slice() else {
            panic!("expected one ShardRun, got {runs:?}")
        };
        assert!(req.raw_prompt);
        assert_eq!(req.content, "Once upon");
        assert!(req.messages.is_empty());
        assert_eq!(req.max_tokens, Some(200), "the API's default");
    }

    #[tokio::test]
    async fn a_request_the_daemon_rejects_is_a_400() {
        let b = bed(Some(StubDaemon::default())).await;
        let resp = post(
            b.state.clone(),
            "/v1/chat/completions",
            serde_json::json!({
                "model": "m",
                "messages": [{"role": "user", "content": "reject"}]
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert!(body.get("choices").is_none(), "{body}");
    }

    #[tokio::test]
    async fn with_the_daemon_gone_a_chat_is_a_503() {
        let b = bed(None).await;
        let resp = post(b.state.clone(), "/v1/chat/completions", chat_body(false)).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("not running"),
            "{body}"
        );
    }
}
