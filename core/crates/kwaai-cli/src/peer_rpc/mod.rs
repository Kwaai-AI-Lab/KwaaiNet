//! [`PeerRpc`]: the operations discovery, chain runs and storage probes need
//! from this node's libp2p stack, behind one trait with two implementations.
//!
//! - [`kwaai_p2p::NetworkHandle`] — direct calls on the node's own swarm. This
//!   is what code running *inside* the daemon uses: the gRPC `ShardRun`,
//!   `BlockCoverage` and `StorageDiscovery` handlers among them.
//! - [`kwaai_p2p_daemon::P2PClient`] — the same operations over the control
//!   socket, for callers in *other* processes: CLI `shard run`, and the
//!   supervised `shard serve` / `storage serve` children. See
//!   [`p2p_client`].
//! - [`grpc::GrpcPeer`] — the same operations through the daemon's gRPC
//!   (`peer_call`, `Connect`, `Network`, `Status`), for CLI commands that no
//!   longer open the control socket: `vpk tenant`, `vpk bench`, rag's calls to
//!   an Eve, `p2p://` inference URLs. It cannot serve a protocol.
//!
//! Before this trait existed the gRPC handlers reused the CLI's code with its
//! socket client included, so the daemon dialled its own control socket over
//! loopback to reach the swarm it already held. The shared code is now generic
//! over `PeerRpc`, and the daemon passes its handle.
//!
//! # Payload size
//!
//! The control socket frames every message and caps a frame at
//! `kwaai_p2p_daemon::persistent::MAX_FRAME_SIZE` (10 MB). That ceiling belongs
//! to the socket, not to this trait: the `NetworkHandle` implementation hands
//! bytes to the swarm in memory and imposes no size limit of its own, so a run
//! started from gRPC is bounded only by what the libp2p unary protocol and the
//! remote peer accept. Callers on the `P2PClient` implementation still meet the
//! 10 MB cap until the children move off the socket (T7).
//!
//! # Errors
//!
//! Each method returns `anyhow::Error` wrapping the implementation's own error
//! type. On the `NetworkHandle` side that is [`kwaai_p2p::P2PError`] itself, so
//! a failed dial reads as a dial failure rather than as a control-socket error.
//! The failure classifiers (`routing::hop::classify_hop_failure`,
//! `routing::forward_chain::wire::classify_forward_error`) match on substrings
//! that `P2PError`'s `Display` produces, and the control socket forwards that
//! same text, so they classify both implementations alike.

pub mod grpc;
#[cfg(test)]
mod guard;
pub mod p2p_client;

use std::sync::Arc;

use anyhow::Result;
use futures::future::BoxFuture;
use kwaai_p2p::{NetworkHandle, P2PError};
use libp2p::{Multiaddr, PeerId};

/// One live connection, as discovery reads the connection table.
///
/// One entry per **connection**, not per peer — both implementations report
/// the table with the same per-connection shape, so a peer reachable two ways
/// appears twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedPeer {
    pub peer_id: PeerId,
    /// The connection's address. An inbound relayed connection's is a bare
    /// `/p2p/<peer>`; `None` only when the socket sent bytes that do not parse.
    pub addr: Option<Multiaddr>,
}

/// A unary handler that is told who called.
///
/// The caller is raw `PeerId` bytes — the form the handler compares against a
/// route's `peer_id.to_bytes()` — and empty if the transport did not say.
pub type CallerHandler = Arc<
    dyn Fn(Vec<u8>, Vec<u8>) -> BoxFuture<'static, std::result::Result<Vec<u8>, String>>
        + Send
        + Sync,
>;

/// Keeps a protocol served. Dropping it stops serving the protocol.
///
/// Opaque because the two implementations release a handler differently: the
/// handle removes it from the swarm; the socket client closes the dedicated
/// connection that owns it, which the daemon answers by releasing every handler
/// that connection registered.
pub struct UnaryRegistration {
    _release: Box<dyn Send + Sync>,
}

