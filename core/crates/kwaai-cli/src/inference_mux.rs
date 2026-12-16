//! Concurrent GPU inference multiplexer over a persistent p2p stream.
//!
//! Solves the IPC serialization bottleneck in the existing `ollama_proxy`:
//! each unary-RPC call blocks while waiting for Ollama, so N workers
//! using `p2p://PEER_ID` only get ~1 Ollama slot used at a time.
//!
//! This module opens ONE yamux stream to the remote GPU node and sends
//! multiple request frames over it concurrently, correlated by `request_id`.
//! The server side spawns a tokio task per request, saturating
//! `OLLAMA_NUM_PARALLEL` slots simultaneously.
//!
//! ## Wire format
//! Each frame: `[4-byte LE length][msgpack(MuxRequest | MuxResponse)]`
//!
//! ## URL scheme
//! Use `mux://PEER_ID` in `--inference-urls` to activate.

use anyhow::{Context, Result};
use kwaai_p2p_daemon::{P2PClient, P2PStream, DEFAULT_SOCKET_NAME};
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, OnceLock, Weak,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, Mutex, RwLock},
    task::JoinHandle,
};
use tracing::{debug, info, warn};

use crate::capacity_lease::{
    ConnectionId, LeaseHolder, LeaseId, LeaseTable, NegotiationOutcome, LEASE_TTL_SECS,
};
use crate::circuit_breaker::CircuitBreaker;

pub const MUX_PROTO: &str = "/kwaai/inference-mux/1.0.0";

// ── Wire types ────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct MuxRequest {
    pub request_id: u64,
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    /// Attached once a lease has been negotiated (see `capacity_lease.rs`).
    /// `None` for legacy peers or callers that haven't/couldn't negotiate —
    /// the server forwards unconditionally in that case, exactly as before
    /// this feature existed.
    #[serde(default)]
    pub lease_id: Option<LeaseId>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MuxResponse {
    pub request_id: u64,
    pub status: u16,
    pub body: Vec<u8>,
}

/// Status the server uses on `MuxResponse` when a request's `lease_id` is
/// present but no longer valid (expired, or unknown after a server
/// restart) — distinguishable from a real Ollama HTTP status so a future
/// client refinement could react to it specifically without another wire
/// change; today's Phase 1 client doesn't yet inspect it.
pub const LEASE_EXPIRED_STATUS: u16 = 409;

/// One frame on the mux stream — the original `Request`/`Response` pair,
/// plus the Capacity Lease negotiation frames, all sharing the same
/// `[4-byte LE length][msgpack(...)]` framing via `write_frame`/`read_frame`.
/// Wrapping every variant in one externally-tagged enum keeps that framing
/// untouched; only the `rmp_serde::from_slice::<MuxFrame>` call site differs
/// from the pre-lease `::<MuxRequest>`/`::<MuxResponse>` calls.
#[derive(Debug, Serialize, Deserialize)]
pub enum MuxFrame {
    Request(MuxRequest),
    Response(MuxResponse),
    /// `model: None` when the caller doesn't know its target model yet
    /// (today's mux proxy is a generic HTTP tunnel — see
    /// `LeaseTable::try_grant`'s doc comment).
    LeaseRequest {
        request_id: u64,
        model: Option<String>,
    },
    LeaseResponse {
        request_id: u64,
        outcome: NegotiationOutcome,
    },
    /// Fire-and-forget — no reply expected or awaited.
    LeaseRelease {
        lease_id: LeaseId,
    },
    /// Fire-and-forget renewal ping, sent only as a fallback when no real
    /// request has gone out in `ttl/2` (see `LeaseHolder::needs_keepalive_probe`).
    LeaseKeepalive {
        lease_id: LeaseId,
    },
}

// ── Frame I/O ─────────────────────────────────────────────────────────────────

async fn write_frame<W: AsyncWriteExt + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(payload).await?;
    Ok(())
}

async fn read_frame<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .context("read frame length")?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > 64 * 1024 * 1024 {
        anyhow::bail!("inference-mux frame too large: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .context("read frame body")?;
    Ok(buf)
}

// ── Protocol helpers ──────────────────────────────────────────────────────────

/// Read and discard the gogo-protobuf delimited `StreamInfo` message that
/// go-libp2p-daemon sends to a registered stream handler before piping data.
///
/// Wire format: varint(len) || proto_bytes  (same varint encoding as protobuf).
async fn read_p2pd_stream_info<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<()> {
    // Decode varint length prefix (≤ 10 bytes for u64).
    let mut len: u64 = 0;
    let mut shift = 0u32;
    for _ in 0..10 {
        let mut b = [0u8; 1];
        reader
            .read_exact(&mut b)
            .await
            .context("read p2pd StreamInfo varint")?;
        len |= ((b[0] & 0x7F) as u64) << shift;
        if b[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            anyhow::bail!("p2pd StreamInfo varint overflow");
        }
    }
    // Read and discard the message body.
    let mut buf = vec![0u8; len as usize];
    reader
        .read_exact(&mut buf)
        .await
        .context("read p2pd StreamInfo body")?;
    Ok(())
}

// ── Server ────────────────────────────────────────────────────────────────────

/// Start the inference-mux server: binds a local TCP port, registers it with
/// the daemon as the handler for `MUX_PROTO`, and spawns an accept loop.
///
/// `lease_table` is the node's single, process-wide Capacity Lease admission
/// gate — the SAME `Arc` must also be handed to the `/kwaai/capacity-lease`
/// unary handler (Phase 2), since both protocols dispatch to the same local
/// Ollama instance and must share one semaphore, not one each.
///
/// Call from `cmd_shard_serve()` alongside the unary proxy handlers.
pub async fn start_inference_mux_server(
    client: &mut P2PClient,
    lease_table: Arc<LeaseTable>,
) -> Result<JoinHandle<()>> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind inference-mux server")?;
    let port = listener.local_addr()?.port();
    let addr = format!("/ip4/127.0.0.1/tcp/{port}");

    client
        .register_stream_handler(&addr, vec![MUX_PROTO.to_string()])
        .await
        .context("register inference-mux stream handler")?;

    info!("inference-mux: listening on {addr}, registered as {MUX_PROTO}");

    // Fresh id per accepted connection — used only to scope
    // `lease_table.release_connection()` on stream death, not for admission
    // itself (the semaphore is shared process-wide, see `lease_table` above).
    let next_connection_id = Arc::new(AtomicU64::new(1));

    Ok(tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    debug!("inference-mux server: accepted connection from {peer}");
                    let connection_id = next_connection_id.fetch_add(1, Ordering::Relaxed);
                    tokio::spawn(handle_mux_stream_server(
                        stream,
                        lease_table.clone(),
                        connection_id,
                    ));
                }
                Err(e) => {
                    warn!("inference-mux server accept error: {e}");
                    break;
                }
            }
        }
    }))
}

