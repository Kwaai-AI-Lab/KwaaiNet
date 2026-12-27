//! The CLI's client for the local daemon's gRPC API — the same authenticated
//! `kwaai.v1.KwaaiNet` service KwaaiNetGUI drives (#316).
//!
//! Three things every command needs, built once here:
//!
//! * **Finding the daemon** the way the GUI does
//!   (`lib/src/chat/kwaai_rpc_client.dart`): the Unix socket
//!   `<KWAAINET_HOME>/run/kwaai.sock`, unless a TCP port is asked for
//!   (`KWAAINET_GRPC_PORT`, or `grpc_port` in config.yaml), in which case
//!   `127.0.0.1:<port>`. With no socket the port the daemon recorded in
//!   `run/kwaainet.grpc` is used. Windows has no socket and goes straight to
//!   TCP.
//! * **Authenticating** with the per-start bearer token in
//!   `run/kwaainet.token` (or the file `KWAAINET_GRPC_TOKEN_FILE` names).
//! * **One operation** on the multiplexed `Session` stream: send a single
//!   `ClientFrame`, read `ServerFrame`s for its id until `Done` or `Error`.
//!
//! Failures come back as [`RpcError`]. Whatever says "no daemon here" — no
//! socket, no port file, a refused connection — is the single
//! [`RpcError::NotRunning`]; a rejected or missing token is the distinct
//! [`RpcError::Auth`]. Both make the command exit non-zero.
//!
//! Nothing here writes config.yaml: CLI flags are ephemeral overrides.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kwaai_rpc::auth::BearerAuth;
use kwaai_rpc::tonic::service::interceptor::InterceptedService;
use kwaai_rpc::v1::{client_frame, kwaai_net_client::KwaaiNetClient, server_frame, ClientFrame};
use tonic::transport::Channel;

/// The one message for "there is no daemon to talk to".
pub const NOT_RUNNING: &str = "node not running — run `kwaainet start`";

/// Env var naming the daemon's TCP port. Same name the daemon and the GUI use.
pub const GRPC_PORT_ENV: &str = crate::grpc_server::GRPC_PORT_ENV;

/// How long to wait for the daemon to accept a connection. Local, so a
/// healthy daemon answers in milliseconds; this only bounds a wedged one.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a call to the daemon did not produce a result.
#[derive(Debug)]
pub enum RpcError {
    /// No daemon is listening for this KWAAINET_HOME.
    NotRunning,
    /// A daemon answered but did not accept our token, or there is no token
    /// to present.
    Auth(String),
    /// The operation ran and failed: the daemon's `Error` frame.
    Op {
        code: kwaai_rpc::v1::error::Code,
        message: String,
    },
    /// The connection broke, or the daemon said something we cannot read.
    Transport(String),
    /// The running daemon does not know this operation: it predates the
    /// binary asking (updated without a restart). It answers an unknown
    /// `ClientFrame` body with INVALID_ARGUMENT "ClientFrame missing body".
    TooOld,
    /// The operation was cancelled because the user interrupted it (SIGINT):
    /// the daemon acknowledged the cancel, or did not within a grace period.
    #[cfg_attr(not(feature = "rag"), allow(dead_code))]
    Interrupted,
}

/// What a daemon says to a `ClientFrame` body it cannot decode — an
/// operation added after it was built.
const UNKNOWN_OP: &str = "ClientFrame missing body";

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::NotRunning => f.write_str(NOT_RUNNING),
            RpcError::Auth(detail) => write!(
                f,
                "the running node rejected this client's credentials ({detail}) — \
                 check that KWAAINET_HOME (or KWAAINET_GRPC_TOKEN_FILE) points at \
                 the node's own run/kwaainet.token"
            ),
            RpcError::Op { code, message } => {
                write!(f, "the node reported {}: {message}", code.as_str_name())
            }
            RpcError::Transport(detail) => write!(f, "talking to the node failed: {detail}"),
            RpcError::TooOld => f.write_str(
                "the running node predates this command — restart it (`kwaainet restart`) \
                 so it runs the installed binary",
            ),
            RpcError::Interrupted => f.write_str("interrupted"),
        }
    }
}

