//! Kademlia with lean dialing.
//!
//! A kad walk dials every peer it learns of to ask it FIND_NODE. For a NATed
//! peer the only addresses are relay circuits, and each one spends a request
//! from that relay's per-source-IP circuit budget, which every node behind
//! one home router shares. The walk does not need those peers: whatever they
//! would answer, the relays they reserve on answer too.
//!
//! [`Behaviour`] wraps `kad::Behaviour` and rewrites each dial kad starts so
//! it carries only direct addresses; a peer with none is refused, which kad
//! sees as an ordinary dial failure. The target of a running lookup is
//! exempt: kad only reports peers that answered. So is the liveness check on
//! a full bucket's oldest entry, which would otherwise lose its slot. Other
//! dials that borrow kad's addresses get one circuit per relay. Everything
//! else passes straight through, and the wrapper derefs to the inner
//! behaviour so callers are unchanged. No address it hands the swarm is ours:
//! a peer's advertised `127.0.0.1` on our listen port reaches our own
//! listener, and its `WrongPeerId` fails the whole concurrent dial.
//!
//! A walk also leaves out direct addresses whose own walk dials failed
//! recently ([`DialBackoff`], keyed per address), and is refused when that
//! leaves nothing: peers keep reporting a dead peer to every walk. The
//! backoff is fed only by the walk dials this wrapper rewrote, so it says
//! nothing about a peer's circuits, and no other dial consults it.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    ops::{Deref, DerefMut},
    task::{Context, Poll},
};

use libp2p::{
    core::{transport::PortUse, Endpoint},
    kad::{self, store::MemoryStore},
    swarm::{
        dial_opts::DialOpts, ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler,
        THandlerInEvent, THandlerOutEvent, ToSwarm,
    },
    Multiaddr, PeerId,
};

use crate::addresses::{is_circuit, one_circuit_per_relay, strip_p2p, OwnAddresses};
use crate::dial_backoff::{attempt_verdicts, Cause, DialBackoff};

/// Upper bound on refusals awaiting their dial; each is consumed within one swarm poll.
const MAX_PENDING_REFUSALS: usize = 1024;
/// Upper bound on rewritten walk dials awaiting their outcome.
const MAX_WALK_DIALS: usize = 1024;

pub struct Behaviour {
    inner: kad::Behaviour<MemoryStore>,
    refuse: HashMap<ConnectionId, Refusal>,
    /// Walk dials this wrapper rewrote, until they connect or fail.
    walk_dials: HashMap<ConnectionId, PeerId>,
    /// Direct addresses whose walk dials failed, keyed without `/p2p`.
    walk_backoff: DialBackoff<Multiaddr>,
    /// Whether the swarm can dial QUIC, which decides the circuit form kept per relay.
    dials_quic: bool,
    own: OwnAddresses,
    /// Refusals since the last [`Behaviour::take_skipped`], by reason. The swarm
    /// reports a denied dial to no one but the behaviours, so it is counted here.
    skipped: BTreeMap<&'static str, u64>,
}

#[derive(Debug, Clone, Copy)]
enum Refusal {
    OnlyCircuits,
    AllInBackoff,
    OnlyOurs,
}

/// Why a kad-started dial was refused.
#[derive(Debug)]
pub struct OnlyCircuitAddresses(pub PeerId);

impl fmt::Display for OnlyCircuitAddresses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "kad does not dial {} through a relay", self.0)
    }
}

impl std::error::Error for OnlyCircuitAddresses {}

/// Why a kad-started dial was refused: every direct address failed a recent walk dial.
#[derive(Debug)]
pub struct AddressesInBackoff(pub PeerId);

impl fmt::Display for AddressesInBackoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kad does not re-dial {}: its direct addresses failed recent walk dials",
            self.0
        )
    }
}

impl std::error::Error for AddressesInBackoff {}

/// Why a kad-started dial was refused: every address kad knows for the peer is ours.
#[derive(Debug)]
pub struct OnlyOurAddresses(pub PeerId);

impl fmt::Display for OnlyOurAddresses {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kad does not dial {}: its only addresses are ours",
            self.0
        )
    }
}

impl std::error::Error for OnlyOurAddresses {}