/// Handle one connected client stream — reads mux frames concurrently, calls
/// local Ollama for each `Request` (subject to the Capacity Lease admission
/// gate), writes responses back in any order.
async fn handle_mux_stream_server(
    stream: TcpStream,
    lease_table: Arc<LeaseTable>,
    connection_id: ConnectionId,
) {
    let (mut reader, writer) = stream.into_split();

    // go-libp2p-daemon sends a gogo-protobuf StreamInfo message before piping data.
    // Consume it before entering the mux frame loop. Only the p2pd path has this
    // prologue: it is the daemon describing the stream it is about to forward
    // over a *separate* TCP connection. The native path receives the libp2p
    // stream itself, so there is nothing in front of the first mux frame.
    if let Err(e) = read_p2pd_stream_info(&mut reader).await {
        warn!("inference-mux server: failed to read p2pd StreamInfo prologue: {e}");
        return;
    }
    debug!("inference-mux server: StreamInfo prologue consumed — entering mux frame loop");

    serve_mux_frames(reader, writer, lease_table, connection_id).await;
}

/// The mux frame loop, over any split stream: one task per request, replies
/// written back in completion order under a shared writer lock.
///
/// `lease_table` is the one process-wide table, so a native caller and a p2pd
/// caller contend for the same Capacity Lease slots.
async fn serve_mux_frames<R, W>(
    mut reader: R,
    writer: W,
    lease_table: Arc<LeaseTable>,
    connection_id: ConnectionId,
) where
    R: AsyncReadExt + Unpin + Send + 'static,
    W: AsyncWriteExt + Unpin + Send + 'static,
{
    let writer = Arc::new(Mutex::new(writer));
    let ttl = Duration::from_secs(LEASE_TTL_SECS);

    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(f) => f,
            Err(e) => {
                debug!("inference-mux server: stream closed ({e})");
                // Eager reclaim — don't make a healthy caller's lease wait
                // out the full TTL just because THIS caller's stream died.
                lease_table.release_connection(connection_id);
                break;
            }
        };

        let mux_frame: MuxFrame = match rmp_serde::from_slice(&frame) {
            Ok(f) => f,
            Err(e) => {
                warn!("inference-mux server: bad frame: {e}");
                continue;
            }
        };

        match mux_frame {
            MuxFrame::Request(req) => {
                // F-012: the same peer-callable table as the Ollama proxy
                // handler, checked before any lease renewal or upstream I/O —
                // a peer must not drive `/api/pull`, `/api/delete` or any
                // other management endpoint through this protocol either.
                let method = match crate::ollama_proxy::validate_proxy_request(
                    crate::ollama_proxy::ProxyTarget::Ollama,
                    &req.method,
                    &req.path,
                ) {
                    Ok(m) => m,
                    Err(reason) => {
                        warn!("inference-mux server: rejected peer request: {reason}");
                        let resp = MuxResponse {
                            request_id: req.request_id,
                            status: 403,
                            body: reason.into_bytes(),
                        };
                        write_mux_frame(&writer, MuxFrame::Response(resp)).await;
                        continue;
                    }
                };
                if let Some(lease_id) = req.lease_id {
                    if !lease_table.renew(lease_id, ttl) {
                        // Lease unknown/expired — deny without ever calling
                        // Ollama, rather than silently treating it as
                        // unleased (that would defeat the admission gate).
                        let resp = MuxResponse {
                            request_id: req.request_id,
                            status: LEASE_EXPIRED_STATUS,
                            body: b"capacity lease expired or unknown".to_vec(),
                        };
                        write_mux_frame(&writer, MuxFrame::Response(resp)).await;
                        continue;
                    }
                }
                // No lease_id (legacy caller, or a caller whose negotiation
                // was denied/unsupported) forwards unconditionally, exactly
                // as before this feature existed — zero behavior change.
                let writer = writer.clone();
                tokio::spawn(async move {
                    let resp = call_ollama_local(method, &req).await;
                    write_mux_frame(&writer, MuxFrame::Response(resp)).await;
                });
            }
            MuxFrame::LeaseRequest { request_id, model } => {
                let outcome = lease_table.try_grant(model.as_deref(), connection_id, ttl);
                write_mux_frame(
                    &writer,
                    MuxFrame::LeaseResponse {
                        request_id,
                        outcome,
                    },
                )
                .await;
            }
            MuxFrame::LeaseRelease { lease_id } => {
                lease_table.release(lease_id);
            }
            MuxFrame::LeaseKeepalive { lease_id } => {
                lease_table.renew(lease_id, ttl);
            }
            MuxFrame::Response(_) | MuxFrame::LeaseResponse { .. } => {
                // These are client-bound frame types; a well-behaved peer
                // never sends one to us. Ignore rather than treat as a
                // protocol error — a future/relaxed client version sending
                // an unexpected frame type shouldn't tear down the stream.
                warn!("inference-mux server: received a client-bound frame type, ignoring");
            }
        }
    }
}

/// Encode and write one `MuxFrame`, logging (not panicking) on failure.
async fn write_mux_frame<W>(writer: &Arc<Mutex<W>>, frame: MuxFrame)
where
    W: AsyncWriteExt + Unpin,
{
    match rmp_serde::to_vec_named(&frame) {
        Ok(payload) => {
            let mut w = writer.lock().await;
            if let Err(e) = write_frame(&mut *w, &payload).await {
                warn!("inference-mux server: write frame: {e}");
            }
        }
        Err(e) => warn!("inference-mux server: encode frame: {e}"),
    }
}