impl std::error::Error for RpcError {}

/// Where a daemon listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    #[cfg_attr(not(unix), allow(dead_code))]
    Unix(PathBuf),
    Tcp(u16),
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "unix:{}", p.display()),
            Endpoint::Tcp(port) => write!(f, "127.0.0.1:{port}"),
        }
    }
}

/// Everything endpoint resolution reads, gathered so a test can supply it
/// without touching process-wide env.
#[derive(Debug, Clone)]
pub struct Locator {
    /// The KwaaiNet home (`KWAAINET_HOME`, else `~/.kwaainet`).
    pub home: PathBuf,
    /// A TCP port asked for explicitly: `KWAAINET_GRPC_PORT`, then
    /// `grpc_port` in config.yaml. Port 0 (an ephemeral bind) names no port
    /// a client can dial, so it counts as no override.
    pub port_override: Option<u16>,
}

impl Locator {
    /// The locator for this process: env, then config.yaml.
    pub fn from_env() -> Self {
        let home = crate::config::kwaainet_dir();
        let from_env = std::env::var(GRPC_PORT_ENV)
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok());
        let port_override = from_env
            .or_else(|| configured_grpc_port(&home.join("config.yaml")))
            .filter(|p| *p != 0);
        Self {
            home,
            port_override,
        }
    }

    fn run_dir(&self) -> PathBuf {
        self.home.join("run")
    }

    /// Where the daemon for this home should be listening, or
    /// [`RpcError::NotRunning`] when nothing says one is.
    pub fn resolve(&self) -> Result<Endpoint, RpcError> {
        if let Some(port) = self.port_override {
            return Ok(Endpoint::Tcp(port));
        }
        #[cfg(unix)]
        {
            let sock = self.run_dir().join("kwaai.sock");
            if sock.exists() {
                return Ok(Endpoint::Unix(sock));
            }
        }
        // The port the daemon bound. Not a guess at 8093: another home's
        // daemon may hold the default, and answering for it would be worse
        // than saying nothing is running here.
        match read_port_file(&self.run_dir().join("kwaainet.grpc")) {
            Some(port) => Ok(Endpoint::Tcp(port)),
            None => Err(RpcError::NotRunning),
        }
    }

    /// The bearer token to present, read via
    /// [`kwaai_rpc::auth::client_token`] (honours `KWAAINET_GRPC_TOKEN_FILE`).
    fn token(&self) -> Result<String, RpcError> {
        kwaai_rpc::auth::client_token(&self.run_dir()).map_err(|e| {
            RpcError::Auth(match e.kind() {
                std::io::ErrorKind::NotFound => "no token file".to_string(),
                _ => format!("token file unreadable: {e}"),
            })
        })
    }
}

/// `grpc_port` from config.yaml, read without creating or rewriting the file.
fn configured_grpc_port(path: &Path) -> Option<u16> {
    #[derive(serde::Deserialize)]
    struct GrpcPortOnly {
        grpc_port: Option<u16>,
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_yaml::from_str::<GrpcPortOnly>(&text).ok()?.grpc_port
}

fn read_port_file(path: &Path) -> Option<u16> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Is this connect failure "nobody is listening"?
fn is_not_listening(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::AddrNotAvailable
            );
        }
        cur = e.source();
    }
    false
}

fn from_status(status: tonic::Status) -> RpcError {
    match status.code() {
        tonic::Code::Unauthenticated => RpcError::Auth(status.message().to_string()),
        // A daemon going away between connect and call.
        tonic::Code::Unavailable => RpcError::NotRunning,
        _ => RpcError::Transport(status.to_string()),
    }
}

type Inner = KwaaiNetClient<InterceptedService<Channel, BearerAuth>>;