impl Behaviour {
    pub fn new(inner: kad::Behaviour<MemoryStore>, dials_quic: bool) -> Self {
        Self {
            inner,
            refuse: HashMap::new(),
            walk_dials: HashMap::new(),
            walk_backoff: DialBackoff::default(),
            dials_quic,
            own: OwnAddresses::default(),
            skipped: BTreeMap::new(),
        }
    }

    /// The addresses kad would offer for `peer`, the same set it hands the swarm.
    fn kad_addrs(&mut self, peer: PeerId) -> Vec<Multiaddr> {
        self.inner
            .handle_pending_outbound_connection(
                ConnectionId::new_unchecked(0),
                Some(peer),
                &[],
                Endpoint::Dialer,
            )
            .unwrap_or_default()
    }

    /// Whether a running lookup is *for* `peer`. kad reports only peers that
    /// answered, so the target of a lookup must stay dialable by its circuit.
    fn is_lookup_target(&self, peer: &PeerId) -> bool {
        let key = peer.to_bytes();
        self.inner.iter_queries().any(
            |q| matches!(q.info(), kad::QueryInfo::GetClosestPeers { key: k, .. } if *k == key),
        )
    }

    /// Whether `peer` is the disconnected oldest entry of a bucket holding a
    /// pending newcomer: kad dials it to check liveness, and evicts it if unanswered.
    fn is_liveness_check(&mut self, peer: &PeerId) -> bool {
        self.inner.kbucket(*peer).is_some_and(|bucket| {
            bucket.has_pending()
                && bucket.iter().next().is_some_and(|oldest| {
                    oldest.node.key.preimage() == peer
                        && oldest.status == kad::NodeStatus::Disconnected
                })
        })
    }

    /// Every address kad offers for `peer` except ours, one circuit per relay.
    fn exempt_addrs(&mut self, peer: PeerId) -> Vec<Multiaddr> {
        let kad = self.kad_addrs(peer);
        let addrs = self.own.reject_self(kad);
        one_circuit_per_relay(addrs, self.dials_quic)
    }

    /// Rewrites a dial kad started (always by peer id alone); `None` leaves it as built.
    fn rewrite(&mut self, opts: &DialOpts) -> Option<DialOpts> {
        let peer = opts.get_peer_id()?;
        if self.is_lookup_target(&peer) || self.is_liveness_check(&peer) {
            // Explicit, so identify's cache cannot add our own address back.
            let addrs = self.exempt_addrs(peer);
            if !addrs.is_empty() {
                return Some(DialOpts::peer_id(peer).addresses(addrs).build());
            }
            if self.kad_addrs(peer).is_empty() {
                return None;
            }
            self.refuse_dial(opts, Refusal::OnlyOurs);
            return None;
        }
        let mut direct: Vec<Multiaddr> = Vec::new();
        for addr in self.kad_addrs(peer) {
            if !is_circuit(&addr) && !direct.contains(&addr) && !self.own.is_ours(&addr) {
                direct.push(addr);
            }
        }
        let refusal = if direct.is_empty() {
            Refusal::OnlyCircuits
        } else {
            let now = std::time::Instant::now();
            direct.retain(|a| self.walk_backoff.remaining(&strip_p2p(a), now).is_none());
            if !direct.is_empty() {
                let rewritten = DialOpts::peer_id(peer).addresses(direct).build();
                if self.walk_dials.len() >= MAX_WALK_DIALS {
                    self.walk_dials.clear();
                }
                self.walk_dials.insert(rewritten.connection_id(), peer);
                return Some(rewritten);
            }
            Refusal::AllInBackoff
        };
        self.refuse_dial(opts, refusal);
        None
    }