impl UnaryRegistration {
    pub(crate) fn new(release: impl Send + Sync + 'static) -> Self {
        Self {
            _release: Box::new(release),
        }
    }
}

/// What the discovery, chain-run and storage-probe code needs from a node.
///
/// Boxed futures rather than `async fn` so a generic caller's future stays
/// `Send` (the gRPC handlers `tokio::spawn` it) without naming every method's
/// return type, the same choice as `routing::forward_chain::serve::Unary`.
///
/// The `&mut self` methods are the ones `P2PClient` serialises over its
/// request/response socket; `call_unary` and `serve_unary_with_caller` ride
/// its multiplexed persistent connection and take `&self`, which is what lets
/// storage probes run concurrently on one client.
pub trait PeerRpc: Send + Sync + 'static {
    /// This node's peer id.
    fn identify(&mut self) -> BoxFuture<'_, Result<PeerId>>;

    /// The live connection table.
    fn list_peers(&mut self) -> BoxFuture<'_, Result<Vec<ConnectedPeer>>>;

    /// Dial one full multiaddr ending in `/p2p/<peer>`; a bare `/p2p/<peer>`
    /// resolves the peer through the DHT. Already being connected is success.
    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, Result<()>>;

    /// Connect to `peer`, first recording `addrs` as ways to reach it. An empty
    /// slice dials by id from whatever the node already knows.
    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, Result<()>>;

    /// One unary request to `peer` on `proto` — hivemind's
    /// `DHTProtocol.rpc_find`, `/kwaai/inference/1.0.0`, storage, chain steps.
    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>>>;

    /// Serve `proto` with `handler` until the returned registration drops.
    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        handler: CallerHandler,
    ) -> BoxFuture<'a, Result<UnaryRegistration>>;
}

// ── The daemon's own node ─────────────────────────────────────────────────────

/// `P2PError` as an `anyhow::Error`, keeping its `Display` — the text the
/// failure classifiers read.
fn net_err(e: P2PError) -> anyhow::Error {
    anyhow::Error::new(e)
}

/// Being connected already is what a dial was for.
fn connected(r: kwaai_p2p::P2PResult<PeerId>) -> Result<()> {
    match r {
        Ok(_) | Err(P2PError::AlreadyConnected) => Ok(()),
        Err(e) => Err(net_err(e)),
    }
}

impl PeerRpc for NetworkHandle {
    fn identify(&mut self) -> BoxFuture<'_, Result<PeerId>> {
        let id = self.peer_id();
        Box::pin(async move { Ok(id) })
    }

    fn list_peers(&mut self) -> BoxFuture<'_, Result<Vec<ConnectedPeer>>> {
        Box::pin(async move {
            let peers = NetworkHandle::list_peers(self).await.map_err(net_err)?;
            Ok(peers
                .into_iter()
                .map(|p| ConnectedPeer {
                    peer_id: p.peer_id,
                    addr: Some(p.addr),
                })
                .collect())
        })
    }

    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { connected(NetworkHandle::connect_peer(self, addr).await) })
    }

    /// The same three-way split the control socket's `CONNECT` makes for a
    /// `P2PClient::connect_peer_with_addrs` request: no addresses is a routed
    /// dial by id; otherwise the addresses, with any trailing `/p2p/<peer>`
    /// stripped as the client strips them, go to the learned-address map.
    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if addrs.is_empty() {
                return connected(NetworkHandle::connect_peer(self, &format!("/p2p/{peer}")).await);
            }
            let bare = addrs
                .iter()
                .map(kwaai_p2p::addresses::strip_dest_p2p)
                .collect();
            connected(NetworkHandle::connect_peer_with_addrs(self, *peer, bare).await)
        })
    }

    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            self.call_unary_handler(*peer, proto, data)
                .await
                .map_err(net_err)
        })
    }

    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        handler: CallerHandler,
    ) -> BoxFuture<'a, Result<UnaryRegistration>> {
        Box::pin(async move {
            self.add_unary_handler_with_caller(
                proto,
                Box::new(move |caller: PeerId, data| handler(caller.to_bytes(), data)),
            )
            .await
            .map_err(net_err)?;
            Ok(UnaryRegistration::new(RemoveOnDrop {
                handle: self.clone(),
                proto: proto.to_string(),
            }))
        })
    }
}

