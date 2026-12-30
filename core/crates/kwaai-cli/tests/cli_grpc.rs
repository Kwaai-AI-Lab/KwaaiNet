//! End to end: the `kwaainet` binary's gRPC-backed commands (#316, T2 and
//! T3) against an in-process daemon stand-in. No docker, no p2p.
//!
//! The stand-in is a tonic server for the real `kwaai.v1.KwaaiNet` service,
//! behind the daemon's own bearer check (`RequireBearer`), listening where a
//! daemon for a temporary KWAAINET_HOME would: `run/kwaai.sock`, or a TCP
//! port. It answers each op with fixed frames describing the same network as
//! the characterization goldens in `tests/golden/`, so a command's stdout is
//! compared with the golden captured from the control-socket code at base
//! `dda1eb7c` — exactly where the inputs line up, masked where they cannot.
//!
//! Each test runs the binary with its own KWAAINET_HOME and environment, so
//! nothing here touches process-wide env.
//!
//! The T5 commands (`p2p peers find/send`, `p2p probe`, `vpk tenant`,
//! `reputation`) have goldens too, but no control-socket capture behind them:
//! those base commands need a live swarm, which this stand-in does not have.
//! Their goldens were written from this binary's output and checked line by
//! line against the base's format strings, which T5 left unchanged.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use kwaai_rpc::auth::RequireBearer;
use kwaai_rpc::v1::error::Code;
use kwaai_rpc::v1::{
    client_frame, kwaai_net_server::KwaaiNet, kwaai_net_server::KwaaiNetServer, server_frame,
    shard_run_request::Route, BlockCoverageUpdate, BlockPeer, ChatMessage, ChatToken, ClientFrame,
    ConnectReply, ConnectedPeer, Done, InferenceEvent, InferenceHop, InferencePhase, NetworkUpdate,
    PingReply, PingRequest, ProcessResources, ReputationPeer, SelfStatus, ServerFrame,
    ShardRunRequest, StatusReply, StoragePeer, StorageReachability, StorageUpdate,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

const NOT_RUNNING: &str = "node not running — run `kwaainet start`";
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// ---------------------------------------------------------------------------
// fixtures — the same network as src/golden.rs
// ---------------------------------------------------------------------------

fn peer(n: u8) -> libp2p::PeerId {
    let mut seed = [0u8; 32];
    seed[0] = n;
    libp2p::identity::Keypair::ed25519_from_bytes(seed)
        .expect("32-byte seed")
        .public()
        .to_peer_id()
}

fn status_reply() -> StatusReply {
    StatusReply {
        server_time: "2026-12-24T10:00:00Z".into(),
        model: "llama3.2:3b".into(),
        uptime_secs: 90_061,
        peer_id: peer(1).to_base58(),
        pid: 4242,
        resources: Some(ProcessResources {
            cpu_percent: 12.345,
            memory_mb: 512.4,
        }),
        ..Default::default()
    }
}

fn network_update() -> NetworkUpdate {
    let relayed = format!("/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit", peer(9));
    let conn = |p: libp2p::PeerId, addr: &str, bootstrap: bool, trusted: bool| ConnectedPeer {
        peer_id: p.to_base58(),
        addr: addr.to_string(),
        is_bootstrap: bootstrap,
        is_trusted_relay: trusted,
        direction: "outbound".into(),
        ..Default::default()
    };
    NetworkUpdate {
        server_time: "2026-12-24T10:00:00Z".into(),
        self_status: Some(SelfStatus {
            peer_id: peer(1).to_base58(),
            listen_addrs: vec![
                "/ip4/203.0.113.7/tcp/8080".into(),
                relayed.clone(),
                "/ip6/2001:db8::7/udp/8080/quic-v1".into(),
            ],
            observed_addrs: vec!["/ip4/203.0.113.99/tcp/1".into()],
            ..Default::default()
        }),
        connected: vec![
            conn(peer(2), "/ip4/192.0.2.2/tcp/8080", true, false),
            conn(peer(3), "/ip4/192.0.2.3/udp/8080/quic-v1", false, true),
            conn(peer(5), "/ip4/192.0.2.5/tcp/8080", false, false),
            conn(peer(4), &relayed, false, false),
            conn(peer(5), &relayed, false, false),
        ],
        ..Default::default()
    }
}

fn storage_peers(resolved: bool) -> Vec<StoragePeer> {
    let r = |reachable: bool| {
        if !resolved {
            StorageReachability::Unknown
        } else if reachable {
            StorageReachability::Reachable
        } else {
            StorageReachability::Unreachable
        }
    };
    let p = |name: &str, id: String, version: &str, tenants: u32, reach: StorageReachability| {
        StoragePeer {
            peer_id: id,
            public_name: name.into(),
            mode: "eve".into(),
            vpk_version: version.into(),
            capacity_gb: 250.0,
            tenant_count: tenants,
            reachability: reach as i32,
            capacity_gb_free: if reach == StorageReachability::Reachable {
                120.25
            } else {
                0.0
            },
            ..Default::default()
        }
    };
    vec![
        p("alpha", peer(6).to_string(), "0.3.1", 2, r(true)),
        p("bravo", peer(7).to_string(), "0.3.1", 0, r(false)),
        p("charlie", "not-a-peer-id".into(), "0.3.1", 1, r(false)),
        p("unknown", "unknown".into(), "unknown", 0, r(false)),
    ]
}

// ---------------------------------------------------------------------------
// the daemon stand-in
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Stub {
    /// What a Connect reports.
    connect: ConnectReply,
    /// The block servers a BlockCoverage reports.
    coverage: Vec<BlockPeer>,
    /// How a ShardRun answers.
    run: RunScript,
    /// Every Connect, PeerHello, PeerCall, DhtLookup, ReputationReset,
    /// BlockCoverage, ShardRun and Cancel request received, for the test
    /// to check.
    seen: std::sync::Arc<std::sync::Mutex<Vec<client_frame::Body>>>,
    /// Answer the T5 ops as a daemon built before them does: it cannot
    /// decode the frame, and says so.
    too_old: bool,
    /// What every PeerCall fails with, if anything.
    peer_call_error: Option<(Code, String)>,
    /// What a peer lookup finds: `None` is "not found".
    dht_found: Option<Vec<String>>,
    /// What a peer lookup fails with, if anything.
    dht_error: Option<(Code, String)>,
    /// The daemon's reputation store; a reset removes from it.
    reputation: std::sync::Arc<std::sync::Mutex<Vec<ReputationPeer>>>,
    /// What a Status answers.
    status: StatusReply,
}

impl Default for Stub {
    fn default() -> Self {
        Self {
            connect: ConnectReply {
                connected: true,
                error: String::new(),
            },
            coverage: coverage(),
            run: RunScript::Complete,
            seen: Default::default(),
            too_old: false,
            peer_call_error: None,
            dht_error: None,
            dht_found: Some(vec![
                "/ip4/192.0.2.8/tcp/8080".into(),
                format!("/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit", peer(9)),
            ]),
            reputation: std::sync::Arc::new(std::sync::Mutex::new(reputation_peers())),
            status: status_reply(),
        }
    }
}

fn reputation_peers() -> Vec<ReputationPeer> {
    vec![
        ReputationPeer {
            peer_id: peer(2).to_base58(),
            public_name: "alpha-node".into(),
            score: 0.8123,
            tier: "TRUSTED".into(),
            sample_count: 12,
            avg_latency_ms: 85.4,
            availability: 1.0,
            throughput_ratio: Some(0.9),
            first_seen_secs: 0,
            last_seen_secs: 0,
        },
        ReputationPeer {
            peer_id: peer(3).to_base58(),
            public_name: "a-very-long-peer-name-indeed".into(),
            score: 0.0,
            tier: "UNKNOWN".into(),
            sample_count: 0,
            avg_latency_ms: 0.0,
            availability: 0.0,
            throughput_ratio: None,
            first_seen_secs: 0,
            last_seen_secs: 0,
        },
    ]
}

const STORAGE_PROTO: &str = "/kwaai/storage/1.0.0";

/// The Eve's tenant list, as its storage handler encodes it.
#[cfg(feature = "storage")]
fn storage_list_reply() -> Vec<u8> {
    #[derive(serde::Serialize)]
    struct StorageResponse {
        ok: bool,
        payload: Vec<u8>,
        error: Option<String>,
    }
    let tenants = vec![
        kwaai_storage::TenantInfo {
            tenant_id: uuid::Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef),
            peer_id: peer(1).to_base58(),
            display_name: Some("docs".into()),
            capacity_limit_mb: 1024,
            status: "active".into(),
            created_at: "2026-12-24T10:00:00Z".into(),
            vector_dimension: 384,
        },
        kwaai_storage::TenantInfo {
            tenant_id: uuid::Uuid::from_u128(1),
            peer_id: peer(1).to_base58(),
            display_name: None,
            capacity_limit_mb: 64,
            status: "suspended".into(),
            created_at: "2026-12-24T10:00:00Z".into(),
            vector_dimension: 384,
        },
    ];
    rmp_serde::to_vec_named(&StorageResponse {
        ok: true,
        payload: rmp_serde::to_vec_named(&tenants).unwrap(),
        error: None,
    })
    .unwrap()
}

