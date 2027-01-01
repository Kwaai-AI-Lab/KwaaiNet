//! The `Network` service: the node's own view of peers and the DHT.
//!
//! [`Network`] is the interface, in plain types; [`LocalNetwork`] is the
//! node's implementation, over its own swarm handle and DHT store. The gRPC
//! adapter, behind the `grpc` feature, only converts messages (`grpc.rs`).
//! The old `Session` requests for the network view, a connect and the DHT
//! records call the same [`LocalNetwork`] methods.
//!
//! The daemon returns data here; wording it for a terminal is the command
//! line's job.

pub mod peer_call;
pub mod view;

#[cfg(feature = "grpc")]
pub mod grpc;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use libp2p::{Multiaddr, PeerId};
use tokio::sync::RwLock;

use crate::dht_records::{DhtKnownKey, DhtRecord};
use crate::hivemind::DHTStorage;
use crate::peers_view::KnownPeers;
use crate::{NetworkHandle, P2PError};

pub use view::{ConnectedView, PeersView, RoutingView, SelfView};

/// The hello protocol: a peer logs the message it is sent. The same ID the
/// control socket's `hello` module serves.
pub const HELLO_PROTO: &str = "/kwaai/p2p/hello/1.0.0";

/// Why a `Network` request did not produce a result. Each variant is one
/// gRPC status code and `ErrorInfo` reason; see `proto/network.proto`.
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    /// The swarm has not started yet. Retrying is right.
    #[error("the p2p node is still starting; retry shortly")]
    NotReady,
    /// A peer id, address or key id that does not parse.
    #[error("{0}")]
    InvalidArgument(String),
    /// `PeerCall` on a protocol outside the fixed list. Nothing was sent.
    #[error("{}", peer_call::refusal(.0))]
    ProtocolRefused(String),
    /// `PeerCall` aimed at this node's own peer id. Nothing was sent.
    #[error("peer_call does not call this node's own peer id")]
    OwnPeer,
    /// A `PeerCall` or `PeerHello` payload over
    /// [`peer_call::MAX_PAYLOAD_BYTES`]. Nothing was sent.
    #[error("the payload is {len} bytes; peer_call sends at most {max}")]
    TooLarge { len: usize, max: usize },
    /// A peer's reply over [`peer_call::MAX_REPLY_BYTES`]. Unlike
    /// [`NetworkError::TooLarge`], the call crossed the network; only the
    /// reply is dropped. Same reason, `TOO_LARGE`, told apart by the
    /// `direction` entry in its `ErrorInfo`.
    #[error("the peer's reply is {len} bytes; a peer call hands back at most {max}")]
    ReplyTooLarge { len: usize, max: usize },
    /// No answer within the budget.
    #[error("no reply within {} ms", .0.as_millis())]
    Timeout(Duration),
    /// The DHT walk finished without finding the peer.
    #[error("not found in the DHT: {0}")]
    NotFound(String),
    /// The peer refused the protocol: it serves no such handler. The call
    /// still crossed the network and came back.
    #[error("remote does not support protocol {0}")]
    Unsupported(String),
    /// The peer's handler ran and returned its error arm, verbatim.
    #[error("remote handler error: {0}")]
    Remote(String),
    /// The peer, or the way to it, failed; the transport's own error.
    #[error("{0}")]
    Peer(#[from] P2PError),
}

impl NetworkError {
    /// The `ErrorInfo` reason this error travels under.
    pub fn reason(&self) -> Reason {
        match self {
            Self::NotReady => Reason::NotReady,
            Self::InvalidArgument(_) => Reason::InvalidArgument,
            Self::ProtocolRefused(_) => Reason::ProtocolRefused,
            Self::OwnPeer => Reason::OwnPeer,
            Self::TooLarge { .. } | Self::ReplyTooLarge { .. } => Reason::TooLarge,
            Self::Timeout(_) => Reason::Timeout,
            Self::NotFound(_) => Reason::NotFound,
            Self::Unsupported(_) => Reason::PeerRefused,
            Self::Remote(_) => Reason::PeerError,
            Self::Peer(P2PError::Timeout(_)) => Reason::Timeout,
            // A protocol-level answer from the peer. Unary calls never land
            // here: they keep refusal and handler error apart (`unary`).
            Self::Peer(P2PError::Protocol(_)) => Reason::PeerRefused,
            Self::Peer(P2PError::InvalidAddress(_)) => Reason::InvalidArgument,
            Self::Peer(_) => Reason::Unreachable,
        }
    }
}