/// Serve `MUX_PROTO` over a [`NetworkHandle`] instead of a p2pd stream handler.
///
/// The p2pd path ([`start_inference_mux_server`]) binds a local TCP listener and
/// tells the daemon to forward inbound streams to it; the daemon writes a
/// `StreamInfo` prologue and then pipes bytes. Natively there is no forwarding
/// hop at all — [`kwaai_p2p::NetworkHandle::accept_streams`] hands us the
/// negotiated libp2p stream — so there is no listener to bind, no prologue to
/// consume, and one fewer place for backpressure to be lost.
///
/// Returns the accept-loop task. It ends when the network service shuts down and
/// drops its sender.
pub async fn start_native_inference_mux_server(
    handle: &kwaai_p2p::NetworkHandle,
    lease_table: Arc<LeaseTable>,
) -> Result<JoinHandle<()>> {
    let (mut inbound, refused) = handle
        .accept_streams(vec![MUX_PROTO.to_string()])
        .await
        .context("register native inference-mux stream handler")?;
    if !refused.is_empty() {
        anyhow::bail!("inference-mux protocol already served by another handler");
    }

    info!("inference-mux: serving {MUX_PROTO} natively");

    // Same per-connection id scheme as the p2pd path — scopes
    // `release_connection()` on stream death. The two loops keep separate
    // counters, which is fine: ids are only ever compared within one table
    // entry's own connection, never across paths.
    let next_connection_id = Arc::new(AtomicU64::new(1));

    Ok(tokio::spawn(async move {
        use tokio_util::compat::FuturesAsyncReadCompatExt;
        while let Some(stream) = inbound.recv().await {
            debug!(
                "inference-mux server: accepted native stream from {}",
                stream.peer
            );
            let (reader, writer) = tokio::io::split(stream.stream.compat());
            let connection_id = next_connection_id.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(serve_mux_frames(
                reader,
                writer,
                lease_table.clone(),
                connection_id,
            ));
        }
        debug!("inference-mux server: native accept loop ended");
    }))
}

static OLLAMA_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn ollama_client() -> &'static reqwest::Client {
    OLLAMA_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .expect("build reqwest client")
    })
}

/// Forward a request that `validate_proxy_request` has already allowed.
async fn call_ollama_local(method: reqwest::Method, req: &MuxRequest) -> MuxResponse {
    let client = ollama_client();

    let url = format!("http://127.0.0.1:11434{}", req.path);

    let result = client
        .request(method, &url)
        .header("Content-Type", "application/json")
        .body(req.body.clone())
        .send()
        .await;

    match result {
        Ok(r) => {
            let status = r.status().as_u16();
            let body =
                match tokio::time::timeout(std::time::Duration::from_secs(120), r.bytes()).await {
                    Ok(Ok(b)) => b.to_vec(),
                    Ok(Err(e)) => format!("body error: {e}").into_bytes(),
                    Err(_) => b"body timeout".to_vec(),
                };
            MuxResponse {
                request_id: req.request_id,
                status,
                body,
            }
        }
        Err(e) => MuxResponse {
            request_id: req.request_id,
            status: 503,
            body: format!("upstream: {e}").into_bytes(),
        },
    }
}

// ── Client ────────────────────────────────────────────────────────────────────

