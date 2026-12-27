//! [`PeerRpc`] over the daemon's gRPC API, for CLI commands (#316, T5).
//!
//! The CLI's replacement for the control-socket [`super::p2p_client`]: every
//! outgoing request goes through the daemon's `peer_call` op, so it is dialed
//! with the node's own routed dial, relay fallback and unary budget — the same
//! path the daemon's own calls take — and checked against
//! [`crate::peer_call::ALLOWED_PROTOCOLS`]. Connections go through `Connect`,
//! the connection table through `Network`, our peer id through `Status`.
//!
//! What it cannot do is serve: a handler has to live in a process with a
//! swarm, and the gRPC API registers none. `serve_unary_with_caller` says so.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures::future::BoxFuture;
use libp2p::{Multiaddr, PeerId};

use super::{CallerHandler, ConnectedPeer, PeerRpc, UnaryRegistration};
use crate::rpc_client::{RpcClient, RpcError};

/// A CLI command's route to remote peers: the local daemon's gRPC.
///
/// Cheap to clone; clones share one channel and may call concurrently.
#[derive(Clone)]
pub struct GrpcPeer {
    client: RpcClient,
}

impl GrpcPeer {
    /// Connect to this home's daemon.
    pub async fn connect() -> Result<Self, RpcError> {
        Self::connect_with(&crate::rpc_client::Locator::from_env()).await
    }

    /// Connect to the daemon `loc` describes.
    pub async fn connect_with(loc: &crate::rpc_client::Locator) -> Result<Self, RpcError> {
        Ok(Self {
            client: RpcClient::connect_with(loc).await?,
        })
    }

    /// One unary request to `peer` on `protocol`; the reply bytes. `timeout`
    /// of `None` takes the daemon's unary budget, as the control socket did.
    pub async fn call(
        &self,
        peer: &PeerId,
        protocol: &str,
        payload: &[u8],
        timeout: Option<Duration>,
    ) -> Result<Vec<u8>, RpcError> {
        self.client
            .clone()
            .peer_call(&peer.to_base58(), protocol, payload, &[], timeout)
            .await
    }

    /// This node's peer id, as the daemon reports it.
    pub async fn local_peer_id(&self) -> Result<PeerId> {
        let status = self.client.clone().status().await?;
        if status.peer_id.is_empty() {
            bail!("the node's p2p stack has not started yet — try again in a moment");
        }
        status
            .peer_id
            .parse()
            .with_context(|| format!("the node reported peer id {:?}", status.peer_id))
    }
}

/// A `ConnectReply` as a result: a failed dial carries its reason.
fn connected(reply: kwaai_rpc::v1::ConnectReply) -> Result<()> {
    if reply.connected {
        Ok(())
    } else {
        bail!("{}", reply.error)
    }
}

impl PeerRpc for GrpcPeer {
    fn identify(&mut self) -> BoxFuture<'_, Result<PeerId>> {
        Box::pin(async move { self.local_peer_id().await })
    }

    fn list_peers(&mut self) -> BoxFuture<'_, Result<Vec<ConnectedPeer>>> {
        Box::pin(async move {
            let update = self.client.network().await?;
            Ok(update
                .connected
                .into_iter()
                .filter_map(|c| {
                    Some(ConnectedPeer {
                        peer_id: c.peer_id.parse().ok()?,
                        addr: c.addr.parse().ok(),
                    })
                })
                .collect())
        })
    }

    /// A bare `/p2p/<peer>` is a dial by id; anything longer is dialled as
    /// given — the two shapes `Connect` takes.
    fn connect_peer<'a>(&'a mut self, addr: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let maddr: Multiaddr = addr
                .parse()
                .with_context(|| format!("invalid multiaddr {addr:?}"))?;
            let peer = kwaai_p2p::addresses::dest_peer_id(&maddr)
                .with_context(|| format!("{addr:?} names no /p2p/<peer>"))?;
            let bare = maddr.iter().count() == 1;
            let reply = self
                .client
                .connect_peer(&peer.to_base58(), (!bare).then_some(addr))
                .await?;
            connected(reply)
        })
    }

    fn connect_peer_with_addrs<'a>(
        &'a mut self,
        peer: &'a PeerId,
        addrs: &'a [Multiaddr],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let addrs: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
            let reply = self
                .client
                .connect_peer_with_addrs(&peer.to_base58(), &addrs)
                .await?;
            connected(reply)
        })
    }

    fn call_unary<'a>(
        &'a self,
        peer: &'a PeerId,
        proto: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { Ok(self.call(peer, proto, data, None).await?) })
    }

    fn serve_unary_with_caller<'a>(
        &'a self,
        proto: &'a str,
        _handler: CallerHandler,
    ) -> BoxFuture<'a, Result<UnaryRegistration>> {
        Box::pin(async move {
            bail!(
                "cannot serve {proto} over the daemon's gRPC: a handler has to run in a \
                 process with its own swarm"
            )
        })
    }
}