    /// The dials refused since the last call, by reason, resetting the count.
    pub fn take_skipped(&mut self) -> BTreeMap<&'static str, u64> {
        std::mem::take(&mut self.skipped)
    }

    /// Have the swarm refuse kad's own dial, so kad sees an ordinary failure.
    fn refuse_dial(&mut self, opts: &DialOpts, refusal: Refusal) {
        if self.refuse.len() >= MAX_PENDING_REFUSALS {
            self.refuse.clear();
        }
        self.refuse.insert(opts.connection_id(), refusal);
        tracing::trace!(peer = ?opts.get_peer_id(), ?refusal, "kad dial skipped");
    }

    /// A walk dial this wrapper rewrote ended; a failure backs off each address it tried.
    fn on_walk_dial_event(&mut self, event: &FromSwarm) {
        let now = std::time::Instant::now();
        match event {
            FromSwarm::DialFailure(failure) => {
                if self.walk_dials.remove(&failure.connection_id).is_some() {
                    for (addr, verdict) in attempt_verdicts(failure.error) {
                        self.walk_backoff.record_failure(
                            strip_p2p(&addr),
                            verdict,
                            Cause::Dial,
                            now,
                        );
                    }
                }
            }
            FromSwarm::ConnectionEstablished(established) => {
                self.walk_dials.remove(&established.connection_id);
                if let libp2p::core::ConnectedPoint::Dialer { address, .. } = established.endpoint {
                    let _ = self.walk_backoff.on_connected(strip_p2p(address), now);
                }
            }
            FromSwarm::ConnectionClosed(closed) => {
                if let libp2p::core::ConnectedPoint::Dialer { address, .. } = closed.endpoint {
                    self.walk_backoff.on_closed(&strip_p2p(address));
                }
            }
            _ => {}
        }
    }
}