/// Shared client that multiplexes N concurrent inference requests over one
/// persistent yamux stream to a remote GPU node.
pub struct InferenceMuxClient {
    peer_id: PeerId,
    breaker: Arc<CircuitBreaker>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<MuxResponse>>>>,
    pending_lease: Arc<Mutex<HashMap<u64, oneshot::Sender<NegotiationOutcome>>>>,
    tx: mpsc::Sender<Vec<u8>>,
    /// Set to true when the underlying stream dies. Checked in send() to fail
    /// fast instead of hanging on a oneshot that will never be resolved.
    dead: Arc<AtomicBool>,
    /// Cached lease from the most recent successful negotiation, if any.
    /// `send()` reuses it until it needs a keepalive-equivalent refresh;
    /// see `ensure_lease()`.
    lease: RwLock<Option<Arc<LeaseHolder>>>,
    /// `send()` calls between their start and their reply. A retiring client
    /// closes its stream only once this reaches zero, so nothing is cut.
    in_flight: AtomicUsize,
    /// Set by [`Self::retire`]: take no new requests, close once drained.
    retiring: AtomicBool,
    /// When the stream was opened, for [`MuxStreamPolicy::rotate_after`].
    opened_at: tokio::time::Instant,
    /// When a request last started or finished, for
    /// [`MuxStreamPolicy::idle_close`].
    last_active: std::sync::Mutex<tokio::time::Instant>,
    /// The reader and writer tasks. Aborting both drops both halves of the
    /// stream, which closes the socket and with it the node's raw stream —
    /// releasing the connection it was holding.
    io_tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

/// Counts one `send()` in [`InferenceMuxClient::in_flight`] for its lifetime.
struct InFlightGuard<'a>(&'a InferenceMuxClient);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.touch();
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl InferenceMuxClient {
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    fn touch(&self) {
        if let Ok(mut t) = self.last_active.lock() {
            *t = tokio::time::Instant::now();
        }
    }

    /// How long the client has had no request in flight; zero while it has one.
    fn idle_for(&self) -> Duration {
        if self.in_flight.load(Ordering::SeqCst) > 0 {
            return Duration::ZERO;
        }
        self.last_active
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or(Duration::ZERO)
    }

    /// Stop taking requests, and close the stream once the ones already on it
    /// have their replies.
    ///
    /// The node holds a connection while a raw stream on it is alive, because
    /// it sees bytes, not requests, and cannot tell an idle stream from one
    /// waiting on a slow reply. So the stream's owner is the one that lets go:
    /// closing a stream that rode a relay lets the node release the circuit.
    fn retire(self: &Arc<Self>) {
        self.retiring.store(true, Ordering::SeqCst);
        let me = self.clone();
        tokio::spawn(async move {
            // `send()` gives up after 120 s, so this is bounded; the margin
            // covers a reply racing the timeout.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(130);
            while me.in_flight.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            me.close();
        });
    }

    /// Close the stream now.
    fn close(&self) {
        self.dead.store(true, Ordering::Release);
        if let Ok(mut tasks) = self.io_tasks.lock() {
            for t in tasks.drain(..) {
                t.abort();
            }
        }
    }

    /// Open a stream to `peer_id` and start background I/O tasks. `breaker`
    /// is the SAME per-session `CircuitBreaker` `resolve_inference_urls()`
    /// already shares across every proxy for this peer — lease negotiation
    /// outcomes feed it via the taxonomy in `capacity_lease.rs`'s doc
    /// comment (only a transport-level failure trips it; a healthy
    /// `Denied*` answer does not). `addr` is the node's control socket
    /// (see `default_control_socket`).
    async fn connect_at(
        addr: &str,
        peer_id: PeerId,
        breaker: Arc<CircuitBreaker>,
    ) -> Result<Arc<Self>> {
        let p2p = P2PClient::connect(addr)
            .await
            .context("connect to p2pd for inference-mux stream")?;

        // stream_open_raw consumes the P2PClient and returns the daemon socket as the data
        // channel. The go-libp2p-daemon pipes the libp2p stream on the same socket after
        // sending StreamInfo — no separate TCP connection is needed or correct.
        let raw: P2PStream = p2p
            .stream_open_raw(&peer_id.to_bytes(), vec![MUX_PROTO.to_string()])
            .await
            .map_err(|e| {
                warn!(
                    "inference-mux stream_open_raw failed for peer {}: {:#}",
                    peer_id.to_base58(),
                    e
                );
                e
            })
            .context("stream_open_raw for inference-mux")?;

        let (mut reader, writer) = tokio::io::split(raw);
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<MuxResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_lease: Arc<Mutex<HashMap<u64, oneshot::Sender<NegotiationOutcome>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let dead = Arc::new(AtomicBool::new(false));

        // Writer task: drains the send channel and writes frames to the stream.
        // On exit, marks dead and drains both pending maps so in-flight
        // send()/negotiate calls immediately receive an error rather than
        // hanging forever.
        let pending_w = pending.clone();
        let pending_lease_w = pending_lease.clone();
        let dead_w = dead.clone();
        let writer_task = tokio::spawn(async move {
            let mut writer = writer;
            while let Some(payload) = rx.recv().await {
                if let Err(e) = write_frame(&mut writer, &payload).await {
                    warn!("inference-mux client: writer error: {e}");
                    break;
                }
            }
            dead_w.store(true, Ordering::Release);
            pending_w.lock().await.clear();
            pending_lease_w.lock().await.clear();
        });

        // Reader task: reads frames and routes them to waiting callers —
        // Response frames via `pending`, LeaseResponse frames via
        // `pending_lease`. On exit, marks dead and drains both.
        let pending_rx = pending.clone();
        let pending_lease_rx = pending_lease.clone();
        let dead_r = dead.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                let frame = match read_frame(&mut reader).await {
                    Ok(f) => f,
                    Err(e) => {
                        debug!("inference-mux client: reader closed ({e})");
                        break;
                    }
                };
                let mux_frame: MuxFrame = match rmp_serde::from_slice(&frame) {
                    Ok(f) => f,
                    Err(e) => {
                        warn!("inference-mux client: bad frame: {e}");
                        continue;
                    }
                };
                match mux_frame {
                    MuxFrame::Response(resp) => {
                        if let Some(s) = pending_rx.lock().await.remove(&resp.request_id) {
                            let _ = s.send(resp);
                        }
                    }
                    MuxFrame::LeaseResponse {
                        request_id,
                        outcome,
                    } => {
                        if let Some(s) = pending_lease_rx.lock().await.remove(&request_id) {
                            let _ = s.send(outcome);
                        }
                    }
                    MuxFrame::Request(_)
                    | MuxFrame::LeaseRequest { .. }
                    | MuxFrame::LeaseRelease { .. }
                    | MuxFrame::LeaseKeepalive { .. } => {
                        warn!("inference-mux client: received a server-bound frame type, ignoring");
                    }
                }
            }
            dead_r.store(true, Ordering::Release);
            pending_rx.lock().await.clear();
            pending_lease_rx.lock().await.clear();
        });

        Ok(Arc::new(Self {
            peer_id,
            breaker,
            next_id: AtomicU64::new(1),
            pending,
            pending_lease,
            tx,
            dead,
            lease: RwLock::new(None),
            in_flight: AtomicUsize::new(0),
            retiring: AtomicBool::new(false),
            opened_at: tokio::time::Instant::now(),
            last_active: std::sync::Mutex::new(tokio::time::Instant::now()),
            io_tasks: std::sync::Mutex::new(vec![writer_task, reader_task]),
        }))
    }

    /// Negotiate a `Capacity Lease` slot, or reuse the cached one if it
    /// doesn't yet need a keepalive-equivalent refresh. Returns `None` on
    /// any non-`Granted` outcome (denied, unsupported peer, or the
    /// negotiation call itself failing) — callers proceed without a
    /// `lease_id` in that case, exactly as before this feature existed.
    ///
    /// `model: None` because today's mux proxy is a generic HTTP tunnel
    /// with no visibility into which model a forwarded request targets
    /// (see `LeaseTable::try_grant`'s doc comment) — this is a known
    /// simplification, not a final answer; real model-aware negotiation
    /// needs `resolve_inference_urls()` to learn the target model first,
    /// which is a separate, not-yet-resolved plumbing question.
    async fn ensure_lease(&self, model: Option<&str>) -> Option<Arc<LeaseHolder>> {
        {
            let g = self.lease.read().await;
            if let Some(holder) = g.as_ref() {
                if !holder.needs_keepalive_probe() {
                    return Some(holder.clone());
                }
            }
        }

        match self.negotiate_lease(model).await {
            NegotiationOutcome::Granted(grant) => {
                let holder = Arc::new(LeaseHolder::new(grant));
                *self.lease.write().await = Some(holder.clone());
                Some(holder)
            }
            _ => {
                // Denied*/unreachable: proceed unleased for this request.
                // Not caching a permanent "unsupported" verdict here is a
                // deliberate Phase 1 simplification — a legacy/full peer
                // gets re-negotiated roughly every ttl/2, not every single
                // request. Phase 3's DHT capability flag is the real fix
                // for skipping negotiation entirely against known-legacy
                // peers, before ever opening this stream.
                None
            }
        }
    }

    /// Send one `LeaseRequest` and translate the outcome into the
    /// appropriate `CircuitBreaker` signal — this is the one place that
    /// implements the taxonomy documented on `NegotiationOutcome`: only a
    /// transport-level failure (timeout, channel closed) is `PeerUnreachable`
    /// and trips the breaker; every answer the peer actually sends back,
    /// Granted or Denied*, is proof of life.
    async fn negotiate_lease(&self, model: Option<&str>) -> NegotiationOutcome {
        if self.dead.load(Ordering::Acquire) {
            return NegotiationOutcome::PeerUnreachable;
        }

        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_lease.lock().await.insert(request_id, tx);

        let frame = MuxFrame::LeaseRequest {
            request_id,
            model: model.map(String::from),
        };
        let outcome = match rmp_serde::to_vec_named(&frame) {
            Ok(payload) => {
                if self.tx.send(payload).await.is_err() {
                    NegotiationOutcome::PeerUnreachable
                } else {
                    // Negotiation is a pure in-memory check on the remote
                    // side (no LLM call involved) — a short timeout is
                    // enough, and keeps a genuinely unreachable peer from
                    // stalling the caller for anywhere near the 120s a real
                    // inference request is allowed to take.
                    match tokio::time::timeout(Duration::from_secs(10), rx).await {
                        Ok(Ok(outcome)) => outcome,
                        Ok(Err(_)) | Err(_) => NegotiationOutcome::PeerUnreachable,
                    }
                }
            }
            Err(_) => NegotiationOutcome::PeerUnreachable,
        };

        self.pending_lease.lock().await.remove(&request_id);

        crate::capacity_lease::apply_breaker_outcome(&outcome, &self.peer_id, &self.breaker);

        outcome
    }

    /// Send one inference request and await the response.
    /// Multiple concurrent callers share the same underlying stream.
    pub async fn send(&self, method: &str, path: &str, body: Vec<u8>) -> Result<MuxResponse> {
        // Count this call before checking `retiring`, and `retire` sets
        // `retiring` before reading the count: one of the two sees the other,
        // so a retiring stream is never closed under a request it accepted.
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let _in_flight = InFlightGuard(self);
        self.touch();
        if self.retiring.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("inference-mux client: stream retired"));
        }
        if self.dead.load(Ordering::Acquire) {
            return Err(anyhow::anyhow!("inference-mux client: stream disconnected"));
        }

        let holder = self.ensure_lease(None).await;
        let lease_id = holder.as_ref().map(|h| h.lease_id);

        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().await.insert(request_id, resp_tx);

        let req = MuxRequest {
            request_id,
            method: method.to_string(),
            path: path.to_string(),
            body,
            lease_id,
        };
        let payload =
            rmp_serde::to_vec_named(&MuxFrame::Request(req)).context("encode MuxRequest")?;
        self.tx
            .send(payload)
            .await
            .map_err(|_| anyhow::anyhow!("inference-mux send channel closed"))?;

        // 120s timeout guards the rare race where the stream dies between the
        // dead-check above and this await. Normally the dead+drain path fires
        // the oneshot error in microseconds, not seconds.
        let result = tokio::time::timeout(Duration::from_secs(120), resp_rx)
            .await
            .context("inference-mux response timeout")?
            .context("inference-mux response channel closed");

        if result.is_ok() {
            if let Some(h) = holder.as_ref() {
                h.mark_request_sent();
            }
        }
        result
    }
}