/// Removes a handler from the swarm when its registration drops.
///
/// Drop cannot await, so the removal is spawned. Outside a runtime there is
/// nothing to spawn on; that only happens at process exit, when the swarm is
/// going too.
struct RemoveOnDrop {
    handle: NetworkHandle,
    proto: String,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let handle = self.handle.clone();
        let proto = std::mem::take(&mut self.proto);
        rt.spawn(async move {
            if let Err(e) = handle.remove_unary_handler(&proto).await {
                tracing::debug!(proto, "releasing unary handler: {e}");
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted [`PeerRpc`] for driving the generic code without a node.

    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Answers `call_unary` from a per-(peer, proto) table, records every
    /// call, and fails dials to the peers listed in `unreachable`.
    #[derive(Default)]
    pub struct FakeRpc {
        pub me: Option<PeerId>,
        pub connected: Vec<ConnectedPeer>,
        pub unreachable: Vec<PeerId>,
        pub replies: HashMap<(PeerId, String), Result<Vec<u8>, String>>,
        pub calls: Mutex<Vec<(PeerId, String, Vec<u8>)>>,
        pub dials: Mutex<Vec<String>>,
        pub served: Arc<Mutex<Vec<String>>>,
    }

    impl FakeRpc {
        pub fn calls_to(&self, proto: &str) -> Vec<(PeerId, Vec<u8>)> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p, _)| p == proto)
                .map(|(peer, _, data)| (*peer, data.clone()))
                .collect()
        }
    }

    struct Unserve(Arc<Mutex<Vec<String>>>, String);
    impl Drop for Unserve {
        fn drop(&mut self) {
            self.0.lock().unwrap().retain(|p| p != &self.1);
        }
    }

    impl PeerRpc for FakeRpc {
        fn identify(&mut self) -> BoxFuture<'_, Result<PeerId>> {
            let me = self.me.ok_or_else(|| anyhow::anyhow!("no identity"));
            Box::pin(async move { me })
        }

