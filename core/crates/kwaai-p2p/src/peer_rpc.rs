//! [`PeerRpc`]: what code that talks to other peers needs from a node —
//! call a peer, serve a protocol, open a raw stream — behind one small trait.
//!
//! The node implements it directly: [`NetworkHandle`] is a `PeerRpc`, so code
//! running inside the daemon reaches its own swarm in memory. A program in
//! another process uses an implementation over the control socket, which lives
//! with the command line (`kwaai-cli`) until the socket goes.
//!
//! # Errors
//!
//! Every method returns [`P2PError`]. On the node that is the handle's own
//! error, so a failed dial reads as a dial failure. An implementation over
//! another transport maps its failures onto the same variants, keeping the
//! transport's text in the message.
//!
//! # Payload size
//!
//! The trait imposes no limit. The node hands bytes to the swarm in memory, so
//! a call is bounded only by what the unary protocol and the remote peer
//! accept; a transport with a frame ceiling of its own applies it itself.

use std::pin::Pin;
use std::sync::Arc;

use futures::future::BoxFuture;
use libp2p::{Multiaddr, PeerId};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::compat::FuturesAsyncReadCompatExt as _;

use crate::{NetworkHandle, P2PError, P2PResult};

/// One live connection, as the connection table reports it.
///
/// One entry per **connection**, not per peer: a peer reachable two ways
/// appears twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerConnection {
    pub peer_id: PeerId,
    /// The connection's address. An inbound relayed connection's is a bare
    /// `/p2p/<peer>`; `None` only when a transport sent bytes that do not parse.
    pub addr: Option<Multiaddr>,
}

/// A unary handler that is told who called.
///
/// The caller is raw `PeerId` bytes, empty if the transport did not say. The
/// error arm is the text the remote caller receives.
pub type CallerHandler =
    Arc<dyn Fn(Vec<u8>, Vec<u8>) -> BoxFuture<'static, Result<Vec<u8>, String>> + Send + Sync>;

/// A raw, bidirectional byte stream to a peer.
pub trait PeerIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> PeerIo for T {}

/// What [`PeerRpc::open_stream`] returns.
pub type PeerStream = Pin<Box<dyn PeerIo>>;

/// Keeps a protocol served. Dropping it stops serving the protocol.
///
/// Opaque because implementations release a handler differently: the node
/// removes it from the swarm; a control-socket client closes the connection
/// that owns it.
pub struct UnaryRegistration {
    _release: Box<dyn Send + Sync>,
}

impl UnaryRegistration {
    /// A registration that runs `release`'s `Drop` when it is dropped.
    pub fn new(release: impl Send + Sync + 'static) -> Self {
        Self {
            _release: Box::new(release),
        }
    }
}

/// What code that talks to other peers needs from a node.
///
/// Boxed futures rather than `async fn` so a generic caller's future stays
/// `Send` (handlers `tokio::spawn` it) without naming every method's return
/// type. The `&mut self` methods are the ones a request/response transport
/// serialises; `call_unary`, `serve_unary_with_caller` and `open_stream` take
/// `&self` so calls can run concurrently on one value.
pub trait PeerRpc: Send + Sync + 'static {
    /// This node's peer id.
    fn identify(&mut self) -> BoxFuture<'_, P2PResult<PeerId>>;

    /// The live connection table.
    fn list_peers(&mut self) -> BoxFuture<'_, P2PResult<Vec<PeerConnection>>>;

    /// Dial one full multiaddr ending in `/p2p/<peer>`; a bare `/p2p/<peer>`
    /// resolves the peer through the DHT. Already being connected is success.
    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, P2PResult<()>>;

    /// Connect to `peer`, first recording `addrs` as ways to reach it. An empty
    /// slice dials by id from whatever the node already knows.
    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, P2PResult<()>>;

    /// One unary request to `peer` on `proto`.
    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, P2PResult<Vec<u8>>>;

    /// Serve `proto` with `handler` until the returned registration drops.
    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        handler: CallerHandler,
    ) -> BoxFuture<'a, P2PResult<UnaryRegistration>>;

    /// Open a raw stream to `peer` on `proto`. Nothing is written or read
    /// here: framing belongs to the protocol.
    fn open_stream<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
    ) -> BoxFuture<'a, P2PResult<PeerStream>>;
}

/// Being connected already is what a dial was for.
fn connected(r: P2PResult<PeerId>) -> P2PResult<()> {
    match r {
        Ok(_) | Err(P2PError::AlreadyConnected) => Ok(()),
        Err(e) => Err(e),
    }
}