// ── Local HTTP shim ───────────────────────────────────────────────────────────

// None = not yet connected; lazily opened on first request.
type SharedMuxClient = Arc<RwLock<Option<Arc<InferenceMuxClient>>>>;

/// The node's control socket: `$KWAAINET_SOCKET`, else the default name.
fn default_control_socket() -> String {
    let sock = std::env::var("KWAAINET_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET_NAME.to_string());
    #[cfg(unix)]
    let addr = format!("/unix/{sock}");
    #[cfg(not(unix))]
    let addr = {
        let _ = sock;
        "/ip4/127.0.0.1/tcp/5005".to_string()
    };
    addr
}

/// When the local proxy replaces or closes its stream to the remote node.
///
/// The stream is the proxy's to manage because only the proxy knows when it is
/// between requests (see [`InferenceMuxClient::retire`]). Both moves wait for
/// the requests on the old stream to finish, so neither cuts or repeats work.
#[derive(Debug, Clone, Copy)]
struct MuxStreamPolicy {
    /// Open a fresh stream once the current one is this old, and drain the old
    /// one. A new stream goes on the peer's preferred connection — the direct
    /// one once a punch has made it — so a stream that started on a relay
    /// leaves it within this long of the punch, and the relay is released.
    /// The node's `StreamInfo` does not say which connection a stream is on,
    /// so the proxy rotates on age alone; opening a stream on an existing
    /// connection is cheap.
    rotate_after: Duration,
    /// Close the stream after this long with no request in flight. The next
    /// request reopens it. This frees a relayed connection the stream would
    /// otherwise hold, so the node's short hold on quiet circuits applies.
    idle_close: Duration,
    /// How often to check the two above.
    check_every: Duration,
}

impl Default for MuxStreamPolicy {
    fn default() -> Self {
        Self {
            rotate_after: Duration::from_secs(60),
            idle_close: Duration::from_secs(45),
            check_every: Duration::from_secs(5),
        }
    }
}

/// Start a local HTTP proxy that routes all requests through a shared
/// `InferenceMuxClient` to the remote GPU node.
///
/// The stream to the remote peer is opened lazily on the first request,
/// avoiding an idle connection that the relay would drop before inference starts.
/// The proxy reconnects automatically whenever the stream dies, replaces the
/// stream once a minute and closes it after 45 s idle, so a stream that opened
/// over a relay does not keep the relayed connection open (see
/// `MuxStreamPolicy`).
///
/// Returns `(local_port, join_handle)`. Drop the handle to stop the proxy.
pub async fn start_local_mux_proxy(
    peer_id: PeerId,
    breaker: Arc<CircuitBreaker>,
) -> Result<(u16, JoinHandle<()>)> {
    start_local_mux_proxy_with(
        default_control_socket(),
        peer_id,
        breaker,
        MuxStreamPolicy::default(),
    )
    .await
}

/// [`start_local_mux_proxy`] through the control socket at `socket`, with
/// `policy` for the stream's lifetime.
async fn start_local_mux_proxy_with(
    socket: String,
    peer_id: PeerId,
    breaker: Arc<CircuitBreaker>,
    policy: MuxStreamPolicy,
) -> Result<(u16, JoinHandle<()>)> {
    let shared: SharedMuxClient = Arc::new(RwLock::new(None));
    let socket: Arc<str> = socket.into();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind inference-mux local proxy")?;
    let port = listener.local_addr()?.port();

    info!(
        "inference-mux: local proxy on 127.0.0.1:{port} → mux://{peer_id} (lazy connect)",
        peer_id = peer_id.to_base58()
    );

    // Holds the shared slot weakly, so it ends with the proxy.
    tokio::spawn(maintain_mux_stream(
        Arc::downgrade(&shared),
        socket.clone(),
        peer_id,
        breaker.clone(),
        policy,
    ));

    let handle = tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(s) => s,
                Err(e) => {
                    warn!("inference-mux proxy accept: {e}");
                    break;
                }
            };
            let shared = shared.clone();
            let breaker = breaker.clone();
            tokio::spawn(handle_mux_proxy_connection(
                stream,
                shared,
                socket.clone(),
                peer_id,
                breaker,
            ));
        }
    });

    Ok((port, handle))
}