/// The typed kinds of failure, as the `ErrorInfo` reason names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NotReady,
    InvalidArgument,
    ProtocolRefused,
    OwnPeer,
    TooLarge,
    Timeout,
    /// The peer refused the protocol.
    PeerRefused,
    /// The peer's handler answered with its error arm.
    PeerError,
    Unreachable,
    NotFound,
}

impl Reason {
    pub const ALL: [Reason; 10] = [
        Self::NotReady,
        Self::InvalidArgument,
        Self::ProtocolRefused,
        Self::OwnPeer,
        Self::TooLarge,
        Self::Timeout,
        Self::PeerRefused,
        Self::PeerError,
        Self::Unreachable,
        Self::NotFound,
    ];

    /// The wire spelling, fixed by `proto/network.proto`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotReady => "NOT_READY",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::ProtocolRefused => "PROTOCOL_REFUSED",
            Self::OwnPeer => "OWN_PEER",
            Self::TooLarge => "TOO_LARGE",
            Self::Timeout => "TIMEOUT",
            Self::PeerRefused => "PEER_REFUSED",
            Self::PeerError => "PEER_ERROR",
            Self::Unreachable => "UNREACHABLE",
            Self::NotFound => "NOT_FOUND",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

/// A dial: a full multiaddr as given, or a peer id to resolve.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectTarget {
    /// base58. Resolved through the DHT when `addr` is empty.
    pub peer_id: String,
    /// A full multiaddr ending in `/p2p/<peer>`, dialled as given.
    pub addr: String,
    /// Addresses to record for `peer_id` before a routed dial.
    pub addrs: Vec<String>,
}

/// One `PeerCall`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerCall {
    pub peer_id: String,
    pub protocol: String,
    pub payload: Vec<u8>,
    /// 0 uses the node's unary request timeout.
    pub timeout_ms: u32,
}

/// A `DhtRecords` query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DhtRecordsQuery {
    /// Hex DHT ids; empty lists every record.
    pub key_ids: Vec<String>,
    pub include_values: bool,
    /// 0 means [`DHT_RECORDS_DEFAULT_LIMIT`].
    pub limit: u32,
}

/// The records this node holds, as far as one reply carries them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DhtRecordsView {
    pub records: Vec<DhtRecord>,
    pub known_keys: Vec<DhtKnownKey>,
    /// Before the limit was applied.
    pub total_records: u32,
    pub values_truncated: bool,
}

/// Records returned when a query names no limit, and the ceiling any limit is
/// clamped to. A reply has to fit one gRPC frame (4 MiB by default); the
/// store's own bound is a million entries.
pub const DHT_RECORDS_DEFAULT_LIMIT: usize = 500;
pub const DHT_RECORDS_MAX_LIMIT: usize = 5_000;

/// How long a `DhtLookup` waits when the request names no timeout, and the
/// most it waits whatever it names.
pub const DHT_LOOKUP_DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
pub const DHT_LOOKUP_MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// The node's own view of peers and the DHT.
#[async_trait]
pub trait Network: Send + Sync + 'static {
    /// This node, its connections and its routing table.
    async fn peers(&self) -> Result<PeersView, NetworkError>;

    /// Dial a peer. Already being connected is success.
    async fn connect(&self, target: ConnectTarget) -> Result<(), NetworkError>;

    /// One call on a peer's hello handler; the peer's reply bytes.
    async fn peer_hello(&self, peer_id: &str, message: Vec<u8>) -> Result<Vec<u8>, NetworkError>;

    /// One unary request on a protocol from [`peer_call::ALLOWED_PROTOCOLS`].
    async fn peer_call(&self, call: PeerCall) -> Result<Vec<u8>, NetworkError>;

    /// Where the DHT says `peer_id` can be reached. `timeout` of zero uses
    /// [`DHT_LOOKUP_DEFAULT_TIMEOUT`].
    async fn dht_lookup(
        &self,
        peer_id: &str,
        timeout: Duration,
    ) -> Result<Vec<Multiaddr>, NetworkError>;

    /// The DHT records this node holds.
    async fn dht_records(&self, query: DhtRecordsQuery) -> Result<DhtRecordsView, NetworkError>;
}

