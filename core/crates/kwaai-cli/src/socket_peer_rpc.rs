//! [`PeerRpc`] over the control socket — temporary, removed by R23.
//!
//! For programs outside the daemon that have not moved to gRPC yet: the
//! `shard`, `vpk` and `storage` commands and the `shard serve` / `storage
//! serve` workers. They call the same shared code the daemon runs on its own
//! node; only the transport underneath differs. The daemon never builds one of
//! these — it passes its [`kwaai_p2p::NetworkHandle`].
//!
//! # Errors
//!
//! A control-socket `Protocol` error becomes [`P2PError::Protocol`] with the
//! same text, so `Display` reads exactly as the socket's error did
//! (`Protocol error: …`). Everything else becomes [`P2PError::Transport`],
//! keeping the socket's own text inside it.

use futures::future::BoxFuture;
use kwaai_p2p::{
    CallerHandler, P2PError, P2PResult, PeerConnection, PeerRpc, PeerStream, UnaryRegistration,
};
use kwaai_p2p_daemon::P2PClient;
use libp2p::{Multiaddr, PeerId};

/// A control-socket client, and the address it came from so that a handler
/// registration or a raw stream can open a connection of its own.
pub struct SocketPeerRpc {
    client: P2PClient,
    addr: String,
}

impl SocketPeerRpc {
    /// Connect to the node's control socket at `addr`.
    pub async fn connect(addr: &str) -> P2PResult<Self> {
        let client = P2PClient::connect(addr).await.map_err(sock_err)?;
        Ok(Self {
            client,
            addr: addr.to_string(),
        })
    }

    /// Connect to the socket `KWAAINET_SOCKET` names, or the default one.
    pub async fn connect_default() -> P2PResult<Self> {
        Self::connect(&crate::shard_cmd::daemon_socket()).await
    }

    /// The control-socket client underneath, for the operations `PeerRpc`
    /// does not cover (DHT peer lookups, the full identify).
    pub fn client(&mut self) -> &mut P2PClient {
        &mut self.client
    }

    /// Give up the trait and keep the control-socket client, for a worker
    /// that goes on to register handlers on the same connection.
    pub fn into_client(self) -> P2PClient {
        self.client
    }
}

/// A control-socket error as a [`P2PError`]; see the module docs.
pub fn sock_err(e: kwaai_p2p_daemon::error::Error) -> P2PError {
    match e {
        kwaai_p2p_daemon::error::Error::Protocol(m) => P2PError::Protocol(m),
        other => P2PError::Transport(other.to_string()),
    }
}

impl PeerRpc for SocketPeerRpc {
    fn identify(&mut self) -> BoxFuture<'_, P2PResult<PeerId>> {
        Box::pin(async move {
            let hex_id = self.client.identify().await.map_err(sock_err)?;
            let bytes = hex::decode(&hex_id)
                .map_err(|e| P2PError::Serialization(format!("our peer id {hex_id:?}: {e}")))?;
            PeerId::from_bytes(&bytes)
                .map_err(|e| P2PError::Serialization(format!("our peer id {hex_id:?}: {e}")))
        })
    }

    fn list_peers(&mut self) -> BoxFuture<'_, P2PResult<Vec<PeerConnection>>> {
        Box::pin(async move {
            let peers = self.client.list_peers().await.map_err(sock_err)?;
            Ok(peers
                .into_iter()
                .filter_map(|p| {
                    let peer_id = PeerId::from_bytes(&p.id).ok()?;
                    let addr = p
                        .addrs
                        .first()
                        .and_then(|a| Multiaddr::try_from(a.clone()).ok());
                    Some(PeerConnection { peer_id, addr })
                })
                .collect())
        })
    }

    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, P2PResult<()>> {
        Box::pin(async move { self.client.connect_peer(addr).await.map_err(sock_err) })
    }

    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, P2PResult<()>> {
        Box::pin(async move {
            self.client
                .connect_peer_with_addrs(peer, addrs)
                .await
                .map_err(sock_err)
        })
    }

    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, P2PResult<Vec<u8>>> {
        Box::pin(async move {
            self.client
                .call_unary_handler(&peer.to_bytes(), proto, data)
                .await
                .map_err(sock_err)
        })
    }

    /// Registers on a **dedicated** connection, which the registration owns:
    /// the node releases a connection's handlers when it closes, so dropping
    /// the registration releases this handler and nothing else.
    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        handler: CallerHandler,
    ) -> BoxFuture<'a, P2PResult<UnaryRegistration>> {
        Box::pin(async move {
            let owner = P2PClient::connect(&self.addr).await.map_err(sock_err)?;
            owner
                .add_unary_handler_with_caller(
                    proto,
                    move |caller: Vec<u8>, data: Vec<u8>| {
                        let reply = handler(caller, data);
                        async move {
                            reply
                                .await
                                .map_err(kwaai_p2p_daemon::error::Error::Protocol)
                        }
                    },
                    false,
                )
                .await
                .map_err(sock_err)?;
            Ok(UnaryRegistration::new(owner))
        })
    }

    /// A raw stream takes over a control-socket connection of its own.
    fn open_stream<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
    ) -> BoxFuture<'a, P2PResult<PeerStream>> {
        Box::pin(async move {
            let client = P2PClient::connect(&self.addr).await.map_err(sock_err)?;
            let stream = client
                .stream_open_raw(&peer.to_bytes(), vec![proto.to_string()])
                .await
                .map_err(sock_err)?;
            Ok(Box::pin(stream) as PeerStream)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The socket's protocol errors keep their exact text, which the failure
    /// classifiers and the probe's refusal check read.
    #[test]
    fn a_protocol_error_reads_as_it_did_on_the_socket() {
        let e = kwaai_p2p_daemon::error::Error::Protocol(
            "Daemon error: protocols not supported: [/x]".into(),
        );
        let before = e.to_string();
        let after = sock_err(e);
        assert!(matches!(after, P2PError::Protocol(_)));
        assert_eq!(after.to_string(), before);
    }

    #[test]
    fn other_errors_keep_the_sockets_text() {
        let e = kwaai_p2p_daemon::error::Error::Connection("refused".into());
        let before = e.to_string();
        let after = sock_err(e);
        assert!(matches!(after, P2PError::Transport(_)));
        assert!(after.to_string().contains(&before));
    }
}