/// Apply `policy` to the proxy's stream until the proxy is gone.
async fn maintain_mux_stream(
    shared: Weak<RwLock<Option<Arc<InferenceMuxClient>>>>,
    socket: Arc<str>,
    peer_id: PeerId,
    breaker: Arc<CircuitBreaker>,
    policy: MuxStreamPolicy,
) {
    loop {
        tokio::time::sleep(policy.check_every).await;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let Some(current) = shared.read().await.clone() else {
            continue;
        };
        if current.is_dead() {
            continue;
        }

        if current.idle_for() >= policy.idle_close {
            let mut g = shared.write().await;
            if g.as_ref().is_some_and(|c| Arc::ptr_eq(c, &current)) {
                *g = None;
            }
            drop(g);
            debug!(
                "inference-mux: closing the stream to {} after {:?} idle",
                peer_id.to_base58(),
                policy.idle_close
            );
            current.retire();
            continue;
        }

        if current.opened_at.elapsed() >= policy.rotate_after {
            // Open the replacement first, so a failure leaves the working
            // stream in place.
            let fresh =
                match InferenceMuxClient::connect_at(&socket, peer_id, breaker.clone()).await {
                    Ok(c) => c,
                    Err(e) => {
                        debug!("inference-mux: stream rotation skipped, open failed: {e:#}");
                        continue;
                    }
                };
            let mut g = shared.write().await;
            if g.as_ref().is_some_and(|c| Arc::ptr_eq(c, &current)) {
                *g = Some(fresh);
                drop(g);
                debug!(
                    "inference-mux: rotated the stream to {}; draining the old one",
                    peer_id.to_base58()
                );
                current.retire();
            } else {
                // A request reconnected meanwhile; keep its stream.
                drop(g);
                fresh.close();
            }
        }
    }
}

/// Return the current live client, connecting or reconnecting as needed.
/// Double-checked locking: fast read-lock path, slow write-lock path only when needed.
async fn ensure_mux_client(
    shared: &SharedMuxClient,
    socket: &str,
    peer_id: PeerId,
    breaker: Arc<CircuitBreaker>,
) -> Result<Arc<InferenceMuxClient>> {
    {
        let g = shared.read().await;
        if let Some(c) = g.as_ref() {
            if !c.is_dead() {
                return Ok(c.clone());
            }
        }
    }
    let mut g = shared.write().await;
    if let Some(c) = g.as_ref() {
        if !c.is_dead() {
            return Ok(c.clone());
        }
    }
    info!("inference-mux: (re)connecting to {}", peer_id.to_base58());
    let new_client = InferenceMuxClient::connect_at(socket, peer_id, breaker).await?;
    *g = Some(new_client.clone());
    Ok(new_client)
}

/// Parse one HTTP request from a worker, forward via mux, write HTTP response back.
/// Connects lazily on first call; reconnects automatically on any stream failure.
async fn handle_mux_proxy_connection(
    mut stream: TcpStream,
    shared: SharedMuxClient,
    socket: Arc<str>,
    peer_id: PeerId,
    breaker: Arc<CircuitBreaker>,
) {
    // Two-phase read — same approach as ollama_proxy::handle_connection.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);

    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let mut tmp = [0u8; 16 * 1024];
        match tokio::time::timeout_at(deadline, stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    let content_length: usize = std::str::from_utf8(&buf[..header_end])
        .unwrap_or("")
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.split_once(':').map(|x| x.1))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);

    let total = header_end + 4 + content_length;
    while buf.len() < total {
        let mut tmp = [0u8; 16 * 1024];
        let want = (total - buf.len()).min(tmp.len());
        match tokio::time::timeout_at(deadline, stream.read(&mut tmp[..want])).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            Ok(Err(_)) => return,
        }
    }

    // Circuit breaker check: fail fast if this peer has had too many
    // consecutive connection/stream failures recently.
    if !breaker.allow(&peer_id) {
        let msg = b"Circuit open - peer temporarily unavailable";
        let _ = stream
            .write_all(
                format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nRetry-After: 30\r\n\r\n",
                    msg.len()
                )
                .as_bytes(),
            )
            .await;
        let _ = stream.write_all(msg).await;
        return;
    }

    let (method, path, body) = match parse_http_request(&buf) {
        Some(t) => t,
        None => {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 11\r\n\r\nBad Request")
                .await;
            return;
        }
    };

    let resp = 'send: {
        for attempt in 0u32..2 {
            let client = match ensure_mux_client(&shared, &socket, peer_id, breaker.clone()).await {
                Ok(c) => c,
                Err(e) => {
                    warn!("inference-mux: connect failed (attempt {attempt}): {e:#}");
                    if attempt < 1 {
                        continue;
                    }
                    breaker.record_failure(&peer_id);
                    break 'send Err(e);
                }
            };
            match client.send(&method, &path, body.clone()).await {
                Ok(r) => {
                    breaker.record_success(&peer_id);
                    break 'send Ok(r);
                }
                Err(e) => {
                    warn!("inference-mux: send failed (attempt {attempt}): {e}");
                    if attempt == 0 {
                        // Invalidate so ensure_mux_client reconnects next iteration.
                        let mut g = shared.write().await;
                        if let Some(c) = g.as_ref() {
                            if Arc::ptr_eq(c, &client) {
                                *g = None;
                            }
                        }
                    } else {
                        breaker.record_failure(&peer_id);
                        break 'send Err(e);
                    }
                }
            }
        }
        Err(anyhow::anyhow!(
            "inference-mux: all retry attempts exhausted"
        ))
    };

    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            warn!("inference-mux proxy: send failed: {e}");
            let msg = b"Bad Gateway";
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {}\r\n\r\n",
                        msg.len()
                    )
                    .as_bytes(),
                )
                .await;
            let _ = stream.write_all(msg).await;
            return;
        }
    };

    let status_text = match resp.status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Unknown",
    };
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        status_text,
        resp.body.len(),
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(&resp.body).await;
}

