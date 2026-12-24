//! [`PeerRpc`] over the control socket, for callers outside the daemon: CLI
//! `shard run`, and the supervised `shard serve` / `storage serve` children.
//!
//! This is the one file in the shared peer-RPC code allowed to open a
//! [`P2PClient`] connection (see `serve_unary_with_caller`). The daemon never
//! reaches it: its handlers pass a [`kwaai_p2p::NetworkHandle`]. The test
//! module `crate::peer_rpc::guard` keeps the daemon's call graph free of it.

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use kwaai_p2p_daemon::P2PClient;
use libp2p::{Multiaddr, PeerId};

use super::{CallerHandler, ConnectedPeer, PeerRpc, UnaryRegistration};

fn sock_err(e: kwaai_p2p_daemon::error::Error) -> anyhow::Error {
    anyhow::Error::new(e)
}

impl PeerRpc for P2PClient {
    fn identify(&mut self) -> BoxFuture<'_, Result<PeerId>> {
        Box::pin(async move {
            let hex_id = P2PClient::identify(self).await.map_err(sock_err)?;
            let bytes = hex::decode(&hex_id).context("decode our peer id")?;
            PeerId::from_bytes(&bytes).context("parse our peer id")
        })
    }

    fn list_peers(&mut self) -> BoxFuture<'_, Result<Vec<ConnectedPeer>>> {
        Box::pin(async move {
            let peers = P2PClient::list_peers(self).await.map_err(sock_err)?;
            Ok(peers
                .into_iter()
                .filter_map(|p| {
                    let peer_id = PeerId::from_bytes(&p.id).ok()?;
                    let addr = p
                        .addrs
                        .first()
                        .and_then(|a| Multiaddr::try_from(a.clone()).ok());
                    Some(ConnectedPeer { peer_id, addr })
                })
                .collect())
        })
    }

    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { P2PClient::connect_peer(self, addr).await.map_err(sock_err) })
    }

    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            P2PClient::connect_peer_with_addrs(self, peer, addrs)
                .await
                .map_err(sock_err)
        })
    }

    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            self.call_unary_handler(&peer.to_bytes(), proto, data)
                .await
                .map_err(sock_err)
        })
    }

    /// Registers on a **dedicated** connection to the same daemon, which the
    /// registration owns: the daemon releases a connection's handlers when it
    /// closes, so dropping the registration releases the handler without
    /// touching anything this client registered on its own connection.
    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        handler: CallerHandler,
    ) -> BoxFuture<'a, Result<UnaryRegistration>> {
        Box::pin(async move {
            let owner = P2PClient::connect(self.daemon_addr())
                .await
                .map_err(sock_err)
                .context("open a control-socket connection to own the handler")?;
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
}