#[cfg(not(feature = "storage"))]
fn storage_list_reply() -> Vec<u8> {
    Vec::new()
}

fn op_error(code: Code, message: &str) -> Vec<server_frame::Body> {
    vec![server_frame::Body::Error(kwaai_rpc::v1::Error {
        code: code as i32,
        message: message.into(),
    })]
}

impl Stub {
    /// The T5 ops, or `None` for any other frame.
    fn t5(&self, body: &client_frame::Body) -> Option<Vec<server_frame::Body>> {
        use client_frame::Body as B;
        if !matches!(
            body,
            B::PeerCall(_) | B::DhtLookup(_) | B::ReputationList(_) | B::ReputationReset(_)
        ) {
            return None;
        }
        if self.too_old {
            // What `grpc_server::session` says to a body it cannot decode.
            return Some(op_error(Code::InvalidArgument, "ClientFrame missing body"));
        }
        if !matches!(body, B::ReputationList(_)) {
            self.seen.lock().unwrap().push(body.clone());
        }
        Some(match body {
            B::PeerCall(req) => match &self.peer_call_error {
                Some((code, msg)) => op_error(*code, msg),
                None if req.protocol == STORAGE_PROTO => {
                    vec![server_frame::Body::PeerCall(kwaai_rpc::v1::PeerCallReply {
                        response: storage_list_reply(),
                    })]
                }
                None => vec![server_frame::Body::PeerCall(kwaai_rpc::v1::PeerCallReply {
                    response: b"hi back".to_vec(),
                })],
            },
            B::DhtLookup(_) if self.dht_error.is_some() => {
                let (code, msg) = self.dht_error.clone().unwrap();
                op_error(code, &msg)
            }
            B::DhtLookup(req) => vec![server_frame::Body::DhtLookup(
                kwaai_rpc::v1::DhtLookupReply {
                    peer_found: self.dht_found.is_some(),
                    peer_addrs: self.dht_found.clone().unwrap_or_default(),
                    key: req.peer_id.clone(),
                    ..Default::default()
                },
            )],
            B::ReputationList(_) => vec![server_frame::Body::ReputationList(
                kwaai_rpc::v1::ReputationListReply {
                    peers: self.reputation.lock().unwrap().clone(),
                },
            )],
            B::ReputationReset(req) => {
                let mut peers = self.reputation.lock().unwrap();
                let hit = peers
                    .iter()
                    .position(|p| p.peer_id.starts_with(&req.peer_id))
                    .map(|i| peers.remove(i).peer_id)
                    .unwrap_or_default();
                vec![server_frame::Body::ReputationReset(
                    kwaai_rpc::v1::ReputationResetReply { peer_id: hit },
                )]
            }
            _ => unreachable!(),
        })
    }
}

/// How the stand-in answers a ShardRun.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunScript {
    /// The daemon's telemetry for a two-hop run, two tokens, then Done.
    Complete,
    /// As `Complete` up to the first token, then nothing until a Cancel for
    /// the op arrives — which ends it the way the daemon does, CANCELLED.
    UntilCancelled,
    /// A daemon from before the CLI moved to gRPC: no `max_tokens`, no
    /// SERVERS event, no input-token count.
    OldDaemon,
    /// Nothing serves the model.
    NoPeers,
}

/// Two servers covering 32 blocks — the fixture of the shard goldens in
/// src/golden.rs.
fn coverage() -> Vec<BlockPeer> {
    let p = |n: u8, start: u32, end: u32, name: &str, tier: &str| BlockPeer {
        peer_id: peer(n).to_base58(),
        start_block: start,
        end_block: end,
        public_name: name.into(),
        throughput: 12.5,
        trust_score: if tier.is_empty() { 0.0 } else { 0.9 },
        trust_tier: tier.into(),
        ..Default::default()
    };
    vec![
        p(2, 0, 16, "alpha", "Verified"),
        p(3, 16, 32, "bravo-with-a-very-long-public-name", ""),
    ]
}

/// The frames of one ShardRun, sent as the daemon would, under `id`.
async fn stub_shard_run(
    script: RunScript,
    req: ShardRunRequest,
    id: u64,
    tx: mpsc::Sender<Result<ServerFrame, Status>>,
    cancelled: tokio::sync::oneshot::Receiver<()>,
) {
    let send = |body| {
        let tx = tx.clone();
        async move { tx.send(Ok(frame(id, body))).await.is_ok() }
    };
    let error = |code: Code, message: &str| {
        server_frame::Body::Error(kwaai_rpc::v1::Error {
            code: code as i32,
            message: message.into(),
        })
    };
    if script == RunScript::NoPeers {
        send(error(
            Code::NoPeersForModel,
            "no peers serving model stub-prefix",
        ))
        .await;
        return;
    }
    let old = script == RunScript::OldDaemon;
    let ev = |phase: InferencePhase| InferenceEvent {
        phase: phase as i32,
        ..Default::default()
    };
    let hop = |n: u8, start: u32, end: u32, name: &str, tier: &str| InferenceHop {
        peer_id: peer(n).to_base58(),
        peer_name: name.into(),
        block_start: start,
        block_end: end,
        trust_tier: tier.into(),
        ..Default::default()
    };
    let path = vec![hop(2, 0, 16, "alpha", ""), hop(3, 16, 32, "bravo", "")];
    let mut frames = vec![
        InferenceEvent {
            model: "kwaai-stub/model".into(),
            dht_prefix: "stub-prefix".into(),
            total_blocks: Some(32),
            max_tokens: (!old).then(|| req.max_tokens.unwrap_or(64)),
            ..ev(InferencePhase::Resolved)
        },
        InferenceEvent {
            attempt: Some(1),
            ..ev(InferencePhase::DiscoveryStart)
        },
    ];
    if !old {
        frames.push(InferenceEvent {
            servers: vec![
                hop(2, 0, 16, "alpha", "Verified"),
                hop(3, 16, 32, "bravo", ""),
            ],
            total_blocks: Some(32),
            covered_blocks: Some(32),
            ..ev(InferencePhase::Servers)
        });
    }
    frames.push(InferenceEvent {
        session_id: "77".into(),
        input_tokens: (!old).then_some(3),
        hops: path.clone(),
        ..ev(InferencePhase::ChainPinned)
    });
    for f in frames {
        if !send(server_frame::Body::InferenceEvent(f)).await {
            return;
        }
    }

    let token = |text: &str| {
        server_frame::Body::Token(ChatToken {
            text: text.into(),
            done: false,
            finish_reason: None,
        })
    };
    let hops_for_a_token = || {
        path.iter()
            .enumerate()
            .map(|(i, h)| {
                server_frame::Body::InferenceEvent(InferenceEvent {
                    peer_id: h.peer_id.clone(),
                    peer_name: h.peer_name.clone(),
                    block_start: Some(h.block_start),
                    block_end: Some(h.block_end),
                    duration_ms: Some(10.0 * (i + 1) as f64),
                    ok: true,
                    ..ev(InferencePhase::HopOk)
                })
            })
            .collect::<Vec<_>>()
    };
    for (i, text) in ["Hello", " world"].into_iter().enumerate() {
        for f in hops_for_a_token() {
            send(f).await;
        }
        if !send(token(text)).await {
            return;
        }
        if i == 0 && script == RunScript::UntilCancelled {
            // A run that would go on: hold until the client cancels it.
            if cancelled.await.is_ok() {
                send(error(Code::Cancelled, "cancelled")).await;
            }
            return;
        }
    }
    let route = if req.route == Route::Star as i32 {
        "star"
    } else {
        "chain"
    };
    send(server_frame::Body::InferenceEvent(InferenceEvent {
        route: route.into(),
        ..ev(InferencePhase::Complete)
    }))
    .await;
    send(server_frame::Body::Token(ChatToken {
        text: String::new(),
        done: true,
        finish_reason: Some("stop".into()),
    }))
    .await;
    send(server_frame::Body::Done(Done {})).await;
}

fn frame(id: u64, body: server_frame::Body) -> ServerFrame {
    ServerFrame {
        id,
        body: Some(body),
    }
}

#[tonic::async_trait]
impl KwaaiNet for Stub {
    type SessionStream = ReceiverStream<Result<ServerFrame, Status>>;
    type ChatStream = ReceiverStream<Result<ChatToken, Status>>;