fn parse_http_request(raw: &[u8]) -> Option<(String, String, Vec<u8>)> {
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = std::str::from_utf8(&raw[..sep]).ok()?;
    let body = raw[sep + 4..].to_vec();
    let mut lines = headers.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.splitn(3, ' ');
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    Some((method, path, body))
}

#[cfg(test)]
mod f012_mux_tests {
    use super::*;

    struct MuxCase {
        description: &'static str,
        method: &'static str,
        path: &'static str,
        lease_id: Option<LeaseId>,
        /// The status the frame loop answers with.
        expected: u16,
    }

    /// F-012 on the third way in: the inference-mux frame loop must refuse
    /// management endpoints with 403 before any lease check or upstream I/O,
    /// and must let allowed endpoints through to the lease gate.
    ///
    /// Every row carries an unknown lease, so no row can reach a real Ollama:
    /// a regression shows as 409 from the lease gate, not as a request sent
    /// to the developer's local model server.
    #[tokio::test]
    async fn mux_server_applies_the_ollama_allowlist() {
        let cases = [
            MuxCase {
                description: "model pull: 403 comes before the lease gate's 409",
                method: "POST",
                path: "/api/pull",
                lease_id: Some(424242),
                expected: 403,
            },
            MuxCase {
                description: "model delete",
                method: "DELETE",
                path: "/api/delete",
                lease_id: Some(424242),
                expected: 403,
            },
            MuxCase {
                description: "path mangling toward pull",
                method: "POST",
                path: "/api/chat/../pull",
                lease_id: Some(424242),
                expected: 403,
            },
            // Positive: an allowed endpoint passes the allowlist and reaches
            // the lease gate. The unknown lease stops it there with 409, so
            // the row never touches a real Ollama.
            MuxCase {
                description: "allowed chat with an unknown lease reaches the lease gate",
                method: "POST",
                path: "/api/chat",
                lease_id: Some(424242),
                expected: LEASE_EXPIRED_STATUS,
            },
            MuxCase {
                description: "allowed OpenAI-compatible chat reaches the lease gate",
                method: "POST",
                path: "/v1/chat/completions",
                lease_id: Some(424242),
                expected: LEASE_EXPIRED_STATUS,
            },
        ];

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_r, server_w) = tokio::io::split(server);
        let lease_table = LeaseTable::new("test-model".to_string(), 8);
        let serve = tokio::spawn(serve_mux_frames(server_r, server_w, lease_table, 1));
        let (mut client_r, mut client_w) = tokio::io::split(client);

        for (i, case) in cases.iter().enumerate() {
            let req = MuxFrame::Request(MuxRequest {
                request_id: i as u64,
                method: case.method.to_string(),
                path: case.path.to_string(),
                body: br#"{"name":"attacker-model"}"#.to_vec(),
                lease_id: case.lease_id,
            });
            write_frame(&mut client_w, &rmp_serde::to_vec_named(&req).unwrap())
                .await
                .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut client_r))
                .await
                .unwrap_or_else(|_| panic!("{}: no reply", case.description))
                .unwrap();
            match rmp_serde::from_slice::<MuxFrame>(&reply).unwrap() {
                MuxFrame::Response(resp) => {
                    assert_eq!(resp.request_id, i as u64, "{}", case.description);
                    assert_eq!(resp.status, case.expected, "{}", case.description);
                }
                other => panic!("{}: expected a Response, got {other:?}", case.description),
            }
        }
        serve.abort();
    }
}

#[cfg(test)]
mod tests {
    //! The proxy's stream policy against real nodes: a relay, a serving node
    //! reachable only through it, and a calling node whose control socket the
    //! proxy uses — the path a `mux://` worker takes.

    use super::*;
    use kwaai_p2p::{is_circuit, NetworkConfig, NetworkHandle, NetworkService, PeerInfo};
    use kwaai_p2p_daemon::ControlServer;
    use libp2p::{identity::Keypair, multiaddr::Protocol, Multiaddr};

    const SETTLE: Duration = Duration::from_secs(30);