impl Deref for Behaviour {
    type Target = kad::Behaviour<MemoryStore>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Behaviour {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = <kad::Behaviour<MemoryStore> as NetworkBehaviour>::ConnectionHandler;
    type ToSwarm = kad::Event;

    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.inner
            .handle_pending_inbound_connection(connection_id, local_addr, remote_addr)
    }

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner.handle_established_inbound_connection(
            connection_id,
            peer,
            local_addr,
            remote_addr,
        )
    }

    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        addresses: &[Multiaddr],
        effective_role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        if let Some(refusal) = self.refuse.remove(&connection_id) {
            if let Some(peer) = maybe_peer {
                let (label, cause) = match refusal {
                    Refusal::OnlyCircuits => (
                        "only-circuits",
                        ConnectionDenied::new(OnlyCircuitAddresses(peer)),
                    ),
                    Refusal::AllInBackoff => (
                        "in-backoff",
                        ConnectionDenied::new(AddressesInBackoff(peer)),
                    ),
                    Refusal::OnlyOurs => {
                        ("only-ours", ConnectionDenied::new(OnlyOurAddresses(peer)))
                    }
                };
                *self.skipped.entry(label).or_default() += 1;
                return Err(cause);
            }
        }
        self.inner
            .handle_pending_outbound_connection(
                connection_id,
                maybe_peer,
                addresses,
                effective_role,
            )
            .map(|addrs| one_circuit_per_relay(self.own.reject_self(addrs), self.dials_quic))
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role_override: Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner.handle_established_outbound_connection(
            connection_id,
            peer,
            addr,
            role_override,
            port_use,
        )
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        // A dial stopped before reaching us (peer condition, an earlier behaviour's denial).
        if let FromSwarm::DialFailure(failure) = &event {
            self.refuse.remove(&failure.connection_id);
        }
        self.own.on_swarm_event(&event);
        self.on_walk_dial_event(&event);
        self.inner.on_swarm_event(event);
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        self.inner
            .on_connection_handler_event(peer_id, connection_id, event);
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<ToSwarm<kad::Event, THandlerInEvent<Self>>> {
        match self.inner.poll(cx) {
            Poll::Ready(ToSwarm::Dial { opts }) => {
                let opts = self.rewrite(&opts).unwrap_or(opts);
                Poll::Ready(ToSwarm::Dial { opts })
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAY: &str = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc";

    fn wrapper_with(quic: bool, bucket_size: usize) -> Behaviour {
        let local = PeerId::random();
        let mut cfg = kad::Config::new(libp2p::StreamProtocol::new("/kwaai/kad/1.0.0"));
        cfg.set_kbucket_size(std::num::NonZeroUsize::new(bucket_size).unwrap());
        Behaviour::new(
            kad::Behaviour::with_config(local, MemoryStore::new(local), cfg),
            quic,
        )
    }

    fn wrapper() -> Behaviour {
        wrapper_with(false, kad::K_VALUE.get())
    }

    /// Marks `peer` connected, as the swarm would before kad sees it.
    fn connect(b: &mut Behaviour, peer: PeerId, addr: &Multiaddr) {
        let endpoint = libp2p::core::ConnectedPoint::Dialer {
            address: addr.clone(),
            role_override: Endpoint::Dialer,
            port_use: PortUse::Reuse,
        };
        b.on_swarm_event(FromSwarm::ConnectionEstablished(
            libp2p::swarm::behaviour::ConnectionEstablished {
                peer_id: peer,
                connection_id: ConnectionId::new_unchecked(99),
                endpoint: &endpoint,
                failed_addresses: &[],
                other_established: 0,
            },
        ));
    }

    /// The next dial kad emits, after the wrapper's rewrite.
    fn next_dial(b: &mut Behaviour) -> Option<DialOpts> {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        while let Poll::Ready(ev) = b.poll(&mut cx) {
            if let ToSwarm::Dial { opts } = ev {
                return Some(opts);
            }
        }
        None
    }

    fn circuit(host: &str, dest: PeerId) -> Multiaddr {
        format!("{host}/p2p/{RELAY}/p2p-circuit/p2p/{dest}")
            .parse()
            .unwrap()
    }

    fn pending(
        b: &mut Behaviour,
        id: ConnectionId,
        peer: PeerId,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        b.handle_pending_outbound_connection(id, Some(peer), &[], Endpoint::Dialer)
    }

    #[test]
    fn a_kad_dial_keeps_only_direct_addresses() {
        let mut b = wrapper();
        let peer = PeerId::random();
        let direct: Multiaddr = "/ip4/203.0.113.7/tcp/8080".parse().unwrap();
        b.add_address(&peer, direct.clone());
        b.add_address(&peer, circuit("/ip4/198.51.100.2/tcp/8000", peer));

        let opts = b
            .rewrite(&DialOpts::peer_id(peer).build())
            .expect("rewritten");
        assert_eq!(opts.get_peer_id(), Some(peer));
        // An explicit list means the swarm discards every behaviour's additions,
        // so identify's cache cannot put the circuit back.
        let id = opts.connection_id();
        assert!(
            pending(&mut b, id, peer).is_ok(),
            "a rewritten dial is not refused"
        );
    }

    #[test]
    fn a_kad_dial_to_a_circuit_only_peer_is_refused() {
        let mut b = wrapper();
        let peer = PeerId::random();
        b.add_address(&peer, circuit("/ip4/198.51.100.2/tcp/8000", peer));

        let opts = DialOpts::peer_id(peer).build();
        let id = opts.connection_id();
        assert!(
            b.rewrite(&opts).is_none(),
            "kad's own dial is kept so it fails visibly"
        );
        assert!(
            pending(&mut b, id, peer).is_err(),
            "and the swarm refuses it"
        );
        assert!(
            pending(&mut b, id, peer).is_ok(),
            "a refusal is spent once, never leaked onto a later dial"
        );
    }

    #[test]
    fn the_target_of_a_lookup_stays_dialable_by_its_circuit() {
        let mut b = wrapper();
        let peer = PeerId::random();
        let relayed = circuit("/ip4/198.51.100.2/tcp/8000", peer);
        b.add_address(&peer, relayed.clone());
        b.get_closest_peers(peer);

        let opts = b
            .rewrite(&DialOpts::peer_id(peer).build())
            .expect("dialed on an explicit list");
        assert!(
            pending(&mut b, opts.connection_id(), peer).is_ok(),
            "the lookup's own target is never refused"
        );
        assert_eq!(b.exempt_addrs(peer), vec![relayed]);
    }

    fn listen(b: &mut Behaviour, addr: &str) {
        let addr: Multiaddr = addr.parse().unwrap();
        b.on_swarm_event(FromSwarm::NewListenAddr(
            libp2p::swarm::behaviour::NewListenAddr {
                listener_id: libp2p::core::transport::ListenerId::next(),
                addr: &addr,
            },
        ));
    }

    #[test]
    fn a_lookup_target_known_only_by_our_address_is_refused() {
        let mut b = wrapper();
        listen(&mut b, "/ip4/127.0.0.1/udp/8080/quic-v1");
        let target = PeerId::random();
        b.add_address(&target, "/ip4/127.0.0.1/udp/8080/quic-v1".parse().unwrap());
        b.get_closest_peers(target);

        // Left as built, identify's cache could add our own address back.
        let opts = DialOpts::peer_id(target).build();
        assert!(b.rewrite(&opts).is_none());
        let refused = pending(&mut b, opts.connection_id(), target).expect_err("refused");
        assert!(refused.downcast::<OnlyOurAddresses>().is_ok());
    }

    #[test]
    fn no_kad_dial_carries_an_address_of_ours() {
        let mut b = wrapper();
        listen(&mut b, "/ip4/127.0.0.1/udp/8080/quic-v1");
        listen(&mut b, "/ip4/127.0.0.1/tcp/8080");
        let target = PeerId::random();
        // The target advertises 127.0.0.1 on our listen port: that is our own listener.
        let ours: Multiaddr = format!("/ip4/127.0.0.1/udp/8080/quic-v1/p2p/{target}")
            .parse()
            .unwrap();
        // A second node on this host, on another port, is not us.
        let neighbour: Multiaddr = "/ip4/127.0.0.1/tcp/9090".parse().unwrap();
        let relayed = circuit("/ip4/198.51.100.2/tcp/8000", target);
        for a in [&ours, &neighbour, &relayed] {
            b.add_address(&target, a.clone());
        }
        b.get_closest_peers(target);

        let exempt = b.exempt_addrs(target);
        assert!(!exempt.contains(&ours), "{exempt:?}");
        assert!(
            exempt.iter().any(|a| strip_p2p(a) == neighbour),
            "{exempt:?}"
        );
        assert!(exempt.contains(&relayed), "{exempt:?}");
        assert!(b.rewrite(&DialOpts::peer_id(target).build()).is_some());
        let any = pending(&mut b, ConnectionId::new_unchecked(7), target).expect("not refused");
        assert!(!any.contains(&ours), "{any:?}");

        // A walk dial whose only direct address is ours has nothing left to dial.
        let walked = PeerId::random();
        b.add_address(&walked, "/ip4/127.0.0.1/tcp/8080".parse().unwrap());
        b.add_address(&walked, circuit("/ip4/198.51.100.2/tcp/8000", walked));
        let opts = DialOpts::peer_id(walked).build();
        assert!(b.rewrite(&opts).is_none());
        assert!(pending(&mut b, opts.connection_id(), walked).is_err());
    }

    #[test]
    fn other_dials_still_get_kads_circuits_one_per_relay() {
        let mut b = wrapper();
        let peer = PeerId::random();
        b.add_address(&peer, circuit("/dnsaddr/bootstrap.kwaai.ai", peer));
        b.add_address(&peer, circuit("/ip4/198.51.100.2/tcp/8000", peer));

        let addrs = pending(&mut b, ConnectionId::new_unchecked(7), peer).expect("not refused");
        assert_eq!(addrs.len(), 1, "one circuit per relay: {addrs:?}");
        assert!(
            addrs[0].to_string().starts_with("/ip4/"),
            "IP form kept: {addrs:?}"
        );
    }

    #[test]
    fn the_kept_circuit_follows_the_swarms_quic_support() {
        for (quic, want) in [(false, "/dnsaddr/"), (true, "/ip4/")] {
            let mut b = wrapper_with(quic, kad::K_VALUE.get());
            let peer = PeerId::random();
            b.add_address(&peer, circuit("/ip4/198.51.100.2/udp/8000/quic-v1", peer));
            b.add_address(&peer, circuit("/dnsaddr/bootstrap.kwaai.ai", peer));

            let addrs = pending(&mut b, ConnectionId::new_unchecked(7), peer).expect("not refused");
            assert_eq!(addrs.len(), 1, "one circuit per relay: {addrs:?}");
            assert!(
                addrs[0].to_string().starts_with(want),
                "quic={quic} keeps {want}: {addrs:?}"
            );
        }
    }

    #[test]
    fn the_liveness_check_on_a_full_bucket_keeps_its_circuit() {
        // One slot per bucket, so a second peer in the same bucket contends for it.
        let mut b = wrapper_with(false, 1);
        let oldest = PeerId::random();
        let relayed = circuit("/ip4/198.51.100.2/tcp/8000", oldest);
        b.add_address(&oldest, relayed.clone());
        let range = b.kbucket(oldest).map(|k| k.range());
        let newcomer = std::iter::repeat_with(PeerId::random)
            .find(|p| b.kbucket(*p).map(|k| k.range()) == range)
            .unwrap();
        let direct: Multiaddr = "/ip4/203.0.113.9/tcp/8080".parse().unwrap();
        while next_dial(&mut b).is_some() {}

        connect(&mut b, newcomer, &direct);
        assert!(matches!(
            b.add_address(&newcomer, direct),
            kad::RoutingUpdate::Pending
        ));
        let opts = next_dial(&mut b).expect("kad checks the oldest entry");
        assert_eq!(opts.get_peer_id(), Some(oldest));
        let addrs = pending(&mut b, opts.connection_id(), oldest)
            .expect("a refused check would cost the oldest entry its slot");
        assert_eq!(addrs, vec![relayed]);
    }

    #[test]
    fn a_refusal_is_dropped_when_its_dial_fails_before_reaching_us() {
        let mut b = wrapper();
        let peer = PeerId::random();
        b.add_address(&peer, circuit("/ip4/198.51.100.2/tcp/8000", peer));
        let opts = DialOpts::peer_id(peer).build();
        assert!(b.rewrite(&opts).is_none());
        assert_eq!(b.refuse.len(), 1);

        let error = libp2p::swarm::DialError::Denied {
            cause: ConnectionDenied::new(OnlyCircuitAddresses(peer)),
        };
        b.on_swarm_event(FromSwarm::DialFailure(
            libp2p::swarm::behaviour::DialFailure {
                peer_id: Some(peer),
                error: &error,
                connection_id: opts.connection_id(),
            },
        ));
        assert!(b.refuse.is_empty(), "no refusal outlives its dial");
    }

    #[tokio::test]
    async fn a_refused_walk_dial_reaches_the_summary_through_the_swarm() {
        use futures::StreamExt;
        use libp2p::swarm::SwarmEvent;

        let mut swarm = libp2p::SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_tcp(
                libp2p::tcp::Config::default(),
                libp2p::noise::Config::new,
                libp2p::yamux::Config::default,
            )
            .unwrap()
            .with_behaviour(|key| {
                let local = key.public().to_peer_id();
                let cfg = kad::Config::new(libp2p::StreamProtocol::new("/kwaai/kad/1.0.0"));
                Behaviour::new(
                    kad::Behaviour::with_config(local, MemoryStore::new(local), cfg),
                    false,
                )
            })
            .unwrap()
            .build();
        let relayed = PeerId::random();
        swarm
            .behaviour_mut()
            .add_address(&relayed, circuit("/ip4/198.51.100.2/tcp/8000", relayed));
        // A walk for some other key asks the only peer it knows: a walk dial.
        swarm.behaviour_mut().get_closest_peers(PeerId::random());

        let mut stats = crate::diag::DialStats::default();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while swarm.behaviour().skipped.is_empty() {
            let event = tokio::time::timeout_at(deadline, swarm.select_next_some())
                .await
                .expect("the walk dial was never refused");
            if let SwarmEvent::OutgoingConnectionError { error, .. } = event {
                stats.dial_failed(&error);
            }
        }
        stats.walk_skips(swarm.behaviour_mut().take_skipped());
        let line = stats.take();
        assert!(line.contains("dials failed=0 "), "{line}");
        assert!(
            line.contains("kad walk dials skipped=1 (only-circuits:1)"),
            "{line}"
        );
        assert!(
            swarm.behaviour_mut().take_skipped().is_empty(),
            "take resets"
        );
    }

    /// Fail a walk dial on every address it carried, as the swarm reports it.
    fn fail_walk_dial(b: &mut Behaviour, opts: &DialOpts, peer: PeerId, addrs: &[Multiaddr]) {
        let error = libp2p::swarm::DialError::Transport(
            addrs
                .iter()
                .map(|a| {
                    (
                        a.clone().with(libp2p::multiaddr::Protocol::P2p(peer)),
                        libp2p::core::transport::TransportError::Other(std::io::Error::from(
                            std::io::ErrorKind::ConnectionRefused,
                        )),
                    )
                })
                .collect(),
        );
        b.on_swarm_event(FromSwarm::DialFailure(
            libp2p::swarm::behaviour::DialFailure {
                peer_id: Some(peer),
                error: &error,
                connection_id: opts.connection_id(),
            },
        ));
    }

    #[test]
    fn a_walk_leaves_out_direct_addresses_whose_walk_dials_failed() {
        let mut b = wrapper();
        let peer = PeerId::random();
        let dead: Multiaddr = "/ip4/203.0.113.7/tcp/8080".parse().unwrap();
        b.add_address(&peer, dead.clone());

        let first = b
            .rewrite(&DialOpts::peer_id(peer).build())
            .expect("the first walk dials it");
        fail_walk_dial(&mut b, &first, peer, std::slice::from_ref(&dead));
        b.add_address(&peer, dead.clone());

        let again = DialOpts::peer_id(peer).build();
        assert!(
            b.rewrite(&again).is_none(),
            "the same dead address is not re-dialed"
        );
        let refused = pending(&mut b, again.connection_id(), peer).expect_err("refused");
        assert!(refused.downcast::<AddressesInBackoff>().is_ok());

        // A direct address the walk has not tried is new evidence.
        let fresh: Multiaddr = "/ip4/203.0.113.8/tcp/8080".parse().unwrap();
        b.add_address(&peer, fresh.clone());
        let opts = b
            .rewrite(&DialOpts::peer_id(peer).build())
            .expect("the untried address is dialed");
        let id = opts.connection_id();
        assert!(pending(&mut b, id, peer).is_ok());
        assert!(b.walk_dials.contains_key(&id));
        assert_eq!(
            b.walk_backoff.remaining(&fresh, std::time::Instant::now()),
            None
        );
    }

    #[test]
    fn only_rewritten_walk_dials_feed_the_backoff() {
        let mut b = wrapper();
        let peer = PeerId::random();
        let addr: Multiaddr = "/ip4/203.0.113.7/tcp/8080".parse().unwrap();
        b.add_address(&peer, addr.clone());
        // A dial of some other origin (LAN, routed, dial-on-demand) failing on it.
        let other = DialOpts::peer_id(peer)
            .addresses(vec![addr.clone()])
            .build();
        fail_walk_dial(&mut b, &other, peer, std::slice::from_ref(&addr));
        assert_eq!(
            b.walk_backoff.remaining(&addr, std::time::Instant::now()),
            None
        );
        assert!(b.rewrite(&DialOpts::peer_id(peer).build()).is_some());
    }

    #[test]
    fn a_connection_on_an_address_clears_its_walk_backoff() {
        let mut b = wrapper();
        let peer = PeerId::random();
        let addr: Multiaddr = "/ip4/203.0.113.7/tcp/8080".parse().unwrap();
        b.add_address(&peer, addr.clone());
        let first = b.rewrite(&DialOpts::peer_id(peer).build()).unwrap();
        fail_walk_dial(&mut b, &first, peer, std::slice::from_ref(&addr));
        assert!(b
            .walk_backoff
            .remaining(&addr, std::time::Instant::now())
            .is_some());

        connect(
            &mut b,
            peer,
            &addr.clone().with(libp2p::multiaddr::Protocol::P2p(peer)),
        );
        assert_eq!(
            b.walk_backoff.remaining(&addr, std::time::Instant::now()),
            None
        );
    }

    #[test]
    fn the_backoff_never_touches_the_lookup_target_or_other_dials() {
        let mut b = wrapper();
        let peer = PeerId::random();
        let addr: Multiaddr = "/ip4/203.0.113.7/tcp/8080".parse().unwrap();
        b.add_address(&peer, addr.clone());
        let first = b.rewrite(&DialOpts::peer_id(peer).build()).unwrap();
        fail_walk_dial(&mut b, &first, peer, std::slice::from_ref(&addr));
        b.add_address(&peer, addr.clone());

        // Dial-on-demand and every other non-walk dial still get kad's address.
        let addrs = pending(&mut b, ConnectionId::new_unchecked(7), peer).expect("not refused");
        assert!(addrs.iter().any(|a| strip_p2p(a) == addr), "{addrs:?}");

        b.get_closest_peers(peer);
        let opts = b
            .rewrite(&DialOpts::peer_id(peer).build())
            .expect("dialed on an explicit list");
        assert!(
            pending(&mut b, opts.connection_id(), peer).is_ok(),
            "the lookup's own target is never refused"
        );
        assert!(b.exempt_addrs(peer).iter().any(|a| strip_p2p(a) == addr));
    }
}