        fn list_peers(&mut self) -> BoxFuture<'_, Result<Vec<ConnectedPeer>>> {
            let peers = self.connected.clone();
            Box::pin(async move { Ok(peers) })
        }

        fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, Result<()>> {
            self.dials.lock().unwrap().push(addr.to_string());
            let refused = addr
                .split("/p2p/")
                .last()
                .and_then(|p| p.parse::<PeerId>().ok())
                .is_some_and(|p| self.unreachable.contains(&p));
            Box::pin(async move {
                if refused {
                    anyhow::bail!("Dial failed: {addr}");
                }
                Ok(())
            })
        }

        fn connect_peer_with_addrs<'a>(
            &'a mut self,
            peer: &'a PeerId,
            _addrs: &'a [Multiaddr],
        ) -> BoxFuture<'a, Result<()>> {
            self.dials.lock().unwrap().push(format!("/p2p/{peer}"));
            let refused = self.unreachable.contains(peer);
            Box::pin(async move {
                if refused {
                    anyhow::bail!("Dial failed: {peer}");
                }
                Ok(())
            })
        }

        fn call_unary<'a>(
            &'a self,
            peer: &'a PeerId,
            proto: &'a str,
            data: &'a [u8],
        ) -> BoxFuture<'a, Result<Vec<u8>>> {
            self.calls
                .lock()
                .unwrap()
                .push((*peer, proto.to_string(), data.to_vec()));
            let reply = self
                .replies
                .get(&(*peer, proto.to_string()))
                .cloned()
                .unwrap_or_else(|| Err(format!("Protocol error: {proto} not served")));
            Box::pin(async move { reply.map_err(|e| anyhow::anyhow!(e)) })
        }

        fn serve_unary_with_caller<'a>(
            &'a self,
            proto: &'a str,
            _handler: CallerHandler,
        ) -> BoxFuture<'a, Result<UnaryRegistration>> {
            self.served.lock().unwrap().push(proto.to_string());
            let release = Unserve(self.served.clone(), proto.to_string());
            Box::pin(async move { Ok(UnaryRegistration::new(release)) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeRpc;
    use super::*;
    use kwaai_hivemind_dht::protocol::{FindRequest, FindResponse, FindResult};
    use prost::Message as _;
    use sha1::{Digest, Sha1};

    /// `discover_chain` reads a hivemind `DHTProtocol.rpc_find` reply through
    /// `call_unary` alone — the path the daemon's handle now carries — asks
    /// only the bootstraps it could dial, and decodes what comes back.
    #[test]
    fn discover_chain_runs_rpc_find_over_any_peer_rpc() {
        let _env = crate::config::HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().expect("tmpdir");
        let prior = std::env::var_os("KWAAINET_HOME");
        std::env::set_var("KWAAINET_HOME", home.path());

        let me = PeerId::random();
        let (up, down) = (PeerId::random(), PeerId::random());
        let server = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let mut info = crate::announce::DHTServerInfo::new(
            0,
            4,
            "fake-server",
            true,
            10.0,
            Vec::new(),
            None,
            server.to_base58(),
        );
        info.state = 2; // ONLINE — discovery skips anything else
        let reply = FindResponse {
            auth: None,
            results: vec![FindResult {
                result_type: 1,
                value: info.to_msgpack().expect("encodes"),
                expiration_time: 1e12,
                nearest_node_ids: vec![],
                nearest_peer_ids: vec![],
            }],
            peer: None,
        }
        .encode_to_vec();

        let mut rpc = FakeRpc {
            me: Some(me),
            unreachable: vec![down],
            ..Default::default()
        };
        rpc.replies
            .insert((up, "DHTProtocol.rpc_find".into()), Ok(reply));
        let bootstraps = vec![
            format!("/ip4/192.0.2.1/tcp/1/p2p/{up}"),
            format!("/ip4/192.0.2.2/tcp/1/p2p/{down}"),
        ];

        let chain = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(crate::shard_cmd::discover_chain(
                &mut rpc,
                &me,
                "fake-model",
                4,
                &bootstraps,
            ));

        match prior {
            Some(v) => std::env::set_var("KWAAINET_HOME", v),
            None => std::env::remove_var("KWAAINET_HOME"),
        }

        let finds = rpc.calls_to("DHTProtocol.rpc_find");
        assert_eq!(finds.len(), 1, "only the dialled bootstrap is asked");
        assert_eq!(finds[0].0, up);
        let req = FindRequest::decode(&finds[0].1[..]).expect("a FindRequest");
        assert_eq!(req.keys.len(), 4, "one key per block, in one request");
        let our_dhtid = Sha1::new().chain_update(me.to_bytes()).finalize().to_vec();
        assert_eq!(req.peer.expect("node info").node_id, our_dhtid);

        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].peer_id, server);
        assert_eq!((chain[0].start_block, chain[0].end_block), (0, 4));
    }

    /// The forward-chain return handler lives exactly as long as its run.
    #[tokio::test]
    async fn a_chain_originator_serves_its_return_protocol_until_dropped() {
        let rpc = FakeRpc::default();
        let me = PeerId::random();
        let origin = crate::routing::forward_chain::ChainOriginator::open(&rpc, &me)
            .await
            .expect("opens");
        let served = rpc.served.lock().unwrap().clone();
        assert_eq!(served.len(), 1);
        assert!(served[0].starts_with("/kwaai/inference-result/1.0.0/"));
        drop(origin);
        assert!(rpc.served.lock().unwrap().is_empty());
    }
}
