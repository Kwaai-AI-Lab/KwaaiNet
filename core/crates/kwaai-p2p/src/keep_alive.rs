//! Keep a peer's connections open while application traffic is flowing.
//!
//! The swarm's idle timeout is global. A peer we exchange requests with — a
//! hop on an inference route — holds a lease instead: while it lasts, one
//! direct connection to that peer reports keep-alive, so a pause between
//! requests does not cost a fresh dial (and, for a NATed peer, a fresh relay
//! circuit). The service renews the lease on every application request, in or out.
//!
//! The held connection is the oldest direct one, the one
//! [`crate::unary::preferred_connection`] sends on. Any other direct connection
//! — the spare a simultaneous dial leaves behind — is left to the idle timeout.
//!
//! A relay circuit is never held: it occupies one of the relay's few circuit
//! slots, so the service closes it after a much shorter app-idle period instead.

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::FutureExt;
use libp2p::core::transport::PortUse;
use libp2p::core::upgrade::DeniedUpgrade;
use libp2p::core::{Endpoint, Multiaddr};
use libp2p::swarm::handler::ConnectionEvent;
use libp2p::swarm::{
    ConnectionDenied, ConnectionHandler, ConnectionHandlerEvent, ConnectionId, FromSwarm,
    NetworkBehaviour, SubstreamProtocol, THandler, THandlerInEvent, THandlerOutEvent, ToSwarm,
};
use libp2p::PeerId;

use crate::addresses::is_relayed;

/// Above this many leases, expired ones for disconnected peers are dropped.
const LEASE_PRUNE_AT: usize = 1024;

/// A peer's lease, shared with the handler of every connection to it.
#[derive(Default)]
struct Lease {
    /// Milliseconds since the behaviour's epoch; 0 is none.
    deadline: AtomicU64,
    /// The one connection the lease holds open: the oldest direct one.
    holder: Mutex<Option<ConnectionId>>,
}

impl Lease {
    fn set_holder(&self, id: Option<ConnectionId>) {
        *self.holder.lock().unwrap_or_else(|e| e.into_inner()) = id;
    }

    fn holds(&self, id: ConnectionId) -> bool {
        *self.holder.lock().unwrap_or_else(|e| e.into_inner()) == Some(id)
    }
}

pub struct Behaviour {
    epoch: Instant,
    /// When the lease map was last pruned, so a large map is not rescanned per request.
    pruned_at: Instant,
    ttl: Duration,
    leases: HashMap<PeerId, Arc<Lease>>,
    connected: HashMap<PeerId, usize>,
    /// Direct connections per peer, oldest first; the first is the lease holder.
    direct: HashMap<PeerId, Vec<ConnectionId>>,
}