/// Names for the DHT keys the domains publish under, asked for per listing so
/// that they follow the node's settings.
pub type DhtKeyNames = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// [`Network`] on this node's own swarm and DHT store.
///
/// Both are late: the service is served before the swarm exists, so it holds
/// slots the start-up code fills ([`LocalNetwork::attach`]). Until then every
/// request that needs the swarm answers [`NetworkError::NotReady`].
pub struct LocalNetwork {
    net: Arc<RwLock<Option<NetworkHandle>>>,
    dht: Arc<RwLock<Option<DHTStorage>>>,
    key_names: DhtKeyNames,
    known: KnownPeers,
}

impl LocalNetwork {
    /// A network with empty slots. `key_names` names the keys each domain
    /// publishes under, for the record listing; `known` labels the peer listing.
    pub fn new(key_names: DhtKeyNames, known: KnownPeers) -> Self {
        Self::with_slots(Default::default(), Default::default(), key_names, known)
    }

    /// A network over slots the caller shares with other code in the same
    /// process.
    pub fn with_slots(
        net: Arc<RwLock<Option<NetworkHandle>>>,
        dht: Arc<RwLock<Option<DHTStorage>>>,
        key_names: DhtKeyNames,
        known: KnownPeers,
    ) -> Self {
        Self {
            net,
            dht,
            key_names,
            known,
        }
    }

    /// Hand the running swarm to the service.
    pub async fn attach(&self, handle: NetworkHandle) {
        *self.net.write().await = Some(handle);
    }

    /// Hand this node's DHT store to the service.
    pub async fn attach_dht_storage(&self, storage: DHTStorage) {
        *self.dht.write().await = Some(storage);
    }

    /// The peers this node's settings single out.
    pub fn known_peers(&self) -> &KnownPeers {
        &self.known
    }

    /// The swarm handle, once attached.
    pub async fn handle(&self) -> Result<NetworkHandle, NetworkError> {
        self.net.read().await.clone().ok_or(NetworkError::NotReady)
    }

    async fn storage(&self) -> Result<DHTStorage, NetworkError> {
        self.dht.read().await.clone().ok_or(NetworkError::NotReady)
    }
}

fn parse_peer(peer_id: &str) -> Result<PeerId, NetworkError> {
    peer_id
        .parse()
        .map_err(|e| NetworkError::InvalidArgument(format!("peer_id {peer_id:?}: {e}")))
}

fn parse_addr(addr: &str, field: &str) -> Result<Multiaddr, NetworkError> {
    addr.parse()
        .map_err(|e| NetworkError::InvalidArgument(format!("{field} {addr:?}: {e}")))
}

/// Being connected already is what a dial was for.
fn connected(r: crate::P2PResult<PeerId>) -> Result<(), NetworkError> {
    match r {
        Ok(_) | Err(P2PError::AlreadyConnected) => Ok(()),
        Err(e) => Err(NetworkError::Peer(e)),
    }
}

/// A unary call's own outcome, keeping a refusal apart from the remote
/// handler's error arm. `timeout` is the node's unary budget, which is what a
/// unary timeout means.
fn unary(r: crate::unary::UnaryResult, timeout: Duration) -> Result<Vec<u8>, NetworkError> {
    use crate::unary::UnaryError;
    r.map_err(|e| match e {
        UnaryError::UnsupportedProtocol(p) => NetworkError::Unsupported(p),
        UnaryError::Remote(m) => NetworkError::Remote(m),
        UnaryError::Timeout => NetworkError::Timeout(timeout),
        UnaryError::DialFailure(m) => NetworkError::Peer(P2PError::DialFailed(m)),
        UnaryError::Wire(m) => NetworkError::Peer(P2PError::Transport(m)),
    })
}