impl PeerRpc for NetworkHandle {
    fn identify(&mut self) -> BoxFuture<'_, P2PResult<PeerId>> {
        let id = self.peer_id();
        Box::pin(async move { Ok(id) })
    }

    fn list_peers(&mut self) -> BoxFuture<'_, P2PResult<Vec<PeerConnection>>> {
        Box::pin(async move {
            let peers = NetworkHandle::list_peers(self).await?;
            Ok(peers
                .into_iter()
                .map(|p| PeerConnection {
                    peer_id: p.peer_id,
                    addr: Some(p.addr),
                })
                .collect())
        })
    }

    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, P2PResult<()>> {
        Box::pin(async move { connected(NetworkHandle::connect_peer(self, addr).await) })
    }

    /// The same split the control socket's `CONNECT` makes: no addresses is a
    /// routed dial by id; otherwise the addresses, with any trailing
    /// `/p2p/<peer>` stripped, go to the learned-address map first.
    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, P2PResult<()>> {
        Box::pin(async move {
            if addrs.is_empty() {
                return connected(NetworkHandle::connect_peer(self, &format!("/p2p/{peer}")).await);
            }
            let bare = addrs.iter().map(crate::addresses::strip_dest_p2p).collect();
            connected(NetworkHandle::connect_peer_with_addrs(self, *peer, bare).await)
        })
    }

    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, P2PResult<Vec<u8>>> {
        Box::pin(async move { self.call_unary_handler(*peer, proto, data).await })
    }

    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        handler: CallerHandler,
    ) -> BoxFuture<'a, P2PResult<UnaryRegistration>> {
        Box::pin(async move {
            self.add_unary_handler_with_caller(
                proto,
                Box::new(move |caller: PeerId, data| handler(caller.to_bytes(), data)),
            )
            .await?;
            Ok(UnaryRegistration::new(RemoveOnDrop {
                handle: self.clone(),
                proto: proto.to_string(),
            }))
        })
    }

    fn open_stream<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
    ) -> BoxFuture<'a, P2PResult<PeerStream>> {
        Box::pin(async move {
            let (_, stream) = self.open_raw_stream(*peer, vec![proto.to_string()]).await?;
            Ok(Box::pin(stream.compat()) as PeerStream)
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
mod tests {
    use super::*;
    use crate::{NetworkConfig, NetworkService};

    fn loopback_config() -> NetworkConfig {
        NetworkConfig::for_tests()
    }

    /// The node's own handle serves, calls and releases a protocol through the
    /// trait alone: a registration serves until it drops, and then the same
    /// call is refused as an unknown protocol.
    #[tokio::test]
    async fn the_node_serves_and_calls_through_the_trait() {
        let (server, _t1) = NetworkService::spawn(
            loopback_config(),
            libp2p::identity::Keypair::generate_ed25519(),
        )
        .expect("server spawns");
        let (mut client, _t2) = NetworkService::spawn(
            loopback_config(),
            libp2p::identity::Keypair::generate_ed25519(),
        )
        .expect("client spawns");

        let handler: CallerHandler = Arc::new(|caller, data| {
            Box::pin(async move {
                let mut out = caller;
                out.extend(data);
                Ok(out)
            })
        });
        let reg = server
            .serve_unary_with_caller("/kwaai/test-peer-rpc/1.0.0", handler)
            .await
            .expect("serves");

        let mut addr = None;
        for _ in 0..50 {
            if let Some(a) = server.listen_addrs().await.unwrap().into_iter().next() {
                addr = Some(a);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let server_id = server.peer_id();
        let dial = format!("{}/p2p/{server_id}", addr.expect("server listens"));
        PeerRpc::connect_peer(&mut client, &dial)
            .await
            .expect("dials");
        // A second dial to a connected peer is still success.
        PeerRpc::connect_peer(&mut client, &dial)
            .await
            .expect("already connected is success");

        let me = PeerRpc::identify(&mut client).await.unwrap();
        let reply = PeerRpc::call_unary(&client, &server_id, "/kwaai/test-peer-rpc/1.0.0", b"hi")
            .await
            .expect("served");
        let mut want = me.to_bytes();
        want.extend(b"hi");
        assert_eq!(reply, want, "the handler is told who called");

        let peers = PeerRpc::list_peers(&mut client).await.unwrap();
        assert!(peers.iter().any(|p| p.peer_id == server_id));

        drop(reg);
        let mut refused = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Err(P2PError::Protocol(e)) =
                PeerRpc::call_unary(&client, &server_id, "/kwaai/test-peer-rpc/1.0.0", b"hi").await
            {
                assert!(e.contains("not support"), "{e}");
                refused = true;
                break;
            }
        }
        assert!(refused, "a dropped registration stops serving");
    }
}