    async fn eventually<T, F, Fut>(what: &str, mut f: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            if let Some(v) = f().await {
                return v;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out after {SETTLE:?} waiting for: {what}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn spawn(config: NetworkConfig) -> (NetworkHandle, JoinHandle<()>, PeerId) {
        let keypair = Keypair::generate_ed25519();
        let peer_id = keypair.public().to_peer_id();
        let (handle, task) = NetworkService::spawn(config, keypair).expect("node starts");
        (handle, task, peer_id)
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("ephemeral port")
            .local_addr()
            .expect("local addr")
            .port()
    }

    /// No TCP listener, so no punch dial can reach the node.
    fn unpunchable() -> NetworkConfig {
        NetworkConfig {
            listen_addrs: vec!["/ip4/127.0.0.1/udp/0/quic-v1".to_string()],
            enable_quic: false,
            idle_connection_timeout: Duration::from_secs(60),
            active_peer_keep_alive: Duration::from_secs(60),
            relayed_peer_keep_alive: Duration::from_secs(2),
            ..NetworkConfig::for_tests()
        }
    }

    struct Rig {
        _relay: NetworkHandle,
        _tasks: Vec<JoinHandle<()>>,
        _tmp: tempfile::TempDir,
        server: NetworkHandle,
        server_id: PeerId,
        caller: NetworkHandle,
        proxy_port: u16,
    }

    async fn rig(peer_config: fn() -> NetworkConfig, policy: MuxStreamPolicy) -> Rig {
        let listen = format!("/ip4/127.0.0.1/tcp/{}", free_port());
        let (relay, relay_task, relay_id) = spawn(NetworkConfig {
            listen_addrs: vec![listen.clone()],
            relay_server: true,
            external_addr: Some(listen.clone()),
            ..NetworkConfig::for_tests()
        });
        let relay_addr: Multiaddr = listen
            .parse::<Multiaddr>()
            .unwrap()
            .with(Protocol::P2p(relay_id));

        let (server, server_task, server_id) = spawn(NetworkConfig {
            force_private: true,
            trusted_relays: vec![relay_addr.to_string()],
            ..peer_config()
        });
        start_native_inference_mux_server(&server, LeaseTable::new("m".into(), 4))
            .await
            .expect("mux server");
        let circuit = eventually("a circuit address", || async {
            server
                .listen_addrs()
                .await
                .ok()?
                .into_iter()
                .find(is_circuit)
        })
        .await;

        let (caller, caller_task, _) = spawn(peer_config());
        caller
            .connect_peer(&relay_addr.to_string())
            .await
            .expect("caller → relay");
        // The caller knows only the circuit, so the stream's connection is
        // the relayed one.
        caller
            .add_kad_address(server_id, circuit)
            .await
            .expect("seed the circuit");

        let tmp = tempfile::TempDir::new().expect("tmpdir");
        #[cfg(unix)]
        let bind = format!("/unix/{}", tmp.path().join("kwaai.sock").display());
        #[cfg(not(unix))]
        let bind = "/ip4/127.0.0.1/tcp/0".to_string();
        let control = ControlServer::bind(&bind, caller.clone())
            .await
            .expect("control socket");
        let socket = control.local_addr().expect("control addr");
        let control_task = tokio::spawn(control.run());

        let (proxy_port, proxy_task) =
            start_local_mux_proxy_with(socket, server_id, CircuitBreaker::new(), policy)
                .await
                .expect("proxy");
        Rig {
            _relay: relay,
            _tasks: vec![
                relay_task,
                server_task,
                caller_task,
                control_task,
                proxy_task,
            ],
            _tmp: tmp,
            server,
            server_id,
            caller,
            proxy_port,
        }
    }

    /// One request through the proxy. The serving node forwards it to a local
    /// Ollama that may not be there; any HTTP reply other than the proxy's own
    /// 502 shows the request crossed the mux stream and came back.
    async fn request(port: u16) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect to proxy");
        s.write_all(b"GET /api/version HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("write request");
        let mut out = Vec::new();
        tokio::time::timeout(SETTLE, s.read_to_end(&mut out))
            .await
            .expect("proxy reply timed out")
            .expect("read reply");
        let head = String::from_utf8_lossy(&out)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert!(
            head.starts_with("HTTP/1.1 ") && !head.starts_with("HTTP/1.1 502"),
            "the request should cross the mux stream: {head:?}"
        );
        head
    }

    async fn conns(handle: &NetworkHandle, peer: PeerId) -> Vec<PeerInfo> {
        handle
            .list_peers()
            .await
            .expect("list_peers")
            .into_iter()
            .filter(|p| p.peer_id == peer)
            .collect()
    }

    fn relayed(p: &PeerInfo) -> bool {
        is_circuit(&p.addr) || p.via.is_some()
    }

    #[tokio::test]
    async fn a_busy_mux_stream_moves_off_the_relay_after_a_punch() {
        let r = rig(
            NetworkConfig::for_tests,
            MuxStreamPolicy {
                rotate_after: Duration::from_secs(2),
                idle_close: Duration::from_secs(600),
                check_every: Duration::from_millis(250),
            },
        )
        .await;
        request(r.proxy_port).await;
        assert!(
            conns(&r.caller, r.server_id).await.iter().any(relayed),
            "the stream should have opened over the circuit"
        );

        // Keep the client busy, so only rotation can move it; every request
        // must still succeed while the stream moves.
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            request(r.proxy_port).await;
            let c = conns(&r.caller, r.server_id).await;
            if !c.is_empty() && !c.iter().any(relayed) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the relayed connection should close once the stream rotates: {c:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let a = r
            .caller
            .network_snapshot()
            .await
            .expect("snapshot")
            .hole_punch;
        let b = r
            .server
            .network_snapshot()
            .await
            .expect("snapshot")
            .hole_punch;
        assert!(a.relayed_released + b.relayed_released >= 1, "{a:?} {b:?}");
        request(r.proxy_port).await;
    }

    #[tokio::test]
    async fn an_idle_mux_stream_lets_the_hold_close_the_circuit() {
        let r = rig(
            unpunchable,
            MuxStreamPolicy {
                rotate_after: Duration::from_secs(600),
                idle_close: Duration::from_secs(2),
                check_every: Duration::from_millis(250),
            },
        )
        .await;
        request(r.proxy_port).await;
        assert_eq!(conns(&r.caller, r.server_id).await.len(), 1);

        eventually("the idle circuit to close", || async {
            conns(&r.caller, r.server_id).await.is_empty().then_some(())
        })
        .await;
        let a = r
            .caller
            .network_snapshot()
            .await
            .expect("snapshot")
            .hole_punch;
        let b = r
            .server
            .network_snapshot()
            .await
            .expect("snapshot")
            .hole_punch;
        assert!(a.relayed_idled + b.relayed_idled >= 1, "{a:?} {b:?}");

        // The next request reopens the stream.
        request(r.proxy_port).await;
    }
}