/// An authenticated connection to the local daemon.
///
/// Cheap to clone: clones share one channel, and each operation opens its own
/// `Session` stream on it, so clones can run operations concurrently.
#[derive(Clone)]
pub struct RpcClient {
    inner: Inner,
}

impl RpcClient {
    /// Connect to this home's daemon, as env and config.yaml describe it.
    pub async fn connect() -> Result<Self, RpcError> {
        Self::connect_with(&Locator::from_env()).await
    }

    pub async fn connect_with(loc: &Locator) -> Result<Self, RpcError> {
        let endpoint = loc.resolve()?;
        let channel = open_channel(&endpoint).await?;
        // After the connect, so a home with no daemon says "not running"
        // rather than "no token": the daemon removes its token on shutdown.
        let token = loc.token()?;
        let auth = BearerAuth::new(&token).map_err(|e| RpcError::Auth(e.to_string()))?;
        Ok(Self {
            inner: KwaaiNetClient::with_interceptor(channel, auth)
                .max_decoding_message_size(crate::grpc_server::SESSION_MAX_MESSAGE_BYTES)
                .max_encoding_message_size(crate::grpc_server::SESSION_MAX_MESSAGE_BYTES),
        })
    }

    /// Run one operation to completion and return every reply body it
    /// produced before `Done`. An `Error` frame becomes [`RpcError::Op`].
    pub async fn call(
        &mut self,
        body: client_frame::Body,
    ) -> Result<Vec<server_frame::Body>, RpcError> {
        let mut replies = Vec::new();
        self.call_streaming(body, |b| replies.push(b)).await?;
        Ok(replies)
    }

    /// As [`Self::call`], handing each reply body to `on_reply` as it lands.
    pub async fn call_streaming(
        &mut self,
        body: client_frame::Body,
        mut on_reply: impl FnMut(server_frame::Body),
    ) -> Result<(), RpcError> {
        let mut op = self.open(body).await?;
        while let Some(reply) = op.next().await? {
            on_reply(reply);
        }
        Ok(())
    }