#[async_trait]
impl Network for LocalNetwork {
    async fn peers(&self) -> Result<PeersView, NetworkError> {
        let handle = self.handle().await?;
        let snapshot = handle.network_snapshot().await?;
        Ok(view::peers_view(
            &snapshot,
            &self.known.bootstraps,
            &self.known.trusted_relays,
        ))
    }

    async fn connect(&self, target: ConnectTarget) -> Result<(), NetworkError> {
        let handle = self.handle().await?;
        if !target.addr.is_empty() {
            return connected(handle.connect_peer(&target.addr).await);
        }
        if target.addrs.is_empty() {
            // A bare `/p2p/<id>` has no transport, which is what makes the
            // handle resolve it through the DHT rather than dial an address.
            return connected(
                handle
                    .connect_peer(&format!("/p2p/{}", target.peer_id))
                    .await,
            );
        }
        let peer = parse_peer(&target.peer_id)?;
        let addrs = target
            .addrs
            .iter()
            .map(|a| parse_addr(a, "addrs").map(|m| crate::addresses::strip_dest_p2p(&m)))
            .collect::<Result<Vec<_>, _>>()?;
        connected(handle.connect_peer_with_addrs(peer, addrs).await)
    }

    async fn peer_hello(&self, peer_id: &str, message: Vec<u8>) -> Result<Vec<u8>, NetworkError> {
        // The same limits PeerCall puts on the hello protocol.
        peer_call::admit_request(HELLO_PROTO, message.len())?;
        let peer = parse_peer(peer_id)?;
        let handle = self.handle().await?;
        if peer == handle.peer_id() {
            return Err(NetworkError::OwnPeer);
        }
        let budget = handle.request_timeout();
        unary(
            handle.call_unary_typed(peer, HELLO_PROTO, &message).await?,
            budget,
        )
        .and_then(peer_call::admit_reply)
    }

    async fn peer_call(&self, call: PeerCall) -> Result<Vec<u8>, NetworkError> {
        // The policy comes first, before anything about the peer is looked
        // at, so a refused call is refused the same way whatever else is wrong.
        peer_call::admit_request(&call.protocol, call.payload.len())?;
        let peer = parse_peer(&call.peer_id)?;
        let handle = self.handle().await?;
        if peer == handle.peer_id() {
            return Err(NetworkError::OwnPeer);
        }
        let budget = peer_call::budget(call.timeout_ms, handle.request_timeout());
        match tokio::time::timeout(
            budget,
            handle.call_unary_typed(peer, &call.protocol, &call.payload),
        )
        .await
        {
            Ok(r) => unary(r?, handle.request_timeout()).and_then(peer_call::admit_reply),
            Err(_) => Err(NetworkError::Timeout(budget)),
        }
    }

    async fn dht_lookup(
        &self,
        peer_id: &str,
        timeout: Duration,
    ) -> Result<Vec<Multiaddr>, NetworkError> {
        let peer = parse_peer(peer_id)?;
        let handle = self.handle().await?;
        let timeout = if timeout.is_zero() {
            DHT_LOOKUP_DEFAULT_TIMEOUT
        } else {
            timeout.min(DHT_LOOKUP_MAX_TIMEOUT)
        };
        match tokio::time::timeout(timeout, handle.dht_find_peer(peer)).await {
            // The walk finished without locating the peer.
            Ok(Ok(addrs)) if addrs.is_empty() => Err(NetworkError::NotFound(peer.to_base58())),
            Ok(Ok(addrs)) => Ok(addrs),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(NetworkError::Timeout(timeout)),
        }
    }