    async fn session(
        &self,
        request: Request<Streaming<ClientFrame>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let mut inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let stub = self.clone();
        tokio::spawn(async move {
            // ShardRun ops still running, by id, for a Cancel to find.
            let mut runs = std::collections::HashMap::new();
            while let Ok(Some(f)) = inbound.message().await {
                let id = f.id;
                let t5 = f.body.as_ref().and_then(|b| stub.t5(b));
                let replies: Vec<server_frame::Body> = match f.body {
                    _ if t5.is_some() => t5.unwrap(),
                    Some(client_frame::Body::ShardRun(req)) => {
                        stub.seen
                            .lock()
                            .unwrap()
                            .push(client_frame::Body::ShardRun(req.clone()));
                        let (cancel, cancelled) = tokio::sync::oneshot::channel();
                        runs.insert(id, cancel);
                        tokio::spawn(stub_shard_run(stub.run, req, id, tx.clone(), cancelled));
                        continue;
                    }
                    Some(client_frame::Body::Cancel(c)) => {
                        stub.seen
                            .lock()
                            .unwrap()
                            .push(client_frame::Body::Cancel(c));
                        let found = runs.remove(&c.target_id).is_some_and(
                            |run: tokio::sync::oneshot::Sender<()>| run.send(()).is_ok(),
                        );
                        match found {
                            // Done for the cancel; the run ends CANCELLED.
                            true => vec![],
                            false => vec![server_frame::Body::Error(kwaai_rpc::v1::Error {
                                code: Code::NotFound as i32,
                                message: "no such op".into(),
                            })],
                        }
                    }
                    Some(body @ client_frame::Body::BlockCoverage(_)) => {
                        stub.seen.lock().unwrap().push(body);
                        vec![server_frame::Body::BlockCoverage(BlockCoverageUpdate {
                            total_blocks: 32,
                            peers: stub.coverage.clone(),
                            ..Default::default()
                        })]
                    }
                    Some(client_frame::Body::Status(_)) => {
                        vec![server_frame::Body::Status(stub.status.clone())]
                    }
                    Some(client_frame::Body::Network(_)) => {
                        vec![server_frame::Body::Network(network_update())]
                    }
                    Some(body @ client_frame::Body::Connect(_)) => {
                        stub.seen.lock().unwrap().push(body);
                        vec![server_frame::Body::Connect(stub.connect.clone())]
                    }
                    Some(body @ client_frame::Body::PeerHello(_)) => {
                        stub.seen.lock().unwrap().push(body);
                        vec![server_frame::Body::PeerHello(
                            kwaai_rpc::v1::PeerHelloReply {
                                response: b"hi back".to_vec(),
                            },
                        )]
                    }
                    Some(client_frame::Body::StorageDiscovery(req)) if req.skip_probes => {
                        vec![server_frame::Body::Storage(StorageUpdate {
                            peers: storage_peers(false),
                            ..Default::default()
                        })]
                    }
                    Some(client_frame::Body::StorageDiscovery(_)) => vec![
                        server_frame::Body::Storage(StorageUpdate {
                            probes_pending: true,
                            peers: storage_peers(false),
                            ..Default::default()
                        }),
                        server_frame::Body::Storage(StorageUpdate {
                            peers: storage_peers(true),
                            ..Default::default()
                        }),
                    ],
                    _ => vec![server_frame::Body::Error(kwaai_rpc::v1::Error {
                        code: kwaai_rpc::v1::error::Code::Unimplemented as i32,
                        message: "not in the stand-in".into(),
                    })],
                };
                let ends_in_error = matches!(replies.last(), Some(server_frame::Body::Error(_)));
                for body in replies {
                    let _ = tx.send(Ok(frame(id, body))).await;
                }
                if !ends_in_error {
                    let _ = tx
                        .send(Ok(frame(id, server_frame::Body::Done(Done {}))))
                        .await;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn chat(
        &self,
        _request: Request<Streaming<ChatMessage>>,
    ) -> Result<Response<Self::ChatStream>, Status> {
        Err(Status::unimplemented("not in the stand-in"))
    }

    async fn ping(&self, _request: Request<PingRequest>) -> Result<Response<PingReply>, Status> {
        Ok(Response::new(PingReply::default()))
    }
}

enum Listen {
    #[cfg(unix)]
    Unix,
    Tcp,
}

/// A temporary KWAAINET_HOME with a stand-in daemon serving it. The server
/// stops when this is dropped.
struct Daemon {
    home: tempfile::TempDir,
    port: Option<u16>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl Daemon {
    /// Serve `stub`, writing `token_file` (if any) where the daemon would.
    async fn start(stub: Stub, listen: Listen, token_file: Option<&str>) -> Self {
        let home = tempfile::tempdir().expect("tempdir");
        let run = home.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        if let Some(t) = token_file {
            kwaai_rpc::auth::write_token_file(&kwaai_rpc::auth::token_path(&run), t).unwrap();
        }
        let svc = KwaaiNetServer::with_interceptor(stub, RequireBearer::new(TOKEN));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut port = None;
        match listen {
            #[cfg(unix)]
            Listen::Unix => {
                let listener = tokio::net::UnixListener::bind(run.join("kwaai.sock")).unwrap();
                let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
                tokio::spawn(
                    tonic::transport::Server::builder()
                        .add_service(svc)
                        .serve_with_incoming_shutdown(incoming, async {
                            let _ = rx.await;
                        }),
                );
            }
            Listen::Tcp => {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                port = Some(listener.local_addr().unwrap().port());
                let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
                tokio::spawn(
                    tonic::transport::Server::builder()
                        .add_service(svc)
                        .serve_with_incoming_shutdown(incoming, async {
                            let _ = rx.await;
                        }),
                );
            }
        }
        Self {
            home,
            port,
            _shutdown: tx,
        }
    }

    fn path(&self) -> &Path {
        self.home.path()
    }
}

// ---------------------------------------------------------------------------
// running the binary
// ---------------------------------------------------------------------------

/// Run `kwaainet <args>` for `home`, with only the env a test chooses.
async fn kwaainet(home: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    tokio::time::timeout(Duration::from_secs(60), command(home, env, args).output())
        .await
        .expect("kwaainet finished in time")
        .expect("kwaainet ran")
}

/// `kwaainet <args>` for `home`, with only the env a test chooses, not yet
/// started.
fn command(home: &Path, env: &[(&str, &str)], args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_kwaainet"));
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("KWAAINET_HOME", home)
        .env("KWAAINET_NO_AUTO_UPDATE", "1")
        .env("RUST_LOG", "off");
    if let Some(p) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", p);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn golden(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.txt"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Assert the command succeeded and printed exactly `expected` on stdout.
#[track_caller]
fn assert_stdout(o: &Output, expected: &str) {
    assert!(
        o.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        o.status.code(),
        stdout(o),
        stderr(o)
    );
    let got = stdout(o);
    if got != expected {
        let line = expected
            .lines()
            .zip(got.lines())
            .position(|(a, b)| a != b)
            .map(|i| i + 1);
        panic!("stdout differs (first at line {line:?})\nexpected:\n{expected}\ngot:\n{got}");
    }
}

/// Drop the lines containing `needle` (for a line whose input the test does
/// not control) — and assert there was one, so the filter cannot go blind.
fn without_line(text: &str, needle: &str) -> String {
    assert!(text.contains(needle), "no {needle:?} line in:\n{text}");
    text.lines()
        .filter(|l| !l.contains(needle))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Assert the clean, single not-running failure.
#[track_caller]
fn assert_not_running(o: &Output) {
    assert!(!o.status.success(), "exit 0 with no daemon:\n{}", stdout(o));
    let err = stderr(o);
    assert_eq!(err.matches(NOT_RUNNING).count(), 1, "stderr:\n{err}");
    assert!(stdout(o).trim().is_empty(), "stdout:\n{}", stdout(o));
}

/// Assert an authentication failure, distinct from not-running.
#[track_caller]
fn assert_auth_error(o: &Output) {
    assert!(
        !o.status.success(),
        "exit 0 despite bad credentials\nstdout:\n{}\nstderr:\n{}",
        stdout(o),
        stderr(o)
    );
    let err = stderr(o);
    assert!(
        err.contains("rejected this client's credentials"),
        "stderr:\n{err}"
    );
    assert!(!err.contains(NOT_RUNNING), "stderr:\n{err}");
}

/// The daemon-requiring commands migrated in T2 and T5.
const DAEMON_COMMANDS: &[&[&str]] = &[
    &[
        "p2p",
        "peers",
        "find",
        "12D3KooWDMCQbZZvLgHiHntG1KwcHoqHPAxL37KvhgibWqFtpqUY",
    ],
    &[
        "p2p",
        "peers",
        "send",
        "--peer",
        "12D3KooWDMCQbZZvLgHiHntG1KwcHoqHPAxL37KvhgibWqFtpqUY",
        "--message",
        "hi",
    ],
    &[
        "p2p",
        "probe",
        "--peer",
        "12D3KooWDMCQbZZvLgHiHntG1KwcHoqHPAxL37KvhgibWqFtpqUY",
    ],
    &[
        "vpk",
        "tenant",
        "list",
        "--eve-peer-id",
        "12D3KooWDMCQbZZvLgHiHntG1KwcHoqHPAxL37KvhgibWqFtpqUY",
    ],
    &["reputation", "reset", "12D3KooW"],
    &["p2p", "info"],
    &["p2p", "peers", "list"],
    &[
        "p2p",
        "peers",
        "connect",
        "--peer",
        "12D3KooWDMCQbZZvLgHiHntG1KwcHoqHPAxL37KvhgibWqFtpqUY",
    ],
    &["vpk", "discover"],
    &["vpk", "discover", "--json"],
    &["health-status"],
];

// ---------------------------------------------------------------------------
// no daemon
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn on_a_fresh_home_daemon_commands_fail_clearly() {
    // No config, no identity, no run/.
    let home = tempfile::tempdir().unwrap();
    for args in DAEMON_COMMANDS {
        let o = kwaainet(home.path(), &[], args).await;
        assert_not_running(&o);
    }
    assert!(
        !home.path().join("config.yaml").exists(),
        "a failed daemon command must not create config.yaml"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_fresh_home_status_reports_not_running() {
    let home = tempfile::tempdir().unwrap();
    let o = kwaainet(home.path(), &[], &["status"]).await;
    assert_stdout(&o, &golden("status_stopped"));

    let o = kwaainet(home.path(), &[], &["status", "--json"]).await;
    let json_golden = golden("status_json");
    let stopped = json_golden.lines().nth(1).expect("second golden line");
    assert_stdout(&o, &format!("{stopped}\n"));
}

// ---------------------------------------------------------------------------
// health-status (#316 T7): the daemon's gRPC Status, never a status file
// ---------------------------------------------------------------------------

/// What an old status file would have said, in both places one ever lived.
/// Nothing writes them any more; if `health-status` printed this, it read one.
const STALE_STATUS: &str =
    r#"{"running":true,"health_monitoring":{"stale_status_file_sentinel":true}}"#;

fn plant_stale_status_files(home: &Path) {
    let run = home.join("run");
    std::fs::create_dir_all(&run).unwrap();
    for name in ["status.json", "kwaainet.status"] {
        std::fs::write(run.join(name), STALE_STATUS).unwrap();
    }
}

#[track_caller]
fn assert_no_stale_status(o: &Output) {
    let all = format!("{}{}", stdout(o), stderr(o));
    assert!(
        !all.contains("stale_status_file_sentinel"),
        "health-status read a status file:\n{all}"
    );
}

/// A Status with every health field set, distinct from its defaults.
fn health_reply() -> StatusReply {
    StatusReply {
        shard_ready: true,
        peer_count: 7,
        bootstrap_total: 3,
        bootstrap_reachable: 2,
        ..status_reply()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn health_status_prints_the_daemons_health_from_grpc_status() {
    let stub = Stub {
        status: health_reply(),
        ..Stub::default()
    };
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    plant_stale_status_files(d.path());
    std::fs::write(
        d.path().join("config.yaml"),
        "health_monitoring:\n  enabled: false\n",
    )
    .unwrap();

    let o = kwaainet(d.path(), &env, &["health-status"]).await;
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let out = stdout(&o);
    // status_reply(): uptime 90061 s, CPU 12.345 %, 512.4 MB.
    for line in [
        "Health Status",
        "  Uptime:      1d 1h 1m 1s\n",
        "  Shard:       ✅ ready\n",
        "  Peers:       7\n",
        "  Bootstrap:   ✅ 2/3 reachable\n",
        "  CPU:         12.3%\n",
        "  Memory:      512 MB\n",
        "  Health monitoring: disabled\n",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_no_stale_status(&o);

    // The other config value: enabled is also the default.
    std::fs::write(
        d.path().join("config.yaml"),
        "health_monitoring:\n  enabled: true\n",
    )
    .unwrap();
    let o = kwaainet(d.path(), &env, &["health-status"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stdout(&o).contains("  Health monitoring: enabled\n"),
        "{}",
        stdout(&o)
    );
}

/// A daemon that predates `resources` and the bootstrap fields: unknown,
/// not zero, and not "healthy".
#[tokio::test(flavor = "multi_thread")]
async fn health_status_from_an_older_daemon_says_unknown() {
    let stub = Stub {
        status: StatusReply {
            uptime_secs: 61,
            ..Default::default()
        },
        ..Stub::default()
    };
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["health-status"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    for line in [
        "  Uptime:      1m 1s\n",
        "  Shard:       ⚫ not ready\n",
        "  Peers:       0\n",
        "  Bootstrap:   unknown (no bootstrap peer ids)\n",
        "  CPU:         n/a\n",
        "  Memory:      n/a\n",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
}

/// No daemon: the clean not-running failure and a non-zero exit, even with
/// a status file on disk that says the node is running.
#[tokio::test(flavor = "multi_thread")]
async fn health_status_with_no_daemon_fails_and_ignores_status_files() {
    let home = tempfile::tempdir().unwrap();
    plant_stale_status_files(home.path());
    let o = kwaainet(home.path(), &[], &["health-status"]).await;
    assert_not_running(&o);
    assert_ne!(o.status.code(), Some(0));
    assert_no_stale_status(&o);

    // And on a port nobody listens on.
    let port = refused_port();
    let o = kwaainet(
        home.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["health-status"],
    )
    .await;
    assert_not_running(&o);
    assert_no_stale_status(&o);
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_fresh_home_node_health_reports_stopped() {
    let home = tempfile::tempdir().unwrap();
    let o = kwaainet(home.path(), &[], &["node-health"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("  kwaainet daemon : ❌ stopped\n"), "{out}");
    assert!(
        out.contains("  p2p node        : ❌ unreachable\n"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tcp_port_nobody_listens_on_is_not_running() {
    let home = tempfile::tempdir().unwrap();
    let port = refused_port();
    for args in DAEMON_COMMANDS {
        let o = kwaainet(home.path(), &[("KWAAINET_GRPC_PORT", &port)], args).await;
        assert_not_running(&o);
    }
    let o = kwaainet(home.path(), &[("KWAAINET_GRPC_PORT", &port)], &["status"]).await;
    assert_stdout(&o, &golden("status_stopped"));
}

/// A port nobody listens on. It is taken from below every OS's ephemeral
/// range (Linux starts at 32768, macOS and Windows at 49152), so a stand-in
/// daemon in a parallel test, which binds port 0, is never given it — a port
/// bound and released from the ephemeral range can be handed straight to one.
/// Each call gets a port of its own, so one test's probe never holds the
/// port another hands to `shard api` (whose port guard would then answer).
fn refused_port() -> String {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(21_000);
    loop {
        let p = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(p < 32_000, "no free port below the ephemeral range");
        if std::net::TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p.to_string();
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_socket_is_not_running() {
    // A daemon that died without cleaning up: the socket file is there, and
    // nothing accepts on it.
    let home = tempfile::tempdir().unwrap();
    let run = home.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    drop(std::os::unix::net::UnixListener::bind(run.join("kwaai.sock")).unwrap());
    assert!(run.join("kwaai.sock").exists());
    let o = kwaainet(home.path(), &[], &["p2p", "info"]).await;
    assert_not_running(&o);
}

// ---------------------------------------------------------------------------
// against the stand-in — output matches the base goldens
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn peers_list_over_the_unix_socket_matches_the_golden() {
    let d = Daemon::start(Stub::default(), Listen::Unix, Some(TOKEN)).await;
    let o = kwaainet(d.path(), &[], &["p2p", "peers", "list"]).await;
    assert_stdout(&o, &golden("p2p_peers_list"));
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_list_over_tcp_matches_the_golden() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "peers", "list"],
    )
    .await;
    assert_stdout(&o, &golden("p2p_peers_list"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_recorded_port_file_is_used_when_there_is_no_socket() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    std::fs::write(
        d.path().join("run/kwaainet.grpc"),
        format!("{}\n", d.port.unwrap()),
    )
    .unwrap();
    let o = kwaainet(d.path(), &[], &["p2p", "peers", "list"]).await;
    assert_stdout(&o, &golden("p2p_peers_list"));
}

#[tokio::test(flavor = "multi_thread")]
async fn p2p_info_matches_the_golden() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let o = kwaainet(d.path(), &[("KWAAINET_GRPC_PORT", &port)], &["p2p", "info"]).await;
    // The IPv6 line reads this home's config, which the golden did not use.
    assert_stdout(
        &Output {
            stdout: without_line(&stdout(&o), "IPv6 mode:").into_bytes(),
            ..o.clone()
        },
        &without_line(&golden("p2p_info_mixed"), "IPv6 mode:"),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_connect_by_peer_matches_the_golden() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let target = peer(2).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "peers", "connect", "--peer", &target],
    )
    .await;
    assert_stdout(&o, &golden("p2p_connect_ok"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_dial_by_peer_matches_the_golden_but_for_the_address() {
    let stub = Stub {
        connect: ConnectReply {
            connected: false,
            error: "dial failed: no addresses".into(),
        },
        ..Stub::default()
    };
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let target = peer(2).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "peers", "connect", "--peer", &target],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    // With no connection made there is no address to show but the one the
    // daemon was asked to dial; the base CLI showed its own DHT pick here.
    let out = stdout(&o);
    assert!(
        out.contains(&format!("  Multiaddr:   /p2p/{target}\n")),
        "{out}"
    );
    let expected = golden("p2p_connect_failed");
    let (exp_out, exp_err): (Vec<&str>, Vec<&str>) =
        expected.lines().partition(|l| !l.starts_with("[stderr] "));
    assert_eq!(
        without_line(&out, "Multiaddr:"),
        without_line(&(exp_out.join("\n") + "\n"), "Multiaddr:")
    );
    assert_eq!(
        stderr(&o).trim_end(),
        exp_err.join("\n").trim_start_matches("[stderr] ")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_connect_by_addr_matches_the_golden() {
    let stub = Stub::default();
    let seen = stub.seen.clone();
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let addr = format!("/ip4/192.0.2.2/tcp/8080/p2p/{}", peer(2));
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "peers", "connect", "--addr", &addr],
    )
    .await;
    assert_stdout(&o, &golden("p2p_connect_ok"));
    // The daemon was asked to dial that address, with the peer id alongside.
    let seen = seen.lock().unwrap();
    match seen.as_slice() {
        [client_frame::Body::Connect(req)] => {
            assert_eq!(req.addr, addr);
            assert_eq!(req.peer_id, peer(2).to_base58());
        }
        other => panic!("expected one Connect, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_connect_with_a_message_matches_the_golden() {
    let stub = Stub::default();
    let seen = stub.seen.clone();
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let addr = format!("/ip4/192.0.2.2/tcp/8080/p2p/{}", peer(2));
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &[
            "p2p",
            "peers",
            "connect",
            "--addr",
            &addr,
            "--message",
            "hello there",
        ],
    )
    .await;
    // The golden's first block: a dial, then a text reply.
    let hello = golden("p2p_connect_hello");
    let sep = format!("{}\n", "─".repeat(69));
    let first_end = hello.find(&sep).expect("separator") + sep.len();
    assert_stdout(&o, &hello[..first_end]);
    let seen = seen.lock().unwrap();
    match seen.as_slice() {
        [client_frame::Body::Connect(_), client_frame::Body::PeerHello(req)] => {
            assert_eq!(req.peer_id, peer(2).to_base58());
            assert_eq!(req.message, b"hello there");
        }
        other => panic!("expected Connect then PeerHello, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn vpk_discover_matches_the_golden() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    let o = kwaainet(d.path(), &env, &["vpk", "discover"]).await;
    assert_stdout(&o, &golden("vpk_discover"));

    let o = kwaainet(d.path(), &env, &["vpk", "discover", "--json"]).await;
    let json = golden("vpk_discover_json");
    assert_stdout(&o, &format!("{}\n", json.lines().next().unwrap()));
}

/// Mask what moves between runs: the values after the PID/uptime/CPU/memory
/// labels, and the same fields in JSON.
fn mask(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut l = line.to_string();
        for label in ["PID:", "Uptime:", "CPU:", "Memory:", "peer ID         :"] {
            if let Some(i) = l.find(label) {
                l = format!("{}{} <masked>", &l[..i], label);
            }
        }
        out.push_str(&l);
        out.push('\n');
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_the_daemon_it_reaches() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    let o = kwaainet(d.path(), &env, &["status"]).await;
    // The golden has a running shard and storage; this home has neither, and
    // its lines for them are the stopped golden's.
    let running = golden("status_running");
    let stopped = golden("status_stopped");
    let daemon_part: String = running
        .lines()
        .take_while(|l| !l.contains("Shard:"))
        .map(|l| format!("{l}\n"))
        .collect();
    let children_part: String = stopped
        .lines()
        .skip_while(|l| !l.contains("Shard:"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_stdout(
        &Output {
            stdout: mask(&stdout(&o)).into_bytes(),
            ..o.clone()
        },
        &mask(&format!("{daemon_part}{children_part}")),
    );
    // Unmasked, the values are the daemon's own.
    let out = stdout(&o);
    assert!(out.contains("  🔢 PID:     4242\n"), "{out}");
    assert!(out.contains("  ⏱️  Uptime:  1d 1h 1m 1s\n"), "{out}");

    let o = kwaainet(d.path(), &env, &["status", "--json"]).await;
    assert_stdout(
        &o,
        "{\"running\":true,\"pid\":4242,\"uptime_secs\":90061,\"cpu_percent\":12.345,\
         \"memory_mb\":512.4,\"shard_running\":false,\"shard_pid\":null}\n",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn node_health_reports_the_daemon_swarm() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    let o = kwaainet(d.path(), &[("KWAAINET_GRPC_PORT", &port)], &["node-health"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("  p2p node        : ✅ running\n"), "{out}");
    assert!(
        out.contains(&format!(
            "  peer ID         : {}\n",
            hex::encode(peer(1).to_bytes())
        )),
        "{out}"
    );
    assert!(out.contains("  connected peers : 5\n"), "{out}");
}

// ---------------------------------------------------------------------------
// credentials
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_token_is_an_auth_error() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, Some(&"f".repeat(64))).await;
    let port = d.port.unwrap().to_string();
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    for args in DAEMON_COMMANDS {
        let o = kwaainet(d.path(), &env, args).await;
        assert_auth_error(&o);
    }
    // status and node-health report too, rather than calling it "not running".
    assert_auth_error(&kwaainet(d.path(), &env, &["status"]).await);
    let o = kwaainet(d.path(), &env, &["node-health"]).await;
    assert_auth_error(&o);
    assert!(
        stdout(&o).contains("Node Health"),
        "the report still prints"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_token_is_an_auth_error() {
    let d = Daemon::start(Stub::default(), Listen::Tcp, None).await;
    let port = d.port.unwrap().to_string();
    let o = kwaainet(d.path(), &[("KWAAINET_GRPC_PORT", &port)], &["p2p", "info"]).await;
    assert_auth_error(&o);
    assert!(stderr(&o).contains("no token file"), "{}", stderr(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_token_file_env_var_is_honoured() {
    // No token under run/, the right one elsewhere.
    let d = Daemon::start(Stub::default(), Listen::Tcp, None).await;
    let elsewhere = tempfile::tempdir().unwrap();
    let file = elsewhere.path().join("token");
    kwaai_rpc::auth::write_token_file(&file, TOKEN).unwrap();
    let port = d.port.unwrap().to_string();
    let o = kwaainet(
        d.path(),
        &[
            ("KWAAINET_GRPC_PORT", &port),
            ("KWAAINET_GRPC_TOKEN_FILE", file.to_str().unwrap()),
        ],
        &["p2p", "peers", "list"],
    )
    .await;
    assert_stdout(&o, &golden("p2p_peers_list"));
}

// ---------------------------------------------------------------------------
// T5: peer_call, dht_lookup and reputation
// ---------------------------------------------------------------------------

/// A stand-in on TCP, and the env that points the binary at it.
async fn t5_daemon(stub: Stub) -> (Daemon, String) {
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    (d, port)
}

fn seen_of(stub: &Stub) -> Vec<client_frame::Body> {
    stub.seen.lock().unwrap().clone()
}

/// Replace every number followed by " ms" with `#`, for the probe's
/// timings; counts and sizes stay.
fn mask_ms(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        let masked: Vec<&str> = words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let numeric = !w.is_empty() && w.chars().all(|c| c.is_ascii_digit() || c == '.');
                if numeric && words.get(i + 1) == Some(&"ms") {
                    "#"
                } else {
                    w
                }
            })
            .collect();
        out.push_str(&masked.join(" "));
        out.push('\n');
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_find_matches_the_golden() {
    let stub = Stub::default();
    let (d, port) = t5_daemon(stub.clone()).await;
    let target = peer(8).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "peers", "find", &target, "--timeout", "7"],
    )
    .await;
    assert_stdout(&o, &golden("p2p_peers_find"));
    // One lookup, by peer id, with the CLI's budget.
    match seen_of(&stub).as_slice() {
        [client_frame::Body::DhtLookup(req)] => {
            assert_eq!(req.peer_id, target);
            assert!(req.key.is_empty());
            assert_eq!(req.timeout_secs, 7);
        }
        other => panic!("expected one DhtLookup, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_find_not_found_and_lookup_errors_read_the_same() {
    let target = peer(8).to_base58();
    let args = ["p2p", "peers", "find", target.as_str(), "--timeout", "7"];
    let (d, port) = t5_daemon(Stub {
        dht_found: None,
        ..Stub::default()
    })
    .await;
    let o = kwaainet(d.path(), &[("KWAAINET_GRPC_PORT", &port)], &args).await;
    assert_stdout(&o, &golden("p2p_peers_find_not_found"));

    // A failed walk is "not found", as it was over the control socket.
    let (d, port) = t5_daemon(Stub {
        dht_error: Some((Code::Unavailable, "query timed out".into())),
        ..Stub::default()
    })
    .await;
    let o2 = kwaainet(d.path(), &[("KWAAINET_GRPC_PORT", &port)], &args).await;
    assert!(o2.status.success(), "{}", stderr(&o2));
    assert_eq!(stdout(&o2), stdout(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_find_with_no_addresses_says_so() {
    let (d, port) = t5_daemon(Stub {
        dht_found: Some(vec![]),
        ..Stub::default()
    })
    .await;
    let target = peer(8).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "peers", "find", &target],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(
        out.contains("  Found in DHT, but no addresses advertised.\n"),
        "{out}"
    );
    assert!(!out.contains("Addresses advertised in DHT"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_send_matches_the_golden() {
    let stub = Stub::default();
    let (d, port) = t5_daemon(stub.clone()).await;
    let target = peer(2).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &[
            "p2p",
            "peers",
            "send",
            "--peer",
            &target,
            "--message",
            "hello",
            "--timeout",
            "4",
        ],
    )
    .await;
    assert_stdout(&o, &golden("p2p_peers_send"));
    // The default protocol is hello, and the daemon gets the CLI's timeout.
    match seen_of(&stub).as_slice() {
        [client_frame::Body::PeerCall(req)] => {
            assert_eq!(req.peer_id, target);
            assert_eq!(req.protocol, "/kwaai/p2p/hello/1.0.0");
            assert_eq!(req.payload, b"hello");
            assert_eq!(req.timeout_ms, 4000);
            assert!(req.addrs.is_empty());
        }
        other => panic!("expected one PeerCall, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn peers_send_reports_each_daemon_error_as_the_base_did() {
    let target = peer(2).to_base58();
    let cases = [
        (
            Code::DeadlineExceeded,
            "timed out",
            "no response within 4s — recipient may not handle this protocol, or the handler \
             hung on the payload. Try a longer --timeout.",
        ),
        (
            Code::PermissionDenied,
            "protocol \"/x\" is not callable through the daemon; allowed: …",
            "protocol \"/x\" is not callable through the daemon; allowed: …",
        ),
        (
            Code::FailedPrecondition,
            "remote error: protocol not supported",
            "call_unary_handler failed: remote error: protocol not supported",
        ),
    ];
    for (code, message, printed) in cases {
        let (d, port) = t5_daemon(Stub {
            peer_call_error: Some((code, message.into())),
            ..Stub::default()
        })
        .await;
        let o = kwaainet(
            d.path(),
            &[("KWAAINET_GRPC_PORT", &port)],
            &[
                "p2p",
                "peers",
                "send",
                "--peer",
                &target,
                "--proto",
                "/x",
                "--message",
                "m",
                "--timeout",
                "4",
            ],
        )
        .await;
        // The base printed these and exited 0; so does this.
        assert!(o.status.success(), "{code:?}: {}", stderr(&o));
        let out = stdout(&o);
        // Errors go to stderr, as print_error always sent them.
        assert!(stderr(&o).contains(printed), "{code:?}:\n{}", stderr(&o));
        assert!(!out.contains("Sent."), "{out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_counts_refusals_of_the_probe_protocol_as_round_trips() {
    let stub = Stub {
        peer_call_error: Some((
            Code::FailedPrecondition,
            "remote error: protocol not supported".into(),
        )),
        ..Stub::default()
    };
    let (d, port) = t5_daemon(stub.clone()).await;
    let target = peer(2).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "probe", "--peer", &target, "--count", "3"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(mask_ms(&stdout(&o)), golden("p2p_probe_refused"));
    // A warm-up plus three, each on the probe protocol.
    let seen = seen_of(&stub);
    assert_eq!(seen.len(), 4, "{seen:?}");
    for body in &seen {
        match body {
            client_frame::Body::PeerCall(req) => {
                assert_eq!(req.protocol, "/kwaai/probe-unrouted/1.0.0");
                assert_eq!(req.timeout_ms, 10_000);
            }
            other => panic!("expected PeerCall, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_of_an_unreachable_peer_stops_after_the_warm_up() {
    let stub = Stub {
        peer_call_error: Some((Code::Unavailable, "no connection to peer".into())),
        ..Stub::default()
    };
    let (d, port) = t5_daemon(stub.clone()).await;
    let target = peer(2).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["p2p", "probe", "--peer", &target],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("could not reach the peer: no connection to peer"),
        "{}",
        stderr(&o)
    );
    assert_eq!(seen_of(&stub).len(), 1);
}

#[cfg(feature = "storage")]
#[tokio::test(flavor = "multi_thread")]
async fn vpk_tenant_list_matches_the_golden() {
    let stub = Stub::default();
    let (d, port) = t5_daemon(stub.clone()).await;
    let eve = peer(6).to_base58();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["vpk", "tenant", "list", "--eve-peer-id", &eve],
    )
    .await;
    assert_stdout(&o, &golden("vpk_tenant_list"));
    match seen_of(&stub).as_slice() {
        [client_frame::Body::PeerCall(req)] => {
            assert_eq!(req.peer_id, eve);
            assert_eq!(req.protocol, STORAGE_PROTO);
        }
        other => panic!("expected one PeerCall, got {other:?}"),
    }
    // And no identity key was created for the CLI's own peer id: the daemon
    // reported it.
    assert!(!d.path().join("identity.key").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn reputation_list_and_show_come_from_the_daemon() {
    let (d, port) = t5_daemon(Stub::default()).await;
    // A file the daemon's answer must win over.
    seed_reputation_file(d.path());
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    let o = kwaainet(d.path(), &env, &["reputation", "list"]).await;
    assert_stdout(&o, &golden("reputation_list"));

    let prefix = &peer(2).to_base58()[..14];
    let o = kwaainet(d.path(), &env, &["reputation", "show", prefix]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = without_line(&without_line(&stdout(&o), "First seen:"), "Last seen:");
    assert_eq!(out, golden("reputation_show"));
}

/// A `reputation.json` with one peer the stand-in does not know.
fn seed_reputation_file(home: &Path) -> String {
    let id = peer(7).to_base58();
    let obs = serde_json::json!({"timestamp_secs": 1, "latency_ms": 120.0, "success": true});
    let file = serde_json::json!({
        "peers": {
            id.clone(): {
                "peer_id_b58": id,
                "public_name": "from-the-file",
                "observations": [obs, obs, obs, obs, obs, obs],
                "first_seen_secs": 1,
                "last_seen_secs": 1,
            }
        },
        "max_observations": 100,
    });
    std::fs::write(home.join("reputation.json"), file.to_string()).unwrap();
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn reputation_list_reads_the_file_with_no_daemon_or_an_old_one() {
    // No daemon.
    let home = tempfile::tempdir().unwrap();
    let id = seed_reputation_file(home.path());
    let offline = kwaainet(home.path(), &[], &["reputation", "list"]).await;
    assert!(offline.status.success(), "{}", stderr(&offline));
    let out = stdout(&offline);
    assert!(out.contains("from-the-file"), "{out}");
    assert!(out.contains(&id[..12]), "{out}");
    assert!(out.contains("  1 peer(s) observed.\n"), "{out}");

    // A daemon that predates ReputationList: the same, from the same file.
    let (d, port) = t5_daemon(Stub {
        too_old: true,
        ..Stub::default()
    })
    .await;
    seed_reputation_file(d.path());
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    let old = kwaainet(d.path(), &env, &["reputation", "list"]).await;
    assert_stdout(&old, &out);

    let show = kwaainet(d.path(), &env, &["reputation", "show", &id[..14]]).await;
    assert!(show.status.success(), "{}", stderr(&show));
    assert!(stdout(&show).contains(&format!("  ID:           {id}\n")));
}

#[tokio::test(flavor = "multi_thread")]
async fn reputation_reset_is_applied_by_the_daemon() {
    let stub = Stub::default();
    let (d, port) = t5_daemon(stub.clone()).await;
    let file_before = seed_reputation_file(d.path());
    let file_text = std::fs::read_to_string(d.path().join("reputation.json")).unwrap();
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    let full = peer(2).to_base58();

    let o = kwaainet(d.path(), &env, &["reputation", "reset", &full[..14]]).await;
    assert_stdout(&o, &format!("  ✅ Cleared reputation data for: {full}\n"));
    // The daemon's store lost the peer; the CLI did not touch the file.
    assert!(stub
        .reputation
        .lock()
        .unwrap()
        .iter()
        .all(|p| p.peer_id != full));
    assert_eq!(
        std::fs::read_to_string(d.path().join("reputation.json")).unwrap(),
        file_text
    );
    let _ = file_before;

    // A second reset finds nothing.
    let o = kwaainet(d.path(), &env, &["reputation", "reset", &full[..14]]).await;
    assert_stdout(
        &o,
        &format!("  ⚠️  No reputation data for peer: {}\n", &full[..14]),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reputation_reset_needs_a_current_daemon() {
    // No daemon: refused, and the file is left alone.
    let home = tempfile::tempdir().unwrap();
    let id = seed_reputation_file(home.path());
    let before = std::fs::read_to_string(home.path().join("reputation.json")).unwrap();
    let o = kwaainet(home.path(), &[], &["reputation", "reset", &id]).await;
    assert_not_running(&o);
    assert_eq!(
        std::fs::read_to_string(home.path().join("reputation.json")).unwrap(),
        before
    );

    // An old daemon: told to restart it, rather than writing behind its back.
    let (d, port) = t5_daemon(Stub {
        too_old: true,
        ..Stub::default()
    })
    .await;
    let id = seed_reputation_file(d.path());
    let before = std::fs::read_to_string(d.path().join("reputation.json")).unwrap();
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["reputation", "reset", &id],
    )
    .await;
    assert!(!o.status.success(), "{}", stdout(&o));
    assert!(
        stderr(&o).contains("the running node predates this command"),
        "{}",
        stderr(&o)
    );
    assert_eq!(
        std::fs::read_to_string(d.path().join("reputation.json")).unwrap(),
        before
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_daemon_is_named_for_find_and_send() {
    let (d, port) = t5_daemon(Stub {
        too_old: true,
        ..Stub::default()
    })
    .await;
    let env = [("KWAAINET_GRPC_PORT", port.as_str())];
    let target = peer(2).to_base58();
    for args in [
        vec!["p2p", "peers", "find", target.as_str()],
        vec![
            "p2p",
            "peers",
            "send",
            "--peer",
            target.as_str(),
            "--message",
            "m",
        ],
    ] {
        let o = kwaainet(d.path(), &env, &args).await;
        assert!(!o.status.success(), "{args:?}: {}", stdout(&o));
        assert!(
            stderr(&o).contains("the running node predates this command"),
            "{args:?}: {}",
            stderr(&o)
        );
    }
}

// ---------------------------------------------------------------------------
// shard commands (#316 T3): run, chain, gap, circuit create, api
// ---------------------------------------------------------------------------

/// The shard commands that need the daemon. `shard api` gets a free port of
/// its own so the port guard does not answer first.
fn shard_commands() -> Vec<Vec<String>> {
    let api_port = refused_port();
    [
        &["shard", "run", "hi"][..],
        &["shard", "chain"],
        &["shard", "gap"],
        &["shard", "circuit", "create"],
        &["shard", "api", "--port", &api_port],
    ]
    .iter()
    .map(|a| a.iter().map(|s| s.to_string()).collect())
    .collect()
}

/// Assert a shard command's not-running failure: a non-zero exit and one
/// `Error:` line saying the node is not running — the shard commands' own
/// wording ("KwaaiNet node is not running", after the start/status/logs
/// hints) or the T2 one.
#[track_caller]
fn assert_shard_not_running(args: &[String], o: &Output) {
    assert!(
        !o.status.success(),
        "{args:?}: exit 0 with no daemon:\n{}",
        stdout(o)
    );
    let err = stderr(o);
    let errors: Vec<&str> = err.lines().filter(|l| l.starts_with("Error: ")).collect();
    let not_running = format!("Error: {NOT_RUNNING}");
    match errors.as_slice() {
        [e] if *e == "Error: KwaaiNet node is not running" => {
            assert!(
                err.contains("Cannot connect to the KwaaiNet node"),
                "{args:?}: stderr:\n{err}"
            );
            assert!(
                stdout(o).contains("kwaainet start --daemon"),
                "{args:?}: stdout:\n{}",
                stdout(o)
            );
        }
        [e] if *e == not_running => {}
        _ => panic!("{args:?}: expected one not-running error, stderr:\n{err}"),
    }
    assert!(!err.contains("panicked"), "{args:?}: stderr:\n{err}");
}

async fn run_shard(home: &Path, env: &[(&str, &str)], args: &[String]) -> Output {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    kwaainet(home, env, &args).await
}

#[tokio::test(flavor = "multi_thread")]
async fn on_a_fresh_home_shard_commands_fail_clearly() {
    for args in shard_commands() {
        // No config, no identity, no run/ — a new home for each command.
        let home = tempfile::tempdir().unwrap();
        let o = run_shard(home.path(), &[], &args).await;
        assert_shard_not_running(&args, &o);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_socket_is_not_running_for_shard_commands() {
    for args in shard_commands() {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        drop(std::os::unix::net::UnixListener::bind(run.join("kwaai.sock")).unwrap());
        let o = run_shard(home.path(), &[], &args).await;
        assert_shard_not_running(&args, &o);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_port_is_not_running_for_shard_commands() {
    let port = refused_port();
    for args in shard_commands() {
        let home = tempfile::tempdir().unwrap();
        let o = run_shard(home.path(), &[("KWAAINET_GRPC_PORT", &port)], &args).await;
        assert_shard_not_running(&args, &o);
    }
}

/// The daemon, with its port in the env for the binary.
async fn shard_daemon(stub: Stub) -> (Daemon, String) {
    let d = Daemon::start(stub, Listen::Tcp, Some(TOKEN)).await;
    let port = d.port.unwrap().to_string();
    (d, port)
}

fn seen_frames(seen: &std::sync::Mutex<Vec<client_frame::Body>>) -> Vec<client_frame::Body> {
    seen.lock().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_chain_renders_the_daemons_coverage_as_the_golden() {
    for (extra, name) in [
        (&[][..], "shard_chain_full"),
        (&["--total-blocks", "40"][..], "shard_chain_oversized"),
    ] {
        let stub = Stub::default();
        let seen = stub.seen.clone();
        let (d, port) = shard_daemon(stub).await;
        let mut args = vec!["shard", "chain", "--dht-prefix", "test-prefix"];
        args.extend_from_slice(extra);
        let o = kwaainet(d.path(), &[("KWAAINET_GRPC_PORT", &port)], &args).await;
        assert!(o.status.success(), "{}", stderr(&o));
        let out = stdout(&o);
        let total = if extra.is_empty() { "32" } else { "40" };
        assert!(out.contains("🗺  KwaaiNet Block Circuit"), "{out}");
        assert!(
            out.contains(&format!(
                "  Model prefix: test-prefix\n  Querying {total} blocks from DHT…\n\n"
            )),
            "{out}"
        );
        assert!(out.ends_with(&golden(name)), "{name}:\n{out}");
        // Asked for the prefix and block count it printed.
        match seen_frames(&seen).as_slice() {
            [client_frame::Body::BlockCoverage(req)] => {
                assert_eq!(req.dht_prefix.as_deref(), Some("test-prefix"));
                assert_eq!(req.total_blocks, Some(total.parse().unwrap()));
                assert!(!req.subscribe, "a one-shot snapshot");
            }
            other => panic!("expected one BlockCoverage, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_chain_with_no_servers_is_the_empty_golden() {
    let (d, port) = shard_daemon(Stub {
        coverage: vec![],
        ..Stub::default()
    })
    .await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "chain"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stdout(&o).ends_with(&golden("shard_chain_empty")),
        "{}",
        stdout(&o)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_gap_reports_this_node_and_the_others() {
    let stub = Stub::default();
    let seen = stub.seen.clone();
    let (d, port) = shard_daemon(stub).await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "gap"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    // This node is the daemon's, from Status.
    assert!(
        out.contains(&format!("  Peer ID:      {}\n", peer(1).to_base58())),
        "{out}"
    );
    assert!(out.contains("  Other nodes visible: 2\n"), "{out}");
    for p in &coverage() {
        assert!(
            out.contains(&format!(
                "    {} → [{}, {})\n",
                p.peer_id, p.start_block, p.end_block
            )),
            "{out}"
        );
    }
    assert!(out.contains("Would serve ["), "{out}");
    // The query is for the prefix the header names.
    let prefix = out
        .lines()
        .find_map(|l| l.strip_prefix("  DHT prefix:   "))
        .expect("a DHT prefix line");
    let seen = seen_frames(&seen);
    match seen.as_slice() {
        [client_frame::Body::BlockCoverage(req)] => {
            assert_eq!(req.dht_prefix.as_deref(), Some(prefix));
        }
        other => panic!("expected one BlockCoverage, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_circuit_create_pins_a_path_and_saves_it() {
    let stub = Stub::default();
    let seen = stub.seen.clone();
    let (d, port) = shard_daemon(stub).await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "circuit", "create", "--ttl-minutes", "5"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("  Found 2 node(s)\n"), "{out}");
    assert!(out.contains("    [ 1] blocks   0– 15  alpha\n"), "{out}");
    assert!(
        out.contains("    [ 2] blocks  16– 31  bravo-with-a-very-long-public-name\n"),
        "{out}"
    );
    assert!(out.contains("  TTL: 5 minutes\n"), "{out}");
    let id = out
        .lines()
        .find_map(|l| {
            l.split("Circuit ")
                .nth(1)
                .and_then(|r| r.strip_suffix(" established"))
        })
        .expect("an established line")
        .to_string();
    // Saved where `shard run --circuit` (in the daemon) reads it.
    let saved = std::fs::read_to_string(d.path().join("run/circuits.json")).unwrap();
    assert!(saved.contains(&id), "{saved}");
    // Each server was dialled through the daemon, by peer id (no addresses
    // were published).
    let seen = seen_frames(&seen);
    let dialled: Vec<&str> = seen
        .iter()
        .filter_map(|b| match b {
            client_frame::Body::Connect(c) => Some(c.peer_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        dialled,
        [peer(2).to_base58(), peer(3).to_base58()],
        "{seen:?}"
    );
}

/// Only the path's remote hops are dialled (#354), and a path wholly this
/// node's own — `shard.local_route: prefer`, the default — dials nobody.
#[tokio::test(flavor = "multi_thread")]
async fn shard_circuit_create_dials_only_its_path() {
    let server = |n: u8, start: u32, end: u32| BlockPeer {
        peer_id: peer(n).to_base58(),
        start_block: start,
        end_block: end,
        public_name: format!("node-{n}"),
        ..Default::default()
    };
    let remotes = [server(2, 0, 16), server(3, 16, 32)];
    let cases = [
        (
            "an unneeded server",
            server(4, 0, 8),
            vec![peer(2), peer(3)],
        ),
        ("our own full shard", server(1, 0, 32), vec![]),
    ];
    for (what, extra, expected) in cases {
        let stub = Stub {
            coverage: remotes.iter().cloned().chain([extra]).collect(),
            ..Stub::default()
        };
        let seen = stub.seen.clone();
        let (d, port) = shard_daemon(stub).await;
        let o = kwaainet(
            d.path(),
            &[("KWAAINET_GRPC_PORT", &port)],
            &["shard", "circuit", "create"],
        )
        .await;
        assert!(o.status.success(), "{what}: {}", stderr(&o));
        let dialled: Vec<String> = seen_frames(&seen)
            .iter()
            .filter_map(|b| match b {
                client_frame::Body::Connect(c) => Some(c.peer_id.clone()),
                _ => None,
            })
            .collect();
        let expected: Vec<String> = expected.iter().map(|p| p.to_base58()).collect();
        assert_eq!(dialled, expected, "{what}: {}", stdout(&o));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_circuit_create_with_an_unmatched_filter_fails() {
    let (d, port) = shard_daemon(Stub::default()).await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "circuit", "create", "--name-filter", "zulu"],
    )
    .await;
    assert!(!o.status.success());
    assert!(
        stderr(&o).contains("No block servers matched name filter \"zulu\""),
        "{}",
        stderr(&o)
    );
    assert!(!d.path().join("run/circuits.json").exists());
}

/// The one ShardRun the stand-in received.
fn the_shard_run(seen: &std::sync::Mutex<Vec<client_frame::Body>>) -> ShardRunRequest {
    let runs: Vec<ShardRunRequest> = seen_frames(seen)
        .into_iter()
        .filter_map(|b| match b {
            client_frame::Body::ShardRun(r) => Some(r),
            _ => None,
        })
        .collect();
    match runs.as_slice() {
        [r] => r.clone(),
        other => panic!("expected one ShardRun, got {other:?}"),
    }
}

/// Assert each of `lines` appears in `out`, in this order.
#[track_caller]
fn assert_in_order(out: &str, lines: &[&str]) {
    let mut from = 0;
    for l in lines {
        match out[from..].find(l) {
            Some(i) => from += i + l.len(),
            None => panic!("{l:?} missing, or out of order, in:\n{out}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_run_renders_the_daemons_run_for_each_route() {
    for route in ["chain", "star"] {
        let stub = Stub::default();
        let seen = stub.seen.clone();
        let (d, port) = shard_daemon(stub).await;
        let o = kwaainet(
            d.path(),
            &[("KWAAINET_GRPC_PORT", &port)],
            &[
                "shard",
                "run",
                "hi there",
                "--route",
                route,
                "--max-tokens",
                "5",
                "--stats",
            ],
        )
        .await;
        assert!(o.status.success(), "{route}: {}", stderr(&o));
        let out = stdout(&o);
        assert_in_order(
            &out,
            &[
                "🔗 KwaaiNet Distributed Inference",
                "  Model:        kwaai-stub/model\n",
                "  DHT prefix:   stub-prefix\n",
                "  Total blocks: 32\n",
                "  Prompt:       \"hi there\"\n",
                "  Discovering block circuit from DHT…2 node(s)\n",
                "  [ 1] blocks   0– 15  ",
                "(alpha)  Verified\n",
                "  [ 2] blocks  16– 31  ",
                "(bravo)\n",
                "  Input tokens: 3\n",
                "  Session ID:   77\n",
                "  Max tokens:   5\n",
                "  Pinned path:\n",
                "    [ 1] blocks   0– 15  alpha\n",
                "    [ 2] blocks  16– 31  bravo\n",
                "  Assistant:\n",
                "  Hello world",
                "Generated 2 tok",
                "  ── Timing ",
                "  Hops:                 2\n",
                &format!("  Route:         {route}\n"),
                "  ── Per-hop (decode avg) ",
                "  [0] alpha ",
                "  [1] bravo ",
            ],
        );
        assert!(!out.contains("predates"), "{out}");
        assert!(stderr(&o).trim().is_empty(), "{}", stderr(&o));

        // Everything the user typed went in the request, nothing else.
        let req = the_shard_run(&seen);
        assert_eq!(req.content, "hi there");
        assert_eq!(req.role, "user");
        assert!(req.events, "the CLI renders from the run's events");
        assert_eq!(req.max_tokens, Some(5));
        let want = if route == "star" {
            Route::Star
        } else {
            Route::Chain
        };
        assert_eq!(req.route, want as i32);
        assert_eq!(req.session_id, None);
        assert_eq!(req.circuit_id, None);
        assert_eq!(req.model_path, None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_run_without_flags_leaves_them_to_the_daemon() {
    let stub = Stub::default();
    let seen = stub.seen.clone();
    let (d, port) = shard_daemon(stub).await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "run", "hi"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    // The daemon's default, reported in RESOLVED.
    assert!(
        stdout(&o).contains("  Max tokens:   64\n"),
        "{}",
        stdout(&o)
    );
    assert!(!stdout(&o).contains("── Timing"), "no --stats");
    let req = the_shard_run(&seen);
    assert_eq!(req.route, Route::Default as i32);
    assert_eq!(req.max_tokens, None);
    assert_eq!(req.total_blocks, None);
    assert_eq!(req.name_filter, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_run_against_an_older_daemon_warns_and_still_renders() {
    let (d, port) = shard_daemon(Stub {
        run: RunScript::OldDaemon,
        ..Stub::default()
    })
    .await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "run", "hi"],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(
        format!("{out}{}", stderr(&o)).contains("predates `shard run` options over gRPC"),
        "{out}"
    );
    // No SERVERS event: CHAIN_PINNED closes the open "Discovering…" line.
    assert_in_order(
        &out,
        &[
            "  Discovering block circuit from DHT…\n",
            "  Input tokens: 0\n",
            "  Max tokens:   (node default)\n",
            "  Hello world",
            "Generated 2 tok",
        ],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_run_with_no_servers_says_so_and_succeeds() {
    let (d, port) = shard_daemon(Stub {
        run: RunScript::NoPeers,
        ..Stub::default()
    })
    .await;
    let o = kwaainet(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "run", "hi"],
    )
    .await;
    // As before the move: nothing to run on is a finding, not a failure.
    assert!(o.status.success(), "{}", stderr(&o));
    let all = format!("{}{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("no nodes found\n"), "{all}");
    assert!(
        all.contains("No block servers found in DHT for this model."),
        "{all}"
    );
}

/// Start `shard run` on a run that never ends, wait for its first token,
/// SIGINT it — the process group (a terminal's Ctrl-C) or the pid alone
/// (`kill -INT`) — and return what it printed and what the daemon saw.
#[cfg(unix)]
async fn interrupted_run(group: bool) -> (Output, Vec<client_frame::Body>) {
    use nix::sys::signal::{kill, killpg, Signal};
    use nix::unistd::Pid;

    let stub = Stub {
        run: RunScript::UntilCancelled,
        ..Stub::default()
    };
    let seen = stub.seen.clone();
    let (d, port) = shard_daemon(stub).await;
    let mut cmd = command(
        d.path(),
        &[("KWAAINET_GRPC_PORT", &port)],
        &["shard", "run", "hi"],
    );
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        // Its own group, as a foreground job is.
        .process_group(0);
    let child = cmd.spawn().expect("kwaainet started");
    let pid = Pid::from_raw(child.id().expect("a pid") as i32);

    // The run is open on the daemon (so the handler is installed) and the
    // stand-in has sent its first token.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !seen_frames(&seen)
        .iter()
        .any(|b| matches!(b, client_frame::Body::ShardRun(_)))
    {
        assert!(std::time::Instant::now() < deadline, "no ShardRun arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    if group {
        killpg(pid, Signal::SIGINT).expect("signal the group");
    } else {
        kill(pid, Signal::SIGINT).expect("signal the pid");
    }
    let o = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("kwaainet exited after the interrupt")
        .expect("kwaainet ran");
    let seen = seen_frames(&seen);
    drop(d);
    (o, seen)
}

#[cfg(unix)]
#[track_caller]
fn assert_cancelled_cleanly(o: &Output, seen: &[client_frame::Body]) {
    assert_eq!(
        o.status.code(),
        Some(130),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        o.status,
        stdout(o),
        stderr(o)
    );
    // It got as far as streaming before the interrupt.
    assert!(stdout(o).contains("  Hello"), "{}", stdout(o));
    assert!(!stdout(o).contains("Generated"), "{}", stdout(o));
    // The daemon was told to stop the run — op 1, the ShardRun.
    let cancels: Vec<u64> = seen
        .iter()
        .filter_map(|b| match b {
            client_frame::Body::Cancel(c) => Some(c.target_id),
            _ => None,
        })
        .collect();
    assert_eq!(cancels, [1], "{seen:?}");
    let err = stderr(o);
    assert!(!err.contains("Error:"), "a cancel is not an error:\n{err}");
    assert!(!err.contains("panicked"), "{err}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_on_the_process_group_cancels_the_run_and_exits_130() {
    let (o, seen) = interrupted_run(true).await;
    assert_cancelled_cleanly(&o, &seen);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigint_to_the_pid_cancels_the_run_and_exits_130() {
    let (o, seen) = interrupted_run(false).await;
    assert_cancelled_cleanly(&o, &seen);
}