    /// Start one operation and hand back its reply stream, for a caller
    /// that has to interleave the replies with something else — Ctrl-C, an
    /// HTTP client going away — and may need to [`Op::cancel`] it.
    pub async fn open(&mut self, body: client_frame::Body) -> Result<Op, RpcError> {
        // Room for the request and a later Cancel, so neither waits on the
        // daemon reading the first.
        let (tx, rx) = tokio::sync::mpsc::channel::<ClientFrame>(2);
        tx.send(ClientFrame {
            id: Op::ID,
            body: Some(body),
        })
        .await
        .map_err(|_| RpcError::Transport("request channel closed".into()))?;

        let replies = self
            .inner
            .session(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .map_err(from_status)?
            .into_inner();
        Ok(Op {
            tx,
            replies,
            finished: false,
        })
    }

    /// `BlockCoverage`, one-shot: a single `BlockCoverageUpdate`. Unset
    /// fields are the daemon's configured model.
    pub async fn block_coverage(
        &mut self,
        dht_prefix: Option<&str>,
        total_blocks: Option<u32>,
    ) -> Result<kwaai_rpc::v1::BlockCoverageUpdate, RpcError> {
        let replies = self
            .call(client_frame::Body::BlockCoverage(
                kwaai_rpc::v1::BlockCoverageRequest {
                    dht_prefix: dht_prefix.map(str::to_string),
                    total_blocks,
                    subscribe: false,
                    interval_secs: 0,
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::BlockCoverage(u) => Some(u),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no BlockCoverageUpdate before Done".into()))
    }

    /// `Status`: one `StatusReply`.
    pub async fn status(&mut self) -> Result<kwaai_rpc::v1::StatusReply, RpcError> {
        let replies = self
            .call(client_frame::Body::Status(kwaai_rpc::v1::StatusRequest {}))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::Status(s) => Some(s),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no StatusReply before Done".into()))
    }

    /// `Network`, one-shot: a single `NetworkUpdate`.
    pub async fn network(&mut self) -> Result<kwaai_rpc::v1::NetworkUpdate, RpcError> {
        let replies = self
            .call(client_frame::Body::Network(kwaai_rpc::v1::NetworkRequest {
                subscribe: false,
                interval_secs: 0,
            }))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::Network(n) => Some(n),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no NetworkUpdate before Done".into()))
    }

    /// `Connect`: dial `peer_id` — at `addr` as given when one is passed
    /// (a full multiaddr ending in `/p2p/<peer_id>`), else resolved through
    /// the DHT by the daemon.
    pub async fn connect_peer(
        &mut self,
        peer_id: &str,
        addr: Option<&str>,
    ) -> Result<kwaai_rpc::v1::ConnectReply, RpcError> {
        let replies = self
            .call(client_frame::Body::Connect(kwaai_rpc::v1::ConnectRequest {
                peer_id: peer_id.to_string(),
                addr: addr.unwrap_or_default().to_string(),
                addrs: Vec::new(),
            }))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::Connect(c) => Some(c),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no ConnectReply before Done".into()))
    }

    /// `Connect` by id, with `addrs` recorded first as ways to reach the
    /// peer (the control socket's `CONNECT` with addresses).
    pub async fn connect_peer_with_addrs(
        &mut self,
        peer_id: &str,
        addrs: &[String],
    ) -> Result<kwaai_rpc::v1::ConnectReply, RpcError> {
        let replies = self
            .call(client_frame::Body::Connect(kwaai_rpc::v1::ConnectRequest {
                peer_id: peer_id.to_string(),
                addr: String::new(),
                addrs: addrs.to_vec(),
            }))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::Connect(c) => Some(c),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no ConnectReply before Done".into()))
    }

    /// `PeerCall`: one unary request to `peer_id` on `protocol`, sent by the
    /// daemon; the peer's reply bytes. `timeout` of `None` takes the daemon's
    /// unary budget. A failed call is [`RpcError::Op`] carrying the
    /// transport's own text — see `PeerCallReply` in the proto for the codes.
    pub async fn peer_call(
        &mut self,
        peer_id: &str,
        protocol: &str,
        payload: &[u8],
        addrs: &[String],
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>, RpcError> {
        let timeout_ms = timeout
            .map(|t| t.as_millis().clamp(1, u32::MAX as u128) as u32)
            .unwrap_or(0);
        let replies = self
            .call(client_frame::Body::PeerCall(
                kwaai_rpc::v1::PeerCallRequest {
                    peer_id: peer_id.to_string(),
                    protocol: protocol.to_string(),
                    payload: payload.to_vec(),
                    addrs: addrs.to_vec(),
                    timeout_ms,
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::PeerCall(r) => Some(r.response),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no PeerCallReply before Done".into()))
    }

    /// `DhtLookup` for a peer id: what a Kademlia walk found for it.
    pub async fn dht_find_peer(
        &mut self,
        peer_id: &str,
        timeout_secs: u32,
    ) -> Result<kwaai_rpc::v1::DhtLookupReply, RpcError> {
        let replies = self
            .call(client_frame::Body::DhtLookup(
                kwaai_rpc::v1::DhtLookupRequest {
                    peer_id: peer_id.to_string(),
                    timeout_secs,
                    ..Default::default()
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::DhtLookup(r) => Some(r),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no DhtLookupReply before Done".into()))
    }

    /// `ReputationList`: the daemon's reputation store, highest score first.
    pub async fn reputation_list(
        &mut self,
    ) -> Result<Vec<kwaai_rpc::v1::ReputationPeer>, RpcError> {
        let replies = self
            .call(client_frame::Body::ReputationList(
                kwaai_rpc::v1::ReputationListRequest {},
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::ReputationList(r) => Some(r.peers),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no ReputationListReply before Done".into()))
    }

    /// `ReputationReset`: the full id cleared, or `None` when nothing matched.
    pub async fn reputation_reset(&mut self, peer_id: &str) -> Result<Option<String>, RpcError> {
        let replies = self
            .call(client_frame::Body::ReputationReset(
                kwaai_rpc::v1::ReputationResetRequest {
                    peer_id: peer_id.to_string(),
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::ReputationReset(r) => {
                    Some((!r.peer_id.is_empty()).then_some(r.peer_id))
                }
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no ReputationResetReply before Done".into()))
    }

    /// `PeerHello`: one call on `peer_id`'s hello handler; the peer's reply.
    pub async fn peer_hello(&mut self, peer_id: &str, message: &[u8]) -> Result<Vec<u8>, RpcError> {
        let replies = self
            .call(client_frame::Body::PeerHello(
                kwaai_rpc::v1::PeerHelloRequest {
                    peer_id: peer_id.to_string(),
                    message: message.to_vec(),
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::PeerHello(h) => Some(h.response),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no PeerHelloReply before Done".into()))
    }

    /// `ConfigGet`: the file, the running snapshot, and pending restarts.
    /// An empty `key` asks for the whole document.
    #[allow(dead_code)] // the GUI's call today; `config show` stays file-only
    pub async fn config_get(
        &mut self,
        key: &str,
    ) -> Result<kwaai_rpc::v1::ConfigGetReply, RpcError> {
        let replies = self
            .call(client_frame::Body::ConfigGet(
                kwaai_rpc::v1::ConfigGetRequest {
                    key: key.to_string(),
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::ConfigGet(r) => Some(r),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no ConfigGetReply before Done".into()))
    }

    /// `ConfigSet`: validate, write config.yaml, swap the daemon's snapshot.
    pub async fn config_set(
        &mut self,
        req: kwaai_rpc::v1::ConfigSetRequest,
    ) -> Result<kwaai_rpc::v1::ConfigChange, RpcError> {
        let replies = self.call(client_frame::Body::ConfigSet(req)).await?;
        Self::config_change(replies)
    }

    /// `ConfigReload`: the daemon re-reads config.yaml.
    #[allow(dead_code)] // the GUI's call after its own edits
    pub async fn config_reload(&mut self) -> Result<kwaai_rpc::v1::ConfigChange, RpcError> {
        let replies = self
            .call(client_frame::Body::ConfigReload(
                kwaai_rpc::v1::ConfigReloadRequest {},
            ))
            .await?;
        Self::config_change(replies)
    }

    fn config_change(
        replies: Vec<server_frame::Body>,
    ) -> Result<kwaai_rpc::v1::ConfigChange, RpcError> {
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::ConfigChange(c) => Some(c),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no ConfigChange before Done".into()))
    }

    /// `StorageDiscovery`, one round: the last `StorageUpdate` of the round
    /// (the resolved one, unless `skip_probes`, when there is only one).
    pub async fn storage_discovery(
        &mut self,
        skip_probes: bool,
    ) -> Result<kwaai_rpc::v1::StorageUpdate, RpcError> {
        let replies = self
            .call(client_frame::Body::StorageDiscovery(
                kwaai_rpc::v1::StorageDiscoveryRequest {
                    subscribe: false,
                    interval_secs: 0,
                    skip_probes,
                },
            ))
            .await?;
        replies
            .into_iter()
            .filter_map(|b| match b {
                server_frame::Body::Storage(s) => Some(s),
                _ => None,
            })
            .next_back()
            .ok_or_else(|| RpcError::Transport("no StorageUpdate before Done".into()))
    }
}

/// The upload window of `rag_ingest`: pieces that may be unacknowledged.
/// Matches the daemon's buffer (`RAG_UPLOAD_BUFFER`); a client that overruns
/// it fails the ingest.
#[cfg(feature = "rag")]
const RAG_UPLOAD_WINDOW: usize = 8;

/// Bytes per `rag_ingest_data` piece: well under the 4 MiB frame limit.
#[cfg(feature = "rag")]
const RAG_PIECE_BYTES: usize = 256 * 1024;

/// How long an interrupted operation waits for the daemon to confirm its
/// cancel before the command gives up on it.
#[cfg(feature = "rag")]
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// The RAG writes. These need a daemon at `rag_api_version` 1 or later; the
/// caller checks with [`RpcClient::rag_api_version`] first.
#[cfg(feature = "rag")]
impl RpcClient {
    /// `RagStatus` with `capabilities_only`: the writer surface the daemon
    /// serves. 0 for a daemon that predates the field.
    pub async fn rag_api_version(&mut self) -> Result<u32, RpcError> {
        let replies = self
            .call(client_frame::Body::RagStatus(
                kwaai_rpc::v1::RagStatusRequest {
                    capabilities_only: true,
                },
            ))
            .await?;
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::RagStatus(s) => Some(s.rag_api_version),
                _ => None,
            })
            .ok_or_else(|| RpcError::Transport("no RagStatusUpdate before Done".into()))
    }

    /// `RagIngest`: upload `data` as the document `req` describes, within
    /// the daemon's upload window, and return its reply. Every other reply
    /// body (progress, notes) goes to `on_event` as it lands. When
    /// `interrupt` resolves the ingest is cancelled and the result is
    /// [`RpcError::Interrupted`].
    pub async fn rag_ingest(
        &mut self,
        req: kwaai_rpc::v1::RagIngestRequest,
        data: &[u8],
        interrupt: impl std::future::Future<Output = ()>,
        mut on_event: impl FnMut(server_frame::Body),
    ) -> Result<kwaai_rpc::v1::RagIngestReply, RpcError> {
        let mut reply = None;
        self.run_cancellable(
            client_frame::Body::RagIngest(req),
            data,
            interrupt,
            |b| match b {
                server_frame::Body::RagIngest(r) => reply = Some(r),
                other => on_event(other),
            },
        )
        .await?;
        reply.ok_or_else(|| RpcError::Transport("no RagIngestReply before Done".into()))
    }

    /// `RagReembed`, cancelled like [`Self::rag_ingest`] when `interrupt`
    /// resolves. Progress and notes go to `on_event`.
    pub async fn rag_reembed(
        &mut self,
        req: kwaai_rpc::v1::RagReembedRequest,
        interrupt: impl std::future::Future<Output = ()>,
        mut on_event: impl FnMut(server_frame::Body),
    ) -> Result<kwaai_rpc::v1::RagReembedReply, RpcError> {
        let mut reply = None;
        self.run_cancellable(
            client_frame::Body::RagReembed(req),
            &[],
            interrupt,
            |b| match b {
                server_frame::Body::RagReembed(r) => reply = Some(r),
                other => on_event(other),
            },
        )
        .await?;
        reply.ok_or_else(|| RpcError::Transport("no RagReembedReply before Done".into()))
    }

    /// One operation whose request is followed by `data` as `rag_ingest_data`
    /// pieces (none when empty), each acknowledged by a RECEIVING progress
    /// frame. `interrupt` resolving sends a `Cancel` for the op and waits up
    /// to [`CANCEL_GRACE`] for the daemon to end it.
    async fn run_cancellable(
        &mut self,
        request: client_frame::Body,
        data: &[u8],
        interrupt: impl std::future::Future<Output = ()>,
        mut on_reply: impl FnMut(server_frame::Body),
    ) -> Result<(), RpcError> {
        use kwaai_rpc::v1::{rag_progress::RagPhase, Cancel, RagIngestData};

        const OP_ID: u64 = 1;
        const CANCEL_ID: u64 = 2;
        let closed = || RpcError::Transport("request channel closed".into());

        let (tx, rx) = tokio::sync::mpsc::channel::<ClientFrame>(RAG_UPLOAD_WINDOW + 2);
        tx.send(ClientFrame {
            id: OP_ID,
            body: Some(request),
        })
        .await
        .map_err(|_| closed())?;
        let mut replies = self
            .inner
            .session(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .map_err(from_status)?
            .into_inner();

        let mut pieces = data.chunks(RAG_PIECE_BYTES);
        let mut unacked = 0usize;
        let mut cancel_deadline: Option<tokio::time::Instant> = None;
        let interrupt = std::pin::pin!(interrupt);
        let mut interrupt = interrupt;
        loop {
            if cancel_deadline.is_none() {
                while unacked < RAG_UPLOAD_WINDOW {
                    let Some(piece) = pieces.next() else { break };
                    tx.send(ClientFrame {
                        id: OP_ID,
                        body: Some(client_frame::Body::RagIngestData(RagIngestData {
                            data: piece.to_vec(),
                        })),
                    })
                    .await
                    .map_err(|_| closed())?;
                    unacked += 1;
                }
            }
            let next = tokio::select! {
                biased;
                _ = &mut interrupt, if cancel_deadline.is_none() => {
                    let _ = tx
                        .send(ClientFrame {
                            id: CANCEL_ID,
                            body: Some(client_frame::Body::Cancel(Cancel { target_id: OP_ID })),
                        })
                        .await;
                    cancel_deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                    continue;
                }
                _ = tokio::time::sleep_until(
                    cancel_deadline.unwrap_or_else(tokio::time::Instant::now)
                ), if cancel_deadline.is_some() => return Err(RpcError::Interrupted),
                next = replies.message() => next,
            };
            let cancelled = cancel_deadline.is_some();
            let frame = match next {
                Ok(Some(frame)) => frame,
                Ok(None) if cancelled => return Err(RpcError::Interrupted),
                Ok(None) => {
                    return Err(RpcError::Transport(
                        "the node closed the session before the operation finished".into(),
                    ))
                }
                Err(_) if cancelled => return Err(RpcError::Interrupted),
                Err(status) => return Err(from_status(status)),
            };
            if frame.id != OP_ID {
                continue;
            }
            match frame.body {
                Some(server_frame::Body::Done(_)) => break,
                Some(server_frame::Body::Error(_)) if cancelled => {
                    return Err(RpcError::Interrupted)
                }
                Some(server_frame::Body::Error(e))
                    if e.code == kwaai_rpc::v1::error::Code::InvalidArgument as i32
                        && e.message == UNKNOWN_OP =>
                {
                    return Err(RpcError::TooOld)
                }
                Some(server_frame::Body::Error(e)) => {
                    return Err(RpcError::Op {
                        code: kwaai_rpc::v1::error::Code::try_from(e.code)
                            .unwrap_or(kwaai_rpc::v1::error::Code::Unknown),
                        message: e.message,
                    })
                }
                Some(server_frame::Body::RagProgress(p))
                    if p.phase == RagPhase::Receiving as i32 =>
                {
                    unacked = unacked.saturating_sub(1);
                    on_reply(server_frame::Body::RagProgress(p));
                }
                Some(other) => on_reply(other),
                None => {}
            }
        }
        drop(tx);
        Ok(())
    }
}

/// One operation in flight on its own `Session`.
///
/// Holding it keeps our half of the session open; dropping it closes that
/// half, which the daemon reads as the client leaving and stops the op. An
/// explicit [`Op::cancel`] says so first, and lets the caller wait for the
/// daemon to confirm.
pub struct Op {
    tx: tokio::sync::mpsc::Sender<ClientFrame>,
    replies: tonic::Streaming<kwaai_rpc::v1::ServerFrame>,
    finished: bool,
}

impl Op {
    /// The operation's id on its session.
    const ID: u64 = 1;
    /// The id the Cancel frame travels under (its own one-shot op).
    const CANCEL_ID: u64 = 2;

    /// The next reply body, `None` once the op has ended with `Done`. An
    /// `Error` frame ends it as [`RpcError::Op`]. Cancel-safe: a `select!`
    /// that drops this future loses no frame.
    pub async fn next(&mut self) -> Result<Option<server_frame::Body>, RpcError> {
        if self.finished {
            return Ok(None);
        }
        loop {
            let frame = match self.replies.message().await {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    self.finished = true;
                    return Err(RpcError::Transport(
                        "the node closed the session before the operation finished".into(),
                    ));
                }
                Err(status) => {
                    self.finished = true;
                    return Err(from_status(status));
                }
            };
            // The Cancel frame's own acknowledgement, and anything else
            // that is not this op.
            if frame.id != Self::ID {
                continue;
            }
            match frame.body {
                Some(server_frame::Body::Done(_)) => {
                    self.finished = true;
                    return Ok(None);
                }
                Some(server_frame::Body::Error(e))
                    if e.code == kwaai_rpc::v1::error::Code::InvalidArgument as i32
                        && e.message == UNKNOWN_OP =>
                {
                    self.finished = true;
                    return Err(RpcError::TooOld);
                }
                Some(server_frame::Body::Error(e)) => {
                    self.finished = true;
                    return Err(RpcError::Op {
                        code: kwaai_rpc::v1::error::Code::try_from(e.code)
                            .unwrap_or(kwaai_rpc::v1::error::Code::Unknown),
                        message: e.message,
                    });
                }
                Some(other) => return Ok(Some(other)),
                None => {}
            }
        }
    }

    /// Ask the daemon to stop the op, then wait up to `grace` for it to say
    /// it has (its `Error(CANCELLED)`, or a `Done` that crossed the Cancel).
    /// Replies still in flight are discarded. Returns whether the daemon
    /// confirmed in time; either way the op is over for this client.
    pub async fn cancel(&mut self, grace: Duration) -> bool {
        if self.finished {
            return true;
        }
        let sent = self
            .tx
            .send(ClientFrame {
                id: Self::CANCEL_ID,
                body: Some(client_frame::Body::Cancel(kwaai_rpc::v1::Cancel {
                    target_id: Self::ID,
                })),
            })
            .await
            .is_ok();
        if !sent {
            return false;
        }
        let drain = async {
            loop {
                match self.next().await {
                    Ok(Some(_)) => continue,
                    Ok(None) => return true,
                    Err(RpcError::Op { .. }) => return true,
                    Err(_) => return false,
                }
            }
        };
        let confirmed = tokio::time::timeout(grace, drain).await.unwrap_or(false);
        self.finished = true;
        confirmed
    }
}

async fn open_channel(endpoint: &Endpoint) -> Result<Channel, RpcError> {
    let connect_err = |e: tonic::transport::Error| {
        if is_not_listening(&e) {
            RpcError::NotRunning
        } else {
            RpcError::Transport(format!("connecting to {endpoint}: {e}"))
        }
    };
    match endpoint {
        Endpoint::Tcp(port) => {
            tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
                .map_err(|e| RpcError::Transport(e.to_string()))?
                .connect_timeout(CONNECT_TIMEOUT)
                .connect()
                .await
                .map_err(connect_err)
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            use hyper_util::rt::TokioIo;
            let dial = path.clone();
            // The URI is a placeholder: the connector ignores it and dials
            // the socket.
            tonic::transport::Endpoint::from_static("http://[::]:50051")
                .connect_timeout(CONNECT_TIMEOUT)
                .connect_with_connector(tower::service_fn(move |_| {
                    let dial = dial.clone();
                    async move {
                        Ok::<_, std::io::Error>(TokioIo::new(
                            tokio::net::UnixStream::connect(dial).await?,
                        ))
                    }
                }))
                .await
                .map_err(connect_err)
        }
        #[cfg(not(unix))]
        Endpoint::Unix(_) => Err(RpcError::NotRunning),
    }
}

/// Turn an [`RpcError`] into the command's error, so `main` prints it and
/// exits non-zero.
pub fn fail(e: RpcError) -> anyhow::Error {
    anyhow::Error::new(e)
}