    async fn dht_records(&self, query: DhtRecordsQuery) -> Result<DhtRecordsView, NetworkError> {
        let storage = self.storage().await?;
        // Values are up to MAX_VALUE_BYTES each, so a whole-store listing that
        // carried them could not fit a frame at any useful limit.
        if query.include_values && query.key_ids.is_empty() {
            return Err(NetworkError::InvalidArgument(
                "include_values needs key_ids: values are only served for named records".into(),
            ));
        }
        let keys = parse_key_ids(&query.key_ids).map_err(NetworkError::InvalidArgument)?;
        let limit = match query.limit as usize {
            0 => DHT_RECORDS_DEFAULT_LIMIT,
            n => n.min(DHT_RECORDS_MAX_LIMIT),
        };
        let names = (self.key_names)();
        // A full listing walks a million-entry store under its read lock.
        let include_values = query.include_values;
        tokio::task::spawn_blocking(move || {
            build_dht_records(&storage, names, include_values, &keys, limit)
        })
        .await
        .map_err(|e| NetworkError::Peer(P2PError::Internal(format!("dht_records failed: {e}"))))
    }
}

/// Decode `key_ids` to raw DHT keys, accepting either case and a `0x` prefix.
pub fn parse_key_ids(ids: &[String]) -> Result<BTreeSet<Vec<u8>>, String> {
    ids.iter()
        .map(|id| {
            let digits = id
                .strip_prefix("0x")
                .or_else(|| id.strip_prefix("0X"))
                .unwrap_or(id);
            match hex::decode(digits) {
                Ok(key) if !key.is_empty() => Ok(key),
                _ => Err(format!("key_ids: {id:?} is not a hex DHT id")),
            }
        })
        .collect()
}

