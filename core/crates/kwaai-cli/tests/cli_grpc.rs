//! End to end: the `kwaainet` binary's gRPC-backed commands (#316, T2)
//! against an in-process daemon stand-in. No docker, no p2p.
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
    ChatMessage, ChatToken, ClientFrame, ConnectReply, ConnectedPeer, Done, NetworkUpdate,
    PingReply, PingRequest, ProcessResources, ReputationPeer, SelfStatus, ServerFrame, StatusReply,
    StoragePeer, StorageReachability, StorageUpdate,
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
    /// Every Connect, PeerHello, PeerCall, DhtLookup and ReputationReset
    /// request received, for the test to check.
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
}

impl Default for Stub {
    fn default() -> Self {
        Self {
            connect: ConnectReply {
                connected: true,
                error: String::new(),
            },
            seen: Default::default(),
            too_old: false,
            peer_call_error: None,
            dht_error: None,
            dht_found: Some(vec![
                "/ip4/192.0.2.8/tcp/8080".into(),
                format!("/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit", peer(9)),
            ]),
            reputation: std::sync::Arc::new(std::sync::Mutex::new(reputation_peers())),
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
            while let Ok(Some(f)) = inbound.message().await {
                let id = f.id;
                let t5 = f.body.as_ref().and_then(|b| stub.t5(b));
                let replies: Vec<server_frame::Body> = match f.body {
                    _ if t5.is_some() => t5.unwrap(),
                    Some(client_frame::Body::Status(_)) => {
                        vec![server_frame::Body::Status(status_reply())]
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
    tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .expect("kwaainet finished in time")
        .expect("kwaainet ran")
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
    // Bound then released: a port that refuses.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    for args in DAEMON_COMMANDS {
        let o = kwaainet(home.path(), &[("KWAAINET_GRPC_PORT", &port)], args).await;
        assert_not_running(&o);
    }
    let o = kwaainet(home.path(), &[("KWAAINET_GRPC_PORT", &port)], &["status"]).await;
    assert_stdout(&o, &golden("status_stopped"));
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