impl Behaviour {
    /// `ttl` is how long one request keeps the peer's connections open.
    pub fn new(ttl: Duration) -> Self {
        Self {
            epoch: Instant::now(),
            pruned_at: Instant::now(),
            ttl,
            leases: HashMap::new(),
            connected: HashMap::new(),
            direct: HashMap::new(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Hold `peer`'s connections open for another `ttl`.
    pub fn lease(&mut self, peer: PeerId) {
        if self.ttl.is_zero() {
            return;
        }
        if self.leases.len() >= LEASE_PRUNE_AT && self.pruned_at.elapsed() >= self.ttl / 4 {
            self.pruned_at = Instant::now();
            let now = self.now_ms();
            let connected = &self.connected;
            self.leases.retain(|p, l| {
                connected.contains_key(p) || l.deadline.load(Ordering::Relaxed) > now
            });
        }
        let until = self.now_ms() + self.ttl.as_millis() as u64;
        self.leases
            .entry(peer)
            .or_default()
            .deadline
            .fetch_max(until, Ordering::Relaxed);
    }

    /// End `peer`'s lease; its connections fall back to the idle timeout.
    pub fn release(&mut self, peer: &PeerId) {
        if let Some(lease) = self.leases.get(peer) {
            lease.deadline.store(0, Ordering::Relaxed);
        }
    }

    /// Whether `peer` currently holds a lease.
    pub fn is_leased(&self, peer: &PeerId) -> bool {
        let now = self.now_ms();
        self.leases
            .get(peer)
            .is_some_and(|l| l.deadline.load(Ordering::Relaxed) > now)
    }

    fn handler(&mut self, id: ConnectionId, peer: PeerId, relayed: bool) -> Handler {
        *self.connected.entry(peer).or_default() += 1;
        let lease = Arc::clone(self.leases.entry(peer).or_default());
        if !relayed {
            let direct = self.direct.entry(peer).or_default();
            if direct.is_empty() {
                lease.set_holder(Some(id));
            }
            direct.push(id);
        }
        Handler {
            id,
            relayed,
            epoch: self.epoch,
            lease,
            timer: None,
        }
    }

    /// Forget a closed connection; if it held the lease, the next oldest
    /// direct connection takes over.
    fn closed(&mut self, peer: PeerId, id: ConnectionId) {
        let Some(direct) = self.direct.get_mut(&peer) else {
            return;
        };
        let Some(at) = direct.iter().position(|&c| c == id) else {
            return;
        };
        direct.remove(at);
        if at == 0 {
            if let Some(lease) = self.leases.get(&peer) {
                lease.set_holder(direct.first().copied());
            }
        }
        if direct.is_empty() {
            self.direct.remove(&peer);
        }
    }
}

pub struct Handler {
    id: ConnectionId,
    /// Over a relay circuit: the lease does not apply.
    relayed: bool,
    epoch: Instant,
    lease: Arc<Lease>,
    /// Wakes the connection when the lease runs out, so the idle timer starts then.
    timer: Option<(u64, Pin<Box<tokio::time::Sleep>>)>,
}

impl ConnectionHandler for Handler {
    type FromBehaviour = Infallible;
    type ToBehaviour = Infallible;
    type InboundProtocol = DeniedUpgrade;
    type OutboundProtocol = DeniedUpgrade;
    type InboundOpenInfo = ();
    type OutboundOpenInfo = ();

    fn listen_protocol(&self) -> SubstreamProtocol<Self::InboundProtocol> {
        SubstreamProtocol::new(DeniedUpgrade, ())
    }

    fn connection_keep_alive(&self) -> bool {
        !self.relayed
            && self.lease.deadline.load(Ordering::Relaxed) > self.epoch.elapsed().as_millis() as u64
            && self.lease.holds(self.id)
    }

    fn on_behaviour_event(&mut self, event: Self::FromBehaviour) {
        match event {}
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ConnectionHandlerEvent<Self::OutboundProtocol, (), Self::ToBehaviour>> {
        let deadline = self.lease.deadline.load(Ordering::Relaxed);
        if self.timer.as_ref().map(|(at, _)| *at) != Some(deadline) {
            let wake_at = tokio::time::Instant::from_std(self.epoch)
                + Duration::from_millis(deadline.saturating_add(1));
            self.timer = Some((deadline, Box::pin(tokio::time::sleep_until(wake_at))));
        }
        if let Some((_, sleep)) = self.timer.as_mut() {
            // Ready only means the lease ran out; the swarm re-reads keep-alive after this poll.
            let _ = sleep.poll_unpin(cx);
        }
        Poll::Pending
    }

    fn on_connection_event(
        &mut self,
        _event: ConnectionEvent<Self::InboundProtocol, Self::OutboundProtocol>,
    ) {
    }
}

impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = Handler;
    type ToSwarm = Infallible;

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        Ok(self.handler(
            connection_id,
            peer,
            is_relayed(Some(local_addr), remote_addr),
        ))
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        _role_override: Endpoint,
        _port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        Ok(self.handler(connection_id, peer, is_relayed(None, addr)))
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        if let FromSwarm::ConnectionClosed(closed) = event {
            self.closed(closed.peer_id, closed.connection_id);
            if closed.remaining_established == 0 {
                self.connected.remove(&closed.peer_id);
                if !self.is_leased(&closed.peer_id) {
                    self.leases.remove(&closed.peer_id);
                }
            }
        }
    }

    fn on_connection_handler_event(
        &mut self,
        _peer: PeerId,
        _connection: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        match event {}
    }

    fn poll(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_lasts_its_ttl_and_release_ends_it() {
        let mut b = Behaviour::new(Duration::from_secs(60));
        let peer = PeerId::random();
        assert!(!b.is_leased(&peer));
        b.lease(peer);
        assert!(b.is_leased(&peer));
        b.release(&peer);
        assert!(!b.is_leased(&peer));
    }

    #[test]
    fn a_zero_ttl_never_leases() {
        let mut b = Behaviour::new(Duration::ZERO);
        let peer = PeerId::random();
        b.lease(peer);
        assert!(!b.is_leased(&peer));
    }

    #[test]
    fn a_connection_shares_its_peers_lease() {
        let mut b = Behaviour::new(Duration::from_secs(60));
        let peer = PeerId::random();
        let handler = b.handler(ConnectionId::new_unchecked(1), peer, false);
        assert!(!handler.connection_keep_alive());
        b.lease(peer);
        assert!(handler.connection_keep_alive());
        b.release(&peer);
        assert!(!handler.connection_keep_alive());
    }

    #[test]
    fn a_relayed_connection_is_never_held_by_the_lease() {
        let mut b = Behaviour::new(Duration::from_secs(60));
        let peer = PeerId::random();
        let relayed = b.handler(ConnectionId::new_unchecked(1), peer, true);
        let direct = b.handler(ConnectionId::new_unchecked(2), peer, false);
        b.lease(peer);
        assert!(!relayed.connection_keep_alive());
        assert!(direct.connection_keep_alive());
    }

    #[test]
    fn the_lease_holds_only_the_oldest_direct_connection() {
        let mut b = Behaviour::new(Duration::from_secs(60));
        let peer = PeerId::random();
        let (a, c) = (
            ConnectionId::new_unchecked(1),
            ConnectionId::new_unchecked(2),
        );
        // Two direct connections, as a simultaneous dial leaves.
        let first = b.handler(a, peer, false);
        let spare = b.handler(c, peer, false);
        b.lease(peer);
        assert!(first.connection_keep_alive());
        assert!(!spare.connection_keep_alive());

        // The held one closes: the spare takes over the lease.
        b.on_swarm_event(FromSwarm::ConnectionClosed(
            libp2p::swarm::ConnectionClosed {
                peer_id: peer,
                connection_id: a,
                endpoint: &libp2p::core::ConnectedPoint::Dialer {
                    address: Multiaddr::empty(),
                    role_override: Endpoint::Dialer,
                    port_use: PortUse::Reuse,
                },
                cause: None,
                remaining_established: 1,
            },
        ));
        assert!(spare.connection_keep_alive());
    }
}