/// Build a record listing. Blocking: it takes the store's locks.
pub fn build_dht_records(
    storage: &DHTStorage,
    key_names: Vec<String>,
    include_values: bool,
    keys: &BTreeSet<Vec<u8>>,
    limit: usize,
) -> DhtRecordsView {
    use crate::dht_records::{hold_value, known_keys, local_record, HeldValue, ValueBudget};
    use std::collections::HashMap;

    let known = known_keys(key_names);
    let names: HashMap<&str, &str> = known
        .iter()
        .map(|k| (k.key_id.as_str(), k.name.as_str()))
        .collect();
    let now = crate::hivemind::value::get_dht_time();

    // Counted before truncation: a client comparing it against `records` is
    // how it learns the listing was cut short.
    let (matched, total_records) = if keys.is_empty() {
        storage.local_records_page(limit)
    } else {
        let mut rows = storage.local_records_for(keys);
        let total = rows.len();
        rows.truncate(limit);
        (rows, total)
    };

    let mut budget = ValueBudget::default();
    let records: Vec<DhtRecord> = matched
        .iter()
        .map(|record| {
            let key_id = hex::encode(&record.summary.key);
            // Read from this row's own tier, or a cache row would show the
            // primary tier's value. A row gone since the listing is flagged.
            let held = include_values.then(|| {
                storage
                    .with_local_record(&record.summary.key, record.in_cache, |v, _| {
                        hold_value(v, &budget)
                    })
                    .unwrap_or(HeldValue::Vanished)
            });
            local_record(
                record,
                held,
                names.get(key_id.as_str()).copied().unwrap_or_default(),
                now,
                &mut budget,
            )
        })
        .collect();

    DhtRecordsView {
        values_truncated: records.iter().any(|r| r.values_truncated),
        records,
        known_keys: known,
        total_records: total_records as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_names() -> DhtKeyNames {
        Arc::new(Vec::new)
    }

    #[tokio::test]
    async fn every_request_before_the_node_starts_is_not_ready() {
        let net = LocalNetwork::new(no_names(), KnownPeers::default());
        assert!(matches!(net.peers().await, Err(NetworkError::NotReady)));
        assert!(matches!(
            net.connect(ConnectTarget::default()).await,
            Err(NetworkError::NotReady)
        ));
        assert!(matches!(
            net.dht_records(DhtRecordsQuery::default()).await,
            Err(NetworkError::NotReady)
        ));
        let peer = PeerId::random().to_base58();
        assert!(matches!(
            net.peer_hello(&peer, vec![]).await,
            Err(NetworkError::NotReady)
        ));
        assert!(matches!(
            net.dht_lookup(&peer, Duration::ZERO).await,
            Err(NetworkError::NotReady)
        ));
    }

    /// The protocol and size checks run before the node is even looked at, so
    /// a refused call is refused whatever state the node is in.
    #[tokio::test]
    async fn peer_call_refuses_before_looking_at_the_node() {
        let net = LocalNetwork::new(no_names(), KnownPeers::default());
        let peer = PeerId::random().to_base58();
        let refused = net
            .peer_call(PeerCall {
                peer_id: peer.clone(),
                protocol: "/kwaai/storage/1.0.0".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(refused, Err(NetworkError::ProtocolRefused(_))));
        let oversized = net
            .peer_call(PeerCall {
                peer_id: peer,
                protocol: HELLO_PROTO.into(),
                payload: vec![0; peer_call::MAX_PAYLOAD_BYTES + 1],
                ..Default::default()
            })
            .await;
        assert!(matches!(oversized, Err(NetworkError::TooLarge { .. })));
        // PeerHello keeps the same size limit as a PeerCall on hello.
        let big = vec![0; peer_call::MAX_PAYLOAD_BYTES + 1];
        let hello = net.peer_hello(&PeerId::random().to_base58(), big).await;
        assert!(matches!(hello, Err(NetworkError::TooLarge { .. })));
    }

    /// Two nodes on loopback: the service dials, calls hello with the bytes
    /// unchanged, and keeps a refused protocol apart from a handler's error.
    #[tokio::test]
    async fn the_service_calls_a_real_peer() {
        use crate::{NetworkConfig, NetworkService};
        use libp2p::identity::Keypair;

        let (server, _t1) =
            NetworkService::spawn(NetworkConfig::for_tests(), Keypair::generate_ed25519())
                .expect("server spawns");
        let (client, _t2) =
            NetworkService::spawn(NetworkConfig::for_tests(), Keypair::generate_ed25519())
                .expect("client spawns");

        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        server
            .add_unary_handler(HELLO_PROTO, move |data| {
                let seen_tx = seen_tx.clone();
                async move {
                    let _ = seen_tx.send(data);
                    Ok(b"hello back".to_vec())
                }
            })
            .await
            .unwrap();
        server
            .add_unary_handler("DHTProtocol.rpc_ping", |_| async {
                Err("not today".to_string())
            })
            .await
            .unwrap();

        let mut addr = None;
        for _ in 0..50 {
            if let Some(a) = server.listen_addrs().await.unwrap().into_iter().next() {
                addr = Some(a);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let server_id = server.peer_id().to_base58();
        let net = LocalNetwork::new(no_names(), KnownPeers::default());
        net.attach(client.clone()).await;

        let dial = format!("{}/p2p/{server_id}", addr.expect("server listens"));
        let target = ConnectTarget {
            addr: dial,
            ..Default::default()
        };
        net.connect(target.clone()).await.expect("dials");
        net.connect(target)
            .await
            .expect("already connected is success");
        let view = net.peers().await.unwrap();
        assert!(view.connected.iter().any(|c| c.peer_id == server_id));
        assert_eq!(view.self_status.peer_id, client.peer_id().to_base58());

        // The message reaches the peer byte for byte, and its reply comes back.
        let message = b"\x00hi \xffthere".to_vec();
        let reply = net.peer_hello(&server_id, message.clone()).await.unwrap();
        assert_eq!(reply, b"hello back");
        assert_eq!(seen_rx.recv().await.unwrap(), message);

        let call = |protocol: &str| PeerCall {
            peer_id: server_id.clone(),
            protocol: protocol.into(),
            payload: b"k".to_vec(),
            timeout_ms: 5_000,
        };
        let refused = net
            .peer_call(call(peer_call::PROBE_PROTO))
            .await
            .unwrap_err();
        assert_eq!(refused.reason(), Reason::PeerRefused, "{refused}");
        let errored = net
            .peer_call(call("DHTProtocol.rpc_ping"))
            .await
            .unwrap_err();
        assert_eq!(errored.reason(), Reason::PeerError, "{errored}");
        assert!(errored.to_string().contains("not today"), "{errored}");
        let served = net.peer_call(call(HELLO_PROTO)).await.unwrap();
        assert_eq!(served, b"hello back");

        let own = PeerCall {
            peer_id: client.peer_id().to_base58(),
            ..call(HELLO_PROTO)
        };
        assert!(matches!(
            net.peer_call(own).await,
            Err(NetworkError::OwnPeer)
        ));
        let own_hello = net.peer_hello(&client.peer_id().to_base58(), vec![]).await;
        assert!(matches!(own_hello, Err(NetworkError::OwnPeer)));
    }

    /// A peer's reply over the cap is a typed `TOO_LARGE`, through both
    /// `PeerCall` and `PeerHello`; one at the cap comes back whole.
    #[tokio::test]
    async fn an_oversized_reply_is_refused_as_too_large() {
        use crate::{NetworkConfig, NetworkService};
        use libp2p::identity::Keypair;

        let (server, _t1) =
            NetworkService::spawn(NetworkConfig::for_tests(), Keypair::generate_ed25519())
                .expect("server spawns");
        let (client, _t2) =
            NetworkService::spawn(NetworkConfig::for_tests(), Keypair::generate_ed25519())
                .expect("client spawns");
        // The reply's size is the request's first byte: 1 is over the cap.
        server
            .add_unary_handler(HELLO_PROTO, |data| async move {
                let over = data.first() == Some(&1);
                Ok(vec![0; peer_call::MAX_REPLY_BYTES + usize::from(over)])
            })
            .await
            .unwrap();
        let mut addr = None;
        for _ in 0..50 {
            if let Some(a) = server.listen_addrs().await.unwrap().into_iter().next() {
                addr = Some(a);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let server_id = server.peer_id().to_base58();
        let net = LocalNetwork::new(no_names(), KnownPeers::default());
        net.attach(client.clone()).await;
        net.connect(ConnectTarget {
            addr: format!("{}/p2p/{server_id}", addr.expect("server listens")),
            ..Default::default()
        })
        .await
        .expect("dials");

        let call = |first: u8| PeerCall {
            peer_id: server_id.clone(),
            protocol: HELLO_PROTO.into(),
            payload: vec![first],
            timeout_ms: 10_000,
        };
        let at_cap = net.peer_call(call(0)).await.expect("at the cap");
        assert_eq!(at_cap.len(), peer_call::MAX_REPLY_BYTES);
        match net.peer_call(call(1)).await {
            Err(NetworkError::ReplyTooLarge { len, max }) => {
                assert_eq!((len, max), (max + 1, peer_call::MAX_REPLY_BYTES))
            }
            other => panic!("{:?}", other.map(|r| r.len())),
        }
        match net.peer_hello(&server_id, vec![1]).await {
            Err(e @ NetworkError::ReplyTooLarge { .. }) => {
                assert_eq!(e.reason(), Reason::TooLarge)
            }
            other => panic!("{:?}", other.map(|r| r.len())),
        }
    }

    #[test]
    fn every_reason_round_trips_its_wire_spelling() {
        for r in Reason::ALL {
            assert_eq!(Reason::parse(r.as_str()), Some(r));
        }
        assert_eq!(Reason::parse("nope"), None);
    }

    #[test]
    fn transport_errors_map_to_their_reasons() {
        let cases = [
            (P2PError::Timeout(1), Reason::Timeout),
            (P2PError::Protocol("x".into()), Reason::PeerRefused),
            (
                P2PError::InvalidAddress("x".into()),
                Reason::InvalidArgument,
            ),
            (P2PError::DialFailed("x".into()), Reason::Unreachable),
            (P2PError::NotInitialized, Reason::Unreachable),
        ];
        for (e, want) in cases {
            assert_eq!(NetworkError::Peer(e).reason(), want);
        }
    }

    #[test]
    fn key_ids_accept_either_case_and_a_prefix() {
        let keys = parse_key_ids(&["0xAB".into(), "cd".into()]).unwrap();
        assert!(keys.contains(&vec![0xab]) && keys.contains(&vec![0xcd]));
        assert!(parse_key_ids(&["zz".into()]).is_err());
        assert!(parse_key_ids(&["".into()]).is_err());
    }
}
