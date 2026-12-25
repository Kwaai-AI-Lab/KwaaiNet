//! [`NetworkService`] — the swarm owner.
//!
//! The swarm is not `Sync` and must be polled from exactly one place, so it
//! lives on a dedicated tokio task and is reached only through
//! [`NetworkHandle`]. The task's `select!` loop has three arms:
//!
//! 1. **commands** from handles,
//! 2. **swarm events**,
//! 3. **maintenance** — a periodic Kademlia bootstrap to refresh buckets.
//!
//! Requests that cannot be answered from swarm state immediately are parked:
//! dials in `pending_dials` (keyed by `ConnectionId`) and DHT lookups in
//! `pending_kad` (keyed by `QueryId`). The invariant that keeps callers from
//! hanging forever is that **every pending entry is removed on both the success
//! and the failure event**.
//!
//! Unary needs no such bookkeeping: the behaviour owns each outbound `oneshot`,
//! and inbound dispatch is an unbounded send, which never blocks the loop.

use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::StreamExt;
use libp2p::{
    autonat,
    core::{transport::PortUse, ConnectedPoint},
    dcutr, identify, identity, kad, mdns, noise, ping, relay,
    swarm::{ConnectionId, DialError, SwarmEvent},
    tcp, upnp, yamux, Multiaddr, PeerId, Swarm, SwarmBuilder,
};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, trace, warn};

use crate::addresses::{
    circuit_relay, dest_peer_id, has_ip6, ipv6_loopback_available, is_announceable_with,
    is_circuit, is_dialable_shape, is_relayed, peer_id_from_multiaddr, strip_dest_p2p, strip_p2p,
    uses_dialable_transport, AddrPolicy, OwnAddresses,
};
use crate::behaviour::{KwaaiBehaviour, KwaaiBehaviourEvent};
use crate::config::{Ipv6Mode, Ipv6Status, NetworkConfig, IPV6_BUILD};
use crate::dial_backoff::{self, Cause, DialBackoff, Verdict};
use crate::error::{P2PError, P2PResult};
use crate::handle::{
    parse_protocols, Command, Direction, HolePunchStats, InboundStreamSender, InboundUnaryCall,
    InboundUnarySender, KnownPeer, NetworkHandle, NetworkSnapshot, PeerInfo, RoutingEntry,
};
use crate::lan::{self, Evidence, LanPeers, LocalSubnets};
use crate::learned_addrs::LearnedAddrs;
use crate::raw_stream;
use crate::reachability::{AnnounceState, Effect, Reachability, ReachabilityState, IDENTIFY_GRACE};
use crate::relay_manager::{RelayAction, RelayManager};
use crate::unary::{self, UnaryProtocol};

/// Floor on `NetworkConfig::kad_maintenance_interval`, which holds the
/// maintenance cadence (default 5 min) so tests can shorten it.
/// `tokio::time::interval` panics on a zero period, and it is built inside the
/// spawned event loop — where a panic kills networking rather than failing
/// `spawn`.
const MIN_KAD_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);

/// Depth of the command channel. Deep enough that bursts of handle calls do not
/// serialize on the event loop, shallow enough to apply backpressure.
const COMMAND_CHANNEL_SIZE: usize = 64;

/// Upper bound on `last_connected` entries. Sized for its one consumer —
/// bootstrap-health recency — with room for a busy node's whole active
/// neighbourhood, not as a history of every peer ever seen.
const LAST_CONNECTED_CAP: usize = 1024;

/// How often the relay manager retries candidates whose backoff has expired.
const RELAY_TICK_INTERVAL: Duration = Duration::from_secs(15);

/// How often a relayed connection waiting on in-flight requests is re-checked.
const RETIRE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long a retiring relayed connection must sit unused before it closes:
/// a request the peer sent just before its direct path opened is still crossing the relay.
const RETIRE_QUIET: Duration = Duration::from_secs(2);

/// Upper bound on `pinned_addrs` peers. Explicit dials only, so a memory
/// bound rather than a policy; oldest pin evicted, same shape as `last_connected`.
const PINNED_PEERS_CAP: usize = 1024;

/// Cap on routing-table addresses per peer.
///
/// kad's own `Addresses` is an unbounded `SmallVec`: `insert` appends whatever
/// it is given, and the only removal is reactive — `address_failed` drops one
/// address per failed dial. Feeding it faster than dials fail makes the list
/// grow without limit, and every entry is then dialed on the next attempt.
///
/// A peer behind a symmetric NAT supplies exactly that. Each of its outbound
/// flows gets a fresh public port, it reports those ports as listen addresses
/// over identify, and none of them is dialable once the flow it belonged to
/// has closed. Measured in the NAT test bed: node-a accumulated 20+ addresses
/// for node-h and re-added them ~7x faster than kad evicted them, fanning
/// every dial out across the whole stale set.
///
/// With port reuse on, those dials all share one local port, so repeats
/// against an address already being attempted collide on the 4-tuple and fail
/// `AddrNotAvailable`. The cap is what keeps that from happening; it is not a
/// port-exhaustion guard (a reused port exhausts nothing).
///
/// Six is `Addresses`' own `SmallVec` inline size — the width kad is built
/// around, so staying at or under it also keeps the list from spilling to the
/// heap.
///
/// go-libp2p bounds the same growth by TTL rather than count, ageing observed
/// addresses out faster than listen addresses. rust-libp2p's kad has no TTL
/// layer, so a count cap is the closest available approximation.
const MAX_ADDRESSES_PER_PEER: usize = 6;

/// How long an AutoNAT dial-back stays recognisable after its probe was
/// requested. The probe's verdict is no guide: its 30 s request timeout fires
/// while the dial may still be walking up to 16 addresses at the transport's
/// 10 s each, and the late connection must still be closed.
const AUTONAT_DIALBACK_TTL: Duration = Duration::from_secs(180);

/// Addresses AutoNAT's server side is about to dial back, each with its expiry.
///
/// Keyed by the dial address (it carries `/p2p/<peer>`), so a match is exact.
/// Entries age out on `AUTONAT_DIALBACK_TTL`, never on the probe's outcome —
/// bounded by 16 addresses per probing peer. See `take_autonat_dialback`.
#[derive(Debug, Default)]
struct PendingDialBacks {
    expires: HashMap<Multiaddr, Instant>,
}

impl PendingDialBacks {
    /// Remember a probe's addresses, dropping whatever has aged out.
    fn note_request(&mut self, addrs: &[Multiaddr], now: Instant) {
        self.expires.retain(|_, expiry| now < *expiry);
        for addr in addrs {
            self.expires
                .insert(addr.clone(), now + AUTONAT_DIALBACK_TTL);
        }
    }

    /// Consume `addr` if a live probe named it.
    fn take(&mut self, addr: &Multiaddr, now: Instant) -> bool {
        self.expires.remove(addr).is_some_and(|expiry| now < expiry)
    }
}

/// A connection we are tracking for `list_peers`.
#[derive(Debug, Clone)]
struct Connection {
    addr: Multiaddr,
    direction: Direction,
    /// For an inbound relayed connection, our circuit listener — which names
    /// the relay. `None` for outbound (the dialled address already carries the
    /// relay) and for plain inbound (our own bind address says nothing).
    via: Option<Multiaddr>,
    /// Whether DCUtR upgraded this connection from a relayed path to a direct
    /// one. Set when `dcutr::Event` reports success for this connection id.
    ///
    /// Worth distinguishing from a plain direct connection: it is direct
    /// *despite* both ends being behind NAT, which is the difference between
    /// "no NAT in the way" and "the NAT was traversed".
    dcutr: bool,
    /// Over a relay circuit, in either direction.
    relayed: bool,
    /// Direct, and the peer has answered on it (identify or ping).
    confirmed: bool,
    /// Relayed, and a confirmed direct connection to the same peer replaces it;
    /// closed once nothing is using it. See [`NetworkService::retire_relayed`].
    retiring: bool,
    /// While retiring: since when we have seen nothing using it.
    quiet_since: Option<Instant>,
    /// When application traffic to this peer last used or was routed here;
    /// `None` until there is any. Drives the short hold on relayed connections.
    app_used: Option<Instant>,
}

/// Owns the swarm and drives it. Construct with [`NetworkService::spawn`].
pub struct NetworkService {
    swarm: Swarm<KwaaiBehaviour>,
    commands: mpsc::Receiver<Command>,

    /// Dials awaiting a `ConnectionEstablished` / `OutgoingConnectionError`.
    pending_dials: HashMap<ConnectionId, oneshot::Sender<P2PResult<PeerId>>>,
    /// DHT lookups awaiting query completion.
    pending_kad: HashMap<kad::QueryId, PendingKad>,
    /// Stream requests parked behind a `RoutedDial` lookup, flushed when the
    /// lookup completes or a connection to the peer establishes first.
    pending_routed: HashMap<PeerId, Vec<RoutedRequest>>,
    /// What each peer's parked routed requests are waiting on.
    routed_attempts: HashMap<PeerId, RoutedAttempt>,
    /// Peers whose routed dials (every known address) or lookups (no address)
    /// failed: one dial and one lookup per window for their routed requests
    /// (another lookup every `LOOKUP_REARM` for a peer we have connected to).
    routed_backoff: DialBackoff<PeerId>,
    /// For peers in `routed_backoff`, the addresses their failed routed dials
    /// tried this window, bare: an address outside it is new evidence.
    routed_tried: HashMap<PeerId, HashSet<Multiaddr>>,
    /// Live connections, per peer, keyed by connection so multiple connections
    /// to one peer are tracked independently.
    connections: HashMap<PeerId, HashMap<ConnectionId, Connection>>,
    /// Addresses AutoNAT's server side has been asked to dial back. Consulted
    /// once, when the dial-back connects; see `take_autonat_dialback`.
    autonat_dialbacks: PendingDialBacks,
    /// Addresses we were told about peers — the peerstore rust-libp2p does not
    /// have. Consulted ahead of the routing table by
    /// [`Self::candidate_addresses`]; see [`crate::learned_addrs`] for why a
    /// k-bucket cannot do this job.
    learned_addrs: LearnedAddrs,
    /// When each peer last *established* a connection to us, in either
    /// direction. Unlike `connections` this survives the close, which is what
    /// makes bootstrap health readable: kad seeds its routing table with the
    /// configured bootstrap addresses before any dial succeeds, so table
    /// membership proves nothing, and bootstraps drop idle connections after
    /// ~30 s, so the live set reads empty on a healthy node. "Connected
    /// recently" is the signal that distinguishes the two. Recency cache, not
    /// a ledger — capped at [`LAST_CONNECTED_CAP`], oldest evicted.
    last_connected: HashMap<PeerId, Instant>,
    /// Addresses we were *told* to dial — `dial()` and `AddKadAddress`, the
    /// two uncapped seeds — stored bare, with when the peer was first pinned.
    /// Neither seed reaches `learned_addrs` (only `ConnectPeerWithAddrs`
    /// does), and a learned address is forgotten on a failed dial while an
    /// operator's must not be; the routing table is the seeds' only other
    /// home, and the non-kad purge in `handle_identify_event` empties it.
    /// Consulted by [`Self::candidate_addresses`], which dedupes both stores.
    pinned_addrs: HashMap<PeerId, (Instant, Vec<Multiaddr>)>,
    /// Private addresses of peers behind our own router, dialable for that peer
    /// only; see [`crate::lan`]. Never read by kad or any announce path.
    lan_peers: LanPeers,
    /// Dials `dial_lan` started, so their failure is not taken for a routed
    /// or relay dial's: they tried private addresses only.
    lan_dials: HashSet<ConnectionId>,
    /// Our interfaces' subnets, which bound what `lan_peers` may hold.
    subnets: LocalSubnets,
    /// Distinct observers needed before an observed IP counts as ours.
    min_observers: usize,
    /// Addresses peers reported observing us at → the set of peers that said so.
    /// A set (not a counter) so repeated identifies from one peer count once.
    observed_addrs: HashMap<Multiaddr, HashSet<PeerId>>,
    /// Which addresses this node will announce and dial. Mirrors
    /// `only_global_ips` and the IPv6 mode; held here because
    /// identify-learned addresses are filtered before they reach kad, and that
    /// decision has to match the one the reachability state makes.
    policy: AddrPolicy,
    /// What IPv6 ended up doing once the listeners were opened.
    ipv6_status: Ipv6Status,
    /// Whether the swarm was built with a QUIC transport. Mirrors
    /// `NetworkConfig::enable_quic`; a supplied `/quic` address is dropped
    /// at ingestion when it was not, rather than failing every dial.
    dials_quic: bool,
    /// The protocol list each connected peer advertised over identify. This is
    /// the capability feed: relay-hop support, AutoNAT and dcutr all show up
    /// here. Dropped when the last connection to a peer closes, so an entry
    /// always describes a peer we can act on.
    peer_protocols: HashMap<PeerId, Vec<String>>,
    /// Peers holding a relay reservation on this node. Identify puts a
    /// NATed peer's circuit through us into the k-bucket; it is dropped
    /// again when the last reservation ends (`drop_own_circuits`).
    relay_reservations: RelayReservations,
    /// Relay-server activity since the last summary.
    relay_stats: crate::diag::RelayServerStats,
    /// Outbound dial and hole-punch outcomes since the last summary.
    dial_stats: crate::diag::DialStats,
    summary_window: crate::diag::SummaryWindow,
    /// Most recent ping round-trip time per peer. Sampled: overwritten on every
    /// ping event rather than accumulated, so this is "latency now", not an
    /// average. Same lifetime as `peer_protocols` — dropped with the last
    /// connection, so an entry always describes a peer we can act on.
    peer_rtt: HashMap<PeerId, Duration>,
    /// The agent version each connected peer advertised over identify (the
    /// remote's software build, e.g. `kwaainet/0.5.4`). Same lifetime as
    /// `peer_protocols`.
    peer_agent: HashMap<PeerId, String>,
    /// Registered unary handlers: negotiated protocol → the handler task's
    /// channel. Kept in lockstep with the behaviour's inbound protocol set, so
    /// an entry here means the protocol is advertised and vice versa.
    unary_handlers: HashMap<String, InboundUnarySender>,
    /// Registered **raw-stream** handlers: negotiated protocol → the accepting
    /// task's channel. Same lockstep invariant as `unary_handlers`, against a
    /// separate protocol set — the two namespaces are independent, so a name
    /// registered here is not callable as a unary handler and vice versa.
    stream_handlers: HashMap<String, InboundStreamSender>,
    /// Are we reachable from the outside, and on what evidence. Owns no I/O:
    /// it returns [`Effect`]s that this loop applies.
    reachability: ReachabilityState,
    /// Circuit reservations held while we are unreachable. A plain state
    /// machine rather than a task or a behaviour, because it needs `&mut Swarm`
    /// and swarm-level `ListenerClosed` events — neither of which a behaviour
    /// or a separate task can see.
    relays: RelayManager,
    /// Publishes [`AnnounceState`] to the announce loop. Sends are gated on a
    /// real change, so a consumer that only ever reacts to `changed()` does not
    /// re-announce on address churn.
    announce_tx: watch::Sender<AnnounceState>,
    /// The node's *configured* bootstraps, from
    /// [`NetworkConfig::effective_initial_peers`]. These were otherwise dialled
    /// exactly once, at startup: announces and routed dials go by peer id, the
    /// periodic refresh only walks peers kad still holds, and identify needs a
    /// live connection. So when a bootstrap's entry was evicted — dial failures
    /// during its restart window — nothing could turn its peer id back into an
    /// address, and the node kept listening but stopped announcing and
    /// reserving until *it* was restarted. The maintenance tick re-seeds these.
    ///
    /// From config, not from what `Command::Bootstrap` was handed: that dial
    /// set also carries the peer cache's remembered peers, mostly NATed or long
    /// gone, and re-dialling a hundred of those every tick would keep feeding
    /// unreachable peers back into the table for us to serve to others.
    bootstrap_addrs: Vec<Multiaddr>,
    /// Cadence of the maintenance arm (`NetworkConfig::kad_maintenance_interval`).
    kad_maintenance_interval: Duration,
    /// Relayed connections closed because a direct one replaced them.
    relayed_released: u64,
    /// Relayed connections closed for want of application traffic.
    relayed_idled: u64,
    /// `NetworkConfig::relayed_peer_keep_alive`.
    relayed_keep_alive: Duration,
}

/// A parked DHT lookup.
#[derive(Debug)]
enum PendingKad {
    /// `dht_find_peer`: on completion, read the target's addresses out of the
    /// routing table the query just populated.
    FindPeer {
        target: PeerId,
        reply: oneshot::Sender<P2PResult<Vec<Multiaddr>>>,
    },
    /// `bootstrap`'s kad walk — nothing to report, the dials already decided
    /// success. Tracked only so completion can be logged.
    Bootstrap,
    /// The periodic maintenance refresh.
    Maintenance,
    /// A peer lookup running on behalf of parked stream requests (see
    /// `pending_routed`): on completion, forward them — the walk has populated
    /// the routing table with whatever addresses exist.
    RoutedDial { target: PeerId },
}

/// A stream request parked while a `RoutedDial` lookup finds addresses for its
/// peer.
///
/// Go's p2pd wraps its host in a *routed host*: `NewStream` to a peer with no
/// known addresses transparently runs a DHT `FindPeer` first. rust-libp2p has
/// no equivalent — Kademlia only serves addresses it already has — so the
/// service replicates that here for the commands that dial by bare peer ID.
enum RoutedRequest {
    Unary {
        proto: String,
        data: Vec<u8>,
        reply: oneshot::Sender<unary::UnaryResult>,
    },
    RawStream {
        protos: Vec<String>,
        reply: oneshot::Sender<raw_stream::OpenResult>,
    },
    /// `ConnectPeer` with a bare `/p2p/<id>` address — no way to reach the
    /// peer was supplied, so the connect *is* the lookup. Go's daemon accepts
    /// exactly this from `shard run`'s pre-connect pass.
    Connect {
        reply: oneshot::Sender<P2PResult<PeerId>>,
    },
}

impl RoutedRequest {
    /// Whether this is session traffic that should hold the peer's connection open.
    fn is_application_traffic(&self) -> bool {
        match self {
            RoutedRequest::Unary { proto, .. } => is_application_proto(proto),
            RoutedRequest::RawStream { .. } => true,
            RoutedRequest::Connect { .. } => false,
        }
    }
}

/// Hivemind DHT calls go to every peer in passing, so they hold no connection open.
fn is_application_proto(proto: &str) -> bool {
    !proto.starts_with("DHTProtocol.")
}

/// How far one burst of parked routed requests has got: dial, then at most one
/// DHT lookup, then dial again.
#[derive(Default)]
struct RoutedAttempt {
    /// The dial in flight, if any.
    dial: Option<RoutedDial>,
    /// Whether the attempt's one lookup has been used.
    lookup_spent: bool,
    /// Whether the attempt's one extra dial on addresses learned mid-burst
    /// has been used.
    learned_retry_spent: bool,
    /// Routing-table entries [`NetworkService::forget_exhausted_entry`] took
    /// out, put back if the lookup finds nothing better.
    evicted: Vec<Multiaddr>,
}

enum RoutedDial {
    /// A dial we started; only this connection's outcome ends the attempt.
    Ours(ConnectionId),
    /// Ours was refused because a dial to the peer was already in flight, so
    /// any outcome for that peer is the one we are waiting on.
    Shared,
}

/// How many of a peer's connections hold a relay reservation on this node.
///
/// libp2p-relay tracks reservations per connection and reports each one's end
/// (`ReservationClosed`, `ReservationTimedOut`) separately, without the
/// connection id, so a count is the closest mirror: a peer with two connections
/// still holds a reservation when one of them drops it.
#[derive(Debug, Default)]
struct RelayReservations {
    held: HashMap<PeerId, usize>,
}

impl RelayReservations {
    /// A reservation was accepted; `renewed` means on a connection that
    /// already held one.
    fn granted(&mut self, peer: PeerId, renewed: bool) {
        let count = self.held.entry(peer).or_default();
        if !renewed || *count == 0 {
            *count += 1;
        }
    }

    /// One connection's reservation ended. Returns whether the peer still
    /// holds one elsewhere.
    fn released(&mut self, peer: &PeerId) -> bool {
        match self.held.entry(*peer) {
            Entry::Occupied(mut entry) => {
                *entry.get_mut() = entry.get().saturating_sub(1);
                if *entry.get() == 0 {
                    entry.remove();
                    false
                } else {
                    true
                }
            }
            Entry::Vacant(_) => false,
        }
    }

    /// The last connection to `peer` closed; nothing can survive that.
    fn forget(&mut self, peer: &PeerId) {
        self.held.remove(peer);
    }
}

/// Whether to open IPv6 listeners at all, given the mode and whether the host
/// has a v6 stack.
///
/// Separate from the per-address bind because `listen_on("/ip6/::/tcp/P")` is
/// not an availability test. Binding the *unspecified* address succeeds on
/// Linux even with `net.ipv6.conf.all.disable_ipv6=1`, so a node with IPv6
/// switched off at the kernel reported `ipv6_status = "active"` and advertised
/// itself dual-stack, while every concrete v6 address on the host was
/// unassignable. The loopback probe asks the question the bind does not.
///
/// A pure function so the six mode/host combinations are testable without a
/// swarm; the caller does the logging and the listening.
fn resolve_ipv6(mode: Ipv6Mode, loopback_ok: bool) -> Result<bool> {
    match (mode, loopback_ok) {
        (Ipv6Mode::Off, _) => Ok(false),
        (_, true) => Ok(true),
        (Ipv6Mode::On, false) => {
            anyhow::bail!("ipv6 is required but this host has no IPv6 loopback")
        }
        (Ipv6Mode::Auto, false) => Ok(false),
    }
}

impl NetworkService {
    /// Build the swarm, start listening, and spawn the event loop.
    ///
    /// Returns a [`NetworkHandle`] and the task's `JoinHandle`. Dropping every
    /// clone of the handle closes the command channel and ends the loop, so a
    /// caller that wants the service to outlive its own scope must keep a
    /// handle alive.
    pub fn spawn(
        config: NetworkConfig,
        keypair: identity::Keypair,
    ) -> Result<(NetworkHandle, tokio::task::JoinHandle<()>)> {
        let local_peer_id = keypair.public().to_peer_id();
        let behaviour_config = config.clone();

        // `SwarmBuilder` is a typestate: the chain's type differs with and
        // without QUIC, and only the finished swarm is one type. Hence a macro.
        macro_rules! finish {
            ($builder:expr) => {
                $builder
                    .context("configuring DNS resolution")?
                    // After `with_dns`: the circuit transport wraps the resolved
                    // one, which is why the closure below takes two arguments.
                    .with_relay_client(noise::Config::new, yamux::Config::default)
                    .context("configuring the relay client transport")?
                    .with_behaviour(|kp, relay_client| {
                        KwaaiBehaviour::new(kp, &behaviour_config, relay_client)
                    })
                    .map_err(|e| anyhow::anyhow!("configuring behaviour: {e}"))?
                    .with_swarm_config(|c| {
                        c.with_idle_connection_timeout(config.idle_connection_timeout)
                            // 0-RTT protocol negotiation on outbound
                            // substreams.
                            //
                            // The default, `V1`, writes the multistream-select
                            // proposal, waits for the peer to confirm it, and
                            // only then sends the payload — two round trips for
                            // one request. `V1Lazy` buffers the proposal and
                            // flushes it with the first application data, which
                            // is what go-libp2p does and why the p2pd path cost
                            // one round trip where this cost two.
                            //
                            // Safe in a mixed fleet: the wire bytes are
                            // identical and a *listener* behaves as `V1`
                            // regardless, so only our dialer changes.
                            //
                            // SCOPE: this sits on the swarm pool config and so
                            // applies to **every outbound substream of every
                            // behaviour** — ping, identify, kad, autonat,
                            // relay, dcutr, upnp and the raw-stream handler,
                            // not just unary. libp2p-swarm 0.47 has no
                            // per-behaviour override, so the two consequences
                            // below are accepted deliberately rather than
                            // worked around:
                            //
                            // - `ping`: its only transition to
                            //   `State::Inactive` is the `NegotiationFailed`
                            //   arm, now unreachable. A peer not serving
                            //   `/ipfs/ping/1.0.0` is re-pinged every 30s for
                            //   the connection's life. Latent today — every
                            //   fleet peer serves ping, and the go daemon does
                            //   so unconditionally.
                            // - `kad`: `on_fully_negotiated_outbound` marks the
                            //   protocol supported on the first negotiated
                            //   substream, which now fires before the remote
                            //   confirms anything, so a query to a non-kad
                            //   peer inserts it. Identify does NOT correct
                            //   that on its own — the later
                            //   ProtocolNotSupported only marks the entry
                            //   Disconnected, never removes it — so
                            //   `handle_identify_event` evicts any tabled peer
                            //   whose protocols lack our kad name. Measured on
                            //   the 2026-09-06 probe: 160 kubo peers tabled
                            //   and served to the fleet, from one query.
                            //   Not `BucketInserts::Manual`: routed dials rely
                            //   on the walk depositing its target in the table.
                            //
                            //   Which build you are in decides how far the
                            //   shortcut reaches. A stock (single-name) build
                            //   takes it on every kad substream — the false
                            //   confirm above fires for every foreign peer. The
                            //   `kad-multi-protocol` (bootstrap) build offers
                            //   two names, V1Lazy only shortcuts the *last*
                            //   offer (see `dialer_select.rs`), so its
                            //   preferred name negotiates eagerly — refusals
                            //   visible, at +1 RTT per substream (+2 against a
                            //   legacy-only peer). Accepted for the migration
                            //   window on the handful of hosts that run it.
                            //
                            // Gating laziness itself on identify's known-protocol
                            // set, as go does, would also fix `ping`; swarm 0.47
                            // has no per-behaviour override, so that remains open.
                            //
                            // Raw streams opt out via a trailing sentinel
                            // protocol, so their refusals stay eager — see
                            // `raw_stream.rs`.
                            .with_substream_upgrade_protocol_override(
                                libp2p::core::upgrade::Version::V1Lazy,
                            )
                    })
                    .build()
            };
        }

        let tcp = SwarmBuilder::with_existing_identity(keypair)
            .with_tokio()
            .with_tcp(
                // No `.port_reuse(true)`: deprecated since 0.54 and a no-op.
                // Reuse is per-dial now, which is what DCUtR needs — a hole
                // punch must leave from the port the peer is aiming at.
                tcp::Config::default().nodelay(true),
                noise::Config::new,
                yamux::Config::default,
            )
            .context("configuring TCP transport")?;

        let mut swarm = if config.enable_quic {
            finish!(tcp.with_quic().with_dns())
        } else {
            finish!(tcp.with_dns())
        };

        let ipv6_mode = config.ipv6.effective();
        let listen_addrs = config
            .swarm_listen_addrs()
            .iter()
            .map(|a| {
                a.parse::<Multiaddr>()
                    .with_context(|| format!("parsing listen address {a}"))
            })
            .collect::<Result<Vec<_>>>()?;
        // A config error, checked before the host is: an explicit v4-only
        // listen set can never satisfy `ipv6: true`.
        if ipv6_mode == Ipv6Mode::On && !listen_addrs.iter().any(has_ip6) {
            anyhow::bail!("ipv6 is required but listen_addrs has no IPv6 address");
        }
        // Probe before listening, not by listening: see `resolve_ipv6`.
        let open_v6 = resolve_ipv6(ipv6_mode, ipv6_loopback_available())?;
        if ipv6_mode != Ipv6Mode::Off && !open_v6 {
            warn!("IPv6 unavailable on this host, running IPv4-only");
        }
        // What the host can do, not what the mode asked for: a node that fell
        // back to v4-only under `auto` must not dial or announce v6.
        let policy = AddrPolicy {
            strict: config.require_global_ips,
            ipv6: open_v6,
        };

        let mut ipv6_listening = false;
        let mut ipv6_warned = false;
        for addr in listen_addrs {
            let v6 = has_ip6(&addr);
            if v6 && !open_v6 {
                debug!(%addr, "skipping IPv6 listen address");
                continue;
            }
            match swarm.listen_on(addr.clone()) {
                Ok(_) => {
                    ipv6_listening |= v6;
                    debug!(%addr, "listening");
                }
                // `ipv6: true` is an operator saying v6 is the point of this
                // deployment, so a silent v4-only fallback is the failure.
                Err(e) if v6 && ipv6_mode == Ipv6Mode::On => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("ipv6 is required but listening on {addr} failed")));
                }
                // One failed listener (commonly IPv6 on a v4-only host) must
                // not sink the whole node.
                Err(e) if v6 => {
                    if !ipv6_warned {
                        ipv6_warned = true;
                        warn!(%addr, error = %e, "IPv6 unavailable on this host, running IPv4-only");
                    }
                }
                Err(e) => warn!(%addr, error = %e, "failed to listen on address"),
            }
        }

        let ipv6_status = match (ipv6_mode, ipv6_listening) {
            (Ipv6Mode::Off, _) => Ipv6Status::Off,
            (_, true) => Ipv6Status::Active,
            (_, false) => Ipv6Status::Unavailable,
        };
        if config.ipv6 != Ipv6Mode::Off && !IPV6_BUILD {
            warn!("ipv6 requested but this build has no ipv6 support");
        }

        // A declared external address is an instruction, not a guess, so a
        // malformed one is a hard error — silently ignoring it would leave the
        // node quietly unreachable in exactly the deployment that took the
        // trouble to configure it.
        let declared = config
            .external_addr
            .as_deref()
            .map(|addr| {
                addr.parse::<Multiaddr>()
                    .with_context(|| format!("parsing external_addr {addr}"))
            })
            .transpose()?;

        let (reachability, startup_effects) = ReachabilityState::new(
            config.force_private,
            declared,
            config.identify_min_confirmations,
            config.require_global_ips,
            policy.ipv6,
        );

        let (tx, rx) = mpsc::channel(COMMAND_CHANNEL_SIZE);
        let (announce_tx, announce_rx) = watch::channel(AnnounceState::initial());
        let mut service = Self {
            swarm,
            commands: rx,
            pending_dials: HashMap::new(),
            pending_kad: HashMap::new(),
            pending_routed: HashMap::new(),
            routed_attempts: HashMap::new(),
            routed_backoff: DialBackoff::default(),
            routed_tried: HashMap::new(),
            connections: HashMap::new(),
            autonat_dialbacks: PendingDialBacks::default(),
            learned_addrs: LearnedAddrs::new(local_peer_id),
            lan_peers: LanPeers::new(local_peer_id),
            lan_dials: HashSet::new(),
            subnets: LocalSubnets::default(),
            min_observers: config.identify_min_confirmations,
            pinned_addrs: HashMap::new(),
            last_connected: HashMap::new(),
            observed_addrs: HashMap::new(),
            policy,
            ipv6_status,
            dials_quic: config.enable_quic,
            peer_protocols: HashMap::new(),
            relay_reservations: RelayReservations::default(),
            relay_stats: Default::default(),
            dial_stats: Default::default(),
            summary_window: crate::diag::SummaryWindow::new(Instant::now()),
            peer_rtt: HashMap::new(),
            peer_agent: HashMap::new(),
            unary_handlers: HashMap::new(),
            stream_handlers: HashMap::new(),
            reachability,
            relays: RelayManager::new(
                &config.trusted_relays,
                config.max_relay_reservations,
                policy,
            )
            .with_initial_peers(&config.effective_initial_peers()),
            announce_tx,
            bootstrap_addrs: config
                .effective_initial_peers()
                .iter()
                .filter_map(|addr| match addr.parse::<Multiaddr>() {
                    Ok(parsed) => Some(parsed),
                    Err(e) => {
                        warn!(%addr, error = %e, "unparseable bootstrap address; not re-seeding it");
                        None
                    }
                })
                .collect(),
            kad_maintenance_interval: config
                .kad_maintenance_interval
                .max(MIN_KAD_MAINTENANCE_INTERVAL),
            relayed_released: 0,
            relayed_idled: 0,
            relayed_keep_alive: config.relayed_peer_keep_alive,
        };
        service.apply_reachability_effects(startup_effects);
        // `force_private` starts Private, so this is what makes reservations
        // begin at t=0 rather than after the grace period.
        service.sync_relay_enablement();
        // A declared external address or `force_private` means the node already
        // knows where it stands, so the announce loop can start immediately
        // instead of waiting out the grace period.
        service.publish_announce_state();

        let task = tokio::spawn(service.run());
        info!(
            peer_id = %local_peer_id,
            ipv6 = %config.ipv6,
            ipv6_status = ipv6_status.as_str(),
            "network service started"
        );
        Ok((
            NetworkHandle::new(local_peer_id, tx, config.request_timeout, announce_rx),
            task,
        ))
    }

    /// The event loop. Exits on `Command::Shutdown` or when all handles drop.
    async fn run(mut self) {
        let mut maintenance = tokio::time::interval(self.kad_maintenance_interval);
        // The first tick fires immediately; skip it so startup does not race
        // the initial bootstrap dial.
        maintenance.tick().await;

        // Fires once. Until it does, "no evidence" means "not yet"; after it,
        // the identify-consensus fallback decides and a node that has heard
        // nothing settles on Private rather than staying Unknown — and
        // therefore silent — indefinitely.
        let identify_grace = tokio::time::sleep(IDENTIFY_GRACE);
        tokio::pin!(identify_grace);
        let mut grace_fired = false;

        // Retries relays whose backoff has expired. Short, because it is the
        // only thing that recovers a node whose every candidate was in backoff
        // the last time it tried. Also retries LAN dials to mDNS-found peers.
        let mut relay_tick = tokio::time::interval(RELAY_TICK_INTERVAL);
        relay_tick.tick().await;

        let mut summary_tick = tokio::time::interval(crate::diag::SUMMARY_INTERVAL);
        // After a stall or sleep, one summary rather than a burst of empty ones.
        summary_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        summary_tick.tick().await;

        // Closes retiring relayed connections once their last request finishes.
        let mut retire_tick = tokio::time::interval(RETIRE_CHECK_INTERVAL);
        retire_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                command = self.commands.recv() => {
                    match command {
                        Some(Command::Shutdown { reply }) => {
                            debug!("shutdown requested");
                            self.fail_all_pending(P2PError::NotInitialized);
                            let _ = reply.send(());
                            break;
                        }
                        Some(command) => self.handle_command(command),
                        None => {
                            debug!("all handles dropped; stopping network service");
                            self.fail_all_pending(P2PError::NotInitialized);
                            break;
                        }
                    }
                }
                event = self.swarm.select_next_some() => {
                    self.handle_swarm_event(event);
                }
                _ = maintenance.tick() => {
                    self.reseed_lost_bootstraps();
                    self.refresh_routing_table();
                }
                _ = &mut identify_grace, if !grace_fired => {
                    grace_fired = true;
                    let effects = self.reachability.on_grace_elapsed(&self.observed_addrs);
                    self.apply_reachability_effects(effects);
                    self.sync_relay_enablement();
                }
                _ = relay_tick.tick() => {
                    let actions = self.relays.on_tick(Instant::now());
                    self.apply_relay_actions(actions);
                    self.retry_lan_dials(Instant::now());
                }
                _ = summary_tick.tick() => self.log_summaries(),
                _ = retire_tick.tick() => {
                    self.retire_relayed();
                    self.idle_out_relayed();
                }
            }
        }
        info!("network service stopped");
    }

    // ------------------------------------------------------------------
    // Commands
    // ------------------------------------------------------------------

    /// Apply one command. Must never await or block — anything slow gets parked
    /// in a pending map and resolved from `handle_swarm_event`.
    fn handle_command(&mut self, command: Command) {
        match command {
            Command::ConnectPeer { addr, reply } => {
                match peer_id_from_multiaddr(&addr) {
                    // A bare `/p2p/<id>` carries no way to reach the peer:
                    // resolve it through the DHT like Go's routed host instead
                    // of dialing an address that has no transport.
                    Some(peer) if strip_p2p(&addr).is_empty() => {
                        self.dispatch_routed(peer, RoutedRequest::Connect { reply });
                    }
                    _ => match self.dial(addr.clone()) {
                        Ok(connection_id) => {
                            self.pending_dials.insert(connection_id, reply);
                        }
                        // Already connected: the caller asked to be connected
                        // and is, so answer success rather than surfacing an
                        // error for a no-op.
                        Err(P2PError::AlreadyConnected) => {
                            let resolved = dest_peer_id(&addr);
                            let _ = reply.send(
                                resolved.ok_or_else(|| P2PError::DialFailed(addr.to_string())),
                            );
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    },
                }
            }

            // Seed, then dial exactly as a bare-PeerId connect does. The
            // seeding is the point: `dispatch_routed` reads its candidates
            // through `candidate_addresses`, which puts learned addresses
            // first, so the supplied ones are tried before the routing table
            // and the DHT walk stays available behind them.
            Command::ConnectPeerWithAddrs { peer, addrs, reply } => {
                let quic = self.dials_quic;
                let addrs = addrs
                    .into_iter()
                    .filter(|a| uses_dialable_transport(a, quic));
                let added = self.learned_addrs.insert(peer, addrs);
                debug!(%peer, added, "connect with supplied addresses");
                self.dispatch_routed(peer, RoutedRequest::Connect { reply });
            }

            Command::DisconnectPeer { peer, reply } => {
                self.swarm.behaviour_mut().keep_alive.release(&peer);
                let result = match self.swarm.disconnect_peer_id(peer) {
                    Ok(()) => Ok(()),
                    Err(()) => Err(P2PError::PeerNotFound(peer.to_base58())),
                };
                self.connections.remove(&peer);
                let _ = reply.send(result);
            }

            Command::ListPeers { reply } => {
                let _ = reply.send(self.collect_peers());
            }

            Command::NetworkSnapshot { reply } => {
                let routing = self.collect_routing_peers();
                let mut observed: Vec<(Multiaddr, usize)> = self
                    .observed_addrs
                    .iter()
                    .map(|(addr, observers)| (addr.clone(), observers.len()))
                    .collect();
                observed.sort_by(|a, b| b.1.cmp(&a.1));

                let _ = reply.send(NetworkSnapshot {
                    local_peer_id: *self.swarm.local_peer_id(),
                    peers: self.collect_peers(),
                    routing,
                    reachability: self.reachability.current().clone(),
                    relay_addrs: self.relays.confirmed_addrs(),
                    observed_addrs: observed,
                    listen_addrs: self.swarm.listeners().cloned().collect(),
                    ipv6: self.ipv6_status,
                    local_protocols: self.collect_local_protocols(),
                    last_contact: self
                        .last_connected
                        .iter()
                        .map(|(p, at)| (*p, at.elapsed()))
                        .collect(),
                    hole_punch: self.hole_punch_stats(),
                });
            }

            Command::ObservedAddrs { reply } => {
                let mut addrs: Vec<(Multiaddr, usize)> = self
                    .observed_addrs
                    .iter()
                    .map(|(addr, observers)| (addr.clone(), observers.len()))
                    .collect();
                // Most-confirmed first — callers generally want the best
                // external-address candidate.
                addrs.sort_by(|a, b| b.1.cmp(&a.1));
                let _ = reply.send(addrs);
            }

            Command::ListenAddrs { reply } => {
                let addrs = self.swarm.listeners().cloned().collect();
                let _ = reply.send(addrs);
            }

            Command::ExternalAddrs { reply } => {
                let addrs = self.swarm.external_addresses().cloned().collect();
                let _ = reply.send(addrs);
            }

            Command::DialCandidates { peer, reply } => {
                let _ = reply.send(self.dial_candidates(&peer));
            }

            Command::PeerProtocols { peer, reply } => {
                let _ = reply.send(self.peer_protocols.get(&peer).cloned());
            }

            Command::Reachability { reply } => {
                let _ = reply.send(self.reachability.current().clone());
            }

            // A walk over in-memory k-buckets — bounded by the routing table
            // size (k=20 per bucket, 256 buckets) and never touching the
            // network, so it is safe in the event loop.
            Command::RoutingPeers { reply } => {
                let _ = reply.send(
                    self.collect_routing_peers()
                        .into_iter()
                        .map(|e| e.peer_id)
                        .collect(),
                );
            }

            // Routing table ∪ connected set, address-filtered. Same in-memory
            // walk as `RoutingPeers`, plus a pass over `connections`, so it is
            // equally safe in the event loop.
            Command::KnownPeers { reply } => {
                let routing: Vec<PeerId> = self
                    .swarm
                    .behaviour_mut()
                    .kad
                    .kbuckets()
                    .flat_map(|bucket| {
                        bucket
                            .iter()
                            .map(|entry| *entry.node.key.preimage())
                            .collect::<Vec<_>>()
                    })
                    .collect();

                let connected: Vec<PeerId> = self.connections.keys().copied().collect();

                let mut merged: HashMap<PeerId, KnownPeer> = HashMap::new();
                for peer in routing.into_iter().chain(connected.into_iter()) {
                    if merged.contains_key(&peer) {
                        continue;
                    }
                    // `known_addresses` already merges the routing-table entry
                    // with live connection addresses and applies the
                    // announceable filter, so there is one source of truth for
                    // "can this be dialed".
                    let addrs = self.known_addresses(&peer);
                    if addrs.is_empty() {
                        continue;
                    }
                    let connected = self.connections.contains_key(&peer);
                    merged.insert(
                        peer,
                        KnownPeer {
                            peer_id: peer,
                            addrs,
                            connected,
                        },
                    );
                }

                let _ = reply.send(merged.into_values().collect());
            }

            Command::DhtFindPeer { peer, reply } => {
                // Short-circuit: if we already have addresses (routing table or
                // a live connection) there is no need for a network walk.
                let known = self.known_addresses(&peer);
                if !known.is_empty() {
                    let _ = reply.send(Ok(known));
                    return;
                }
                let query_id = self.swarm.behaviour_mut().kad.get_closest_peers(peer);
                self.pending_kad.insert(
                    query_id,
                    PendingKad::FindPeer {
                        target: peer,
                        reply,
                    },
                );
            }

            Command::AddKadAddress { peer, addr, reply } => {
                // Deliberately not capped (unlike the identify path): this is
                // the operator naming an address, not a peer claiming one. A
                // symmetric-NAT peer flooding identify must never be able to
                // evict a bootstrap address someone configured by hand.
                self.pin_address(peer, strip_dest_p2p(&addr));
                self.swarm.behaviour_mut().kad.add_address(&peer, addr);
                let _ = reply.send(());
            }

            Command::RemoveKadPeer { peer, reply } => {
                self.pinned_addrs.remove(&peer);
                let existed = self.swarm.behaviour_mut().kad.remove_peer(&peer).is_some();
                let _ = reply.send(existed);
            }

            Command::Bootstrap { peers, reply } => {
                let _ = reply.send(self.start_bootstrap(peers));
            }

            // While parked in `pending_routed` the service owns `reply`; see
            // `fail_all_pending`.
            Command::CallUnary {
                peer,
                proto,
                data,
                reply,
            } => {
                self.dispatch_routed(peer, RoutedRequest::Unary { proto, data, reply });
            }

            Command::AddUnaryHandler {
                proto,
                sender,
                reply,
            } => {
                self.swarm
                    .behaviour_mut()
                    .unary
                    .register_protocol(UnaryProtocol::new(proto.clone()));
                // Re-registering replaces the sender; dropping the old one ends
                // the previous handler's dispatch task.
                self.unary_handlers.insert(proto.clone(), sender);
                debug!(%proto, "unary handler registered");
                let _ = reply.send(());
            }

            Command::RemoveUnaryHandler { proto, reply } => {
                let existed = self.unregister_unary(&proto);
                let _ = reply.send(existed);
            }

            // Same ownership story as `CallUnary`.
            Command::OpenRawStream {
                peer,
                protos,
                reply,
            } => {
                self.dispatch_routed(peer, RoutedRequest::RawStream { protos, reply });
            }

            Command::AddStreamHandler {
                protos,
                sender,
                reply,
            } => {
                let mut refused = Vec::new();
                for proto in protos {
                    if proto.is_empty() {
                        refused.push(proto);
                        continue;
                    }
                    // Refuse rather than replace: unlike a unary handler, a raw
                    // stream handler is an *accept loop* belonging to one
                    // process, and silently rebinding it would strand the first
                    // owner's receiver with no way to notice. This matches Go's
                    // `doStreamHandler` with `balanced` false.
                    if self.stream_handlers.contains_key(&proto) {
                        refused.push(proto);
                        continue;
                    }
                    self.swarm
                        .behaviour_mut()
                        .raw_stream
                        .register_protocol(UnaryProtocol::new(proto.as_str()));
                    self.stream_handlers.insert(proto.clone(), sender.clone());
                    debug!(%proto, "raw stream handler registered");
                }
                let _ = reply.send(refused);
            }

            Command::RemoveStreamHandler { protos, reply } => {
                let mut removed = Vec::new();
                for proto in protos {
                    if self.unregister_stream(&proto) {
                        removed.push(proto);
                    }
                }
                let _ = reply.send(removed);
            }

            // Handled in `run` so the loop can break.
            Command::Shutdown { reply } => {
                let _ = reply.send(());
            }
        }
    }

    /// One [`PeerInfo`] per live connection, enriched with whatever identify
    /// and ping have learned so far.
    ///
    /// Per-connection, not per-peer: a peer with both a relay path and a direct
    /// path appears twice, deliberately — that duplication is how a hole-punch
    /// upgrade becomes visible. The enrichment fields are keyed by peer, so the
    /// two rows share them.
    fn collect_peers(&self) -> Vec<PeerInfo> {
        self.connections
            .iter()
            .flat_map(|(peer_id, conns)| {
                let rtt = self.peer_rtt.get(peer_id).copied();
                let agent_version = self.peer_agent.get(peer_id).cloned();
                let protocols = self
                    .peer_protocols
                    .get(peer_id)
                    .cloned()
                    .unwrap_or_default();
                conns.values().map(move |c| PeerInfo {
                    peer_id: *peer_id,
                    addr: c.addr.clone(),
                    direction: c.direction,
                    via: c.via.clone(),
                    dcutr: c.dcutr,
                    rtt,
                    agent_version: agent_version.clone(),
                    protocols: protocols.clone(),
                })
            })
            .collect()
    }

    /// Protocols this node serves, sorted and deduplicated.
    ///
    /// Read off the registered handlers rather than from the swarm: libp2p
    /// keeps its advertised protocol set private to `Swarm`, and the handlers
    /// are the more honest answer anyway — they are what this node will
    /// actually do for a peer that asks.
    fn collect_local_protocols(&mut self) -> Vec<String> {
        let mut protos: Vec<String> = self
            .unary_handlers
            .keys()
            .chain(self.stream_handlers.keys())
            .cloned()
            .collect();
        protos.extend(
            self.swarm
                .behaviour_mut()
                .kad
                .protocol_names()
                .iter()
                .map(|p| p.to_string()),
        );
        protos.sort();
        protos.dedup();
        protos
    }

    /// Every peer in the Kademlia routing table.
    ///
    /// A walk over in-memory k-buckets — bounded by the routing table size
    /// (k=20 per bucket, 256 buckets) and never touching the network, so it is
    /// safe in the event loop.
    fn collect_routing_peers(&mut self) -> Vec<RoutingEntry> {
        // Taken before the mutable behaviour borrow, and used to derive each
        // entry's bucket from its distance rather than from the walk's
        // position: `kbuckets()` skips empty buckets, so an index counted off
        // the iteration would be a position in a filtered list, not the
        // bucket's real index.
        let local_key = kad::KBucketKey::from(*self.swarm.local_peer_id());

        self.swarm
            .behaviour_mut()
            .kad
            .kbuckets()
            .flat_map(|bucket| {
                // Per bucket, not per entry, so they are read once out here.
                let bucket_entries = bucket.num_entries();
                let bucket_pending = bucket.has_pending();

                bucket
                    .iter()
                    .map(|entry| {
                        let distance = local_key.distance(entry.node.key);
                        RoutingEntry {
                            peer_id: *entry.node.key.preimage(),
                            // Reported alongside the peer rather than dropped:
                            // an entry with no usable address is a peer we know
                            // of but cannot dial, and without the addresses
                            // that is indistinguishable on screen from one we
                            // simply have not connected to yet.
                            addrs: entry
                                .node
                                .value
                                .iter()
                                .filter(|a| !a.is_empty())
                                .cloned()
                                .collect(),
                            status: entry.status,
                            // Only the local key itself has distance 0, and it
                            // is in no bucket, so the fallback is unreachable.
                            bucket: distance.ilog2().unwrap_or(0) as u8,
                            bucket_entries,
                            bucket_pending,
                            distance,
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Dial `addr`, seeding the routing table with it when it carries a
    /// `/p2p/<peer-id>` component.
    ///
    /// Redundant when we are already connected to the named peer, so those
    /// dials are suppressed. `DialOpts::from(Multiaddr)` cannot express that:
    /// it builds the *unknown-peer-id* variant, which hardcodes
    /// `PeerCondition::Always` and offers no `condition()` at all. The result
    /// was a second connection to every bootstrap on each re-dial — same peer,
    /// byte-identical address, indistinguishable in `list_peers` — held until
    /// libp2p reaped it on keepalive ~45 s later.
    ///
    /// When the address names a peer we can use the peer-id builder instead,
    /// which does take a condition. A bare address (no `/p2p/`) has no peer to
    /// compare against and keeps the old unconditional behaviour.
    fn dial(&mut self, addr: Multiaddr) -> P2PResult<ConnectionId> {
        use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};

        // `dest_peer_id`, not `peer_id_from_multiaddr`: the latter returns the
        // *first* `/p2p`, which on a circuit address is the relay. Filing the
        // circuit under the relay's key would both pollute the relay's entry
        // and leave the destination with no route.
        if let Some(peer) = dest_peer_id(&addr) {
            // Kad wants the address without the trailing /p2p component; it
            // re-attaches it itself via `with_p2p`. A bare `/p2p/<id>` strips
            // to an *empty* multiaddr — seeding that would poison the routing
            // table with an undialable entry that `known_addresses` then
            // mistakes for a way to reach the peer.
            //
            // `strip_dest_p2p` keeps a circuit's relay hop: without it the
            // stored entry reads `/…/p2p-circuit` with no relay named, and
            // every later dial of it fails with "Missing relay peer id".
            let stripped = strip_dest_p2p(&addr);
            if !stripped.is_empty() {
                // Uncapped for the same reason as `AddKadAddress`: an address
                // we are actively dialing is our own intent, not a remote
                // claim, and is the one entry least worth evicting.
                self.pin_address(peer, stripped.clone());
                self.swarm.behaviour_mut().kad.add_address(&peer, stripped);
            }
        }

        // Condition on the peer the address reaches — for a circuit the
        // destination, not the relay: a peer we already reach is not worth a
        // second circuit.
        let peer = dest_peer_id(&addr);

        // Nothing here touches the port policy. `DialOpts` defaults to
        // `PortUse::Reuse` — `#[default]` on the enum itself — and that default
        // exists for one reason: reusing the listen port as a dial's source
        // port is what makes NAT traversal work. It puts our listen port's NAT
        // binding into the address peers observe for us, and that observed
        // address is the only thing DCUtR has to punch at.
        //
        // Overriding it with `allocate_new_port()` is what silently disabled
        // hole punching for a release. The upstream dcutr example sets no port
        // policy at all; neither do we.
        let opts = match peer {
            // DisconnectedAndNotDialing rather than Disconnected: the latter
            // still permits a second dial while the first is in flight, which
            // is exactly the window a periodic re-dial lands in.
            // A circuit is the fallback path, so only a live connection
            // suppresses it, never another dial still in flight.
            Some(peer) => DialOpts::peer_id(peer)
                .addresses(vec![addr.clone()])
                .condition(if is_circuit(&addr) {
                    PeerCondition::Disconnected
                } else {
                    PeerCondition::DisconnectedAndNotDialing
                })
                .build(),
            // `unknown_peer_id().address(..)` and `DialOpts::from(addr)` are
            // the same dial; the builder form just reads consistently above.
            _ => DialOpts::unknown_peer_id().address(addr.clone()).build(),
        };
        let connection_id = opts.connection_id();
        match self.swarm.dial(opts) {
            Ok(()) => {
                debug!(%addr, ?connection_id, "dialing");
                Ok(connection_id)
            }
            // Not a failure: the condition held, meaning we are already
            // connected or already dialing. Reported as its own error so
            // callers can tell "no dial was needed" from "the dial failed" —
            // `ConnectPeer` in particular must answer success here, since the
            // caller's goal (be connected to this peer) is already met.
            Err(DialError::DialPeerConditionFalse(_)) => {
                debug!(%addr, "already connected or dialing — skipping redundant dial");
                Err(P2PError::AlreadyConnected)
            }
            Err(e) => Err(P2PError::DialFailed(format!("{addr}: {e}"))),
        }
    }

    /// Dial every bootstrap address and kick off a Kademlia bootstrap.
    ///
    /// Dials are fire-and-forget here (their outcomes surface as swarm events
    /// and connection state); the error case we care about is "nothing to dial
    /// and no peers known", which would make `kad.bootstrap()` fail anyway.
    fn start_bootstrap(&mut self, peers: Vec<Multiaddr>) -> P2PResult<()> {
        let mut dialed = 0usize;
        let mut last_error = None;
        for addr in peers {
            if !self.policy.dialable(&addr) {
                debug!(%addr, "skipping bootstrap address: ipv6 is disabled");
                continue;
            }
            match self.dial(addr.clone()) {
                // A skipped dial counts as reached: we are already connected
                // to that bootstrap, which is what the dial was for. Counting
                // it as a failure would make a re-bootstrap on a healthy node
                // look like a total failure.
                Ok(_) | Err(P2PError::AlreadyConnected) => dialed += 1,
                Err(e) => {
                    warn!(%addr, error = %e, "bootstrap dial failed to start");
                    last_error = Some(e);
                }
            }
        }

        match self.swarm.behaviour_mut().kad.bootstrap() {
            Ok(query_id) => {
                self.pending_kad.insert(query_id, PendingKad::Bootstrap);
                info!(dialed, "bootstrap started");
                Ok(())
            }
            Err(e) => {
                // NoKnownPeers: every address failed to even parse into a dial.
                if dialed == 0 {
                    Err(last_error.unwrap_or_else(|| P2PError::DhtError(format!("bootstrap: {e}"))))
                } else {
                    // Dials are in flight; kad will have peers shortly and the
                    // maintenance tick will retry.
                    debug!(error = %e, "kad bootstrap deferred until a peer connects");
                    Ok(())
                }
            }
        }
    }

    /// Re-dial configured bootstraps we have not managed a connection to since
    /// the previous tick.
    ///
    /// Eviction is routine — `forget_exhausted_entry` removes a peer whose
    /// every address failed, which is what a bootstrap restart window looks
    /// like — but recovery used to depend on some *other* peer walking us back
    /// to it. On a small DHT, or when every bootstrap restarted at once (a
    /// fleet migration), no such peer exists and the node wedged: listeners
    /// up, announces and relay reservations dead until the node restarted.
    fn reseed_lost_bootstraps(&mut self) {
        if self.bootstrap_addrs.is_empty() {
            return;
        }
        let connected: HashSet<PeerId> = self.connections.keys().copied().collect();
        let stale: Vec<Multiaddr> = bootstraps_to_reseed(
            &self.bootstrap_addrs,
            &connected,
            &self.last_connected,
            Instant::now(),
            self.kad_maintenance_interval,
        )
        .into_iter()
        .cloned()
        .collect();
        for addr in stale {
            info!(%addr, "no recent connection to this configured bootstrap; re-dialing");
            match self.dial(addr.clone()) {
                Ok(_) | Err(P2PError::AlreadyConnected) => {}
                Err(e) => debug!(%addr, error = %e, "bootstrap re-seed dial failed to start"),
            }
        }
    }

    /// Periodic bucket refresh. A failure here is expected while isolated.
    fn refresh_routing_table(&mut self) {
        match self.swarm.behaviour_mut().kad.bootstrap() {
            Ok(query_id) => {
                trace!("kad routing table refresh started");
                self.pending_kad.insert(query_id, PendingKad::Maintenance);
            }
            Err(e) => trace!(error = %e, "kad refresh skipped"),
        }
    }

    /// Every address kad's routing table holds for `peer`.
    fn table_addrs(&mut self, peer: &PeerId) -> Vec<Multiaddr> {
        self.swarm
            .behaviour_mut()
            .kad
            .kbucket(*peer)
            .into_iter()
            .flat_map(|bucket| {
                bucket
                    .iter()
                    .filter(|entry| entry.node.key.preimage() == peer)
                    .flat_map(|entry| entry.node.value.iter().cloned())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Forget every circuit through this node that kad holds for `peer`.
    /// Identify puts a NATed peer's circuit into the k-bucket, which is how
    /// a walk finds it; once the reservation behind it ends the address is
    /// a dial that fails, and kad would keep serving it.
    fn drop_own_circuits(&mut self, peer: PeerId) {
        let local = *self.swarm.local_peer_id();
        let stale: Vec<Multiaddr> = self
            .table_addrs(&peer)
            .into_iter()
            .filter(|addr| circuit_relay(addr) == Some(local))
            .collect();
        for addr in stale {
            self.swarm.behaviour_mut().kad.remove_address(&peer, &addr);
        }
    }

    /// Keep what a walk learned about `target`. kad hands back each closer
    /// peer's addresses with the result but only tables the ones it managed
    /// to connect to, so a NATed peer answered from a bootstrap's table — the
    /// one case a walk exists for — would be reported found and then dialed
    /// with nothing. Returns whether the walk found the target at all.
    fn seed_walk_addrs(
        &mut self,
        target: PeerId,
        result: &Result<kad::GetClosestPeersOk, kad::GetClosestPeersError>,
    ) -> bool {
        let peers = match result {
            Ok(ok) => &ok.peers,
            Err(kad::GetClosestPeersError::Timeout { peers, .. }) => peers,
        };
        // Whatever `forget_exhausted_entry` just took out failed on every
        // address; a walk answer repeating them must not put them back.
        let evicted = self
            .routed_attempts
            .get(&target)
            .map(|attempt| attempt.evicted.clone())
            .unwrap_or_default();
        let mut found = false;
        for info in peers.iter().filter(|p| p.peer_id == target) {
            found = true;
            for addr in walk_addrs_to_seed(&info.addrs, &evicted, self.policy.strict) {
                self.add_routing_address(&target, addr);
            }
        }
        found
    }

    fn known_addresses(&mut self, peer: &PeerId) -> Vec<Multiaddr> {
        let policy = self.policy;
        self.candidate_addresses(peer, move |a| policy.announceable(a))
    }

    /// Every address we could try for `peer`; unlike [`Self::known_addresses`]
    /// it keeps loopback and LAN, which is how two nodes on one host reach each other.
    /// A peer behind our own router is tried on its LAN addresses first.
    fn dial_candidates(&mut self, peer: &PeerId) -> Vec<Multiaddr> {
        let policy = self.policy;
        let rest = self.candidate_addresses(peer, move |a| policy.dialable(a));
        let own = self.own_addrs();
        let mut addrs: Vec<Multiaddr> = self
            .lan_peers
            .dial_addrs(peer)
            .into_iter()
            .filter(|a| !own.is_ours(a) && uses_dialable_transport(a, self.dials_quic))
            .collect();
        for addr in rest {
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        addrs
    }

    /// `table_filter` decides which routing-table entries qualify; a live
    /// connection's address always does, since we are on it.
    ///
    /// Learned addresses come **first**. They arrive from a record the peer
    /// signed about itself, or from a caller that supplied them with a connect
    /// request, so they are both fresher and more specific than a table entry
    /// — which may be anything a remote reported during a walk, and for a
    /// NATed peer is usually a LAN address or a stale NAT port. The filter
    /// applies to them too: they are a remote claim like any other.
    fn candidate_addresses(
        &mut self,
        peer: &PeerId,
        table_filter: impl Fn(&Multiaddr) -> bool,
    ) -> Vec<Multiaddr> {
        let mut addrs: Vec<Multiaddr> = self
            .learned_addrs
            .get(peer)
            .iter()
            .filter(|a| table_filter(a))
            .cloned()
            .collect();

        if let Some(bucket) = self.swarm.behaviour_mut().kad.kbucket(*peer) {
            for entry in bucket.iter() {
                if entry.node.key.preimage() == peer {
                    // Skip empty entries: an address with no transport cannot
                    // be dialed, only mistaken for reachability.
                    addrs.extend(
                        entry
                            .node
                            .value
                            .iter()
                            .filter(|a| !a.is_empty() && table_filter(a))
                            .cloned(),
                    );
                }
            }
        }

        if let Some((_, pinned)) = self.pinned_addrs.get(peer) {
            let fresh: Vec<Multiaddr> = pinned
                .iter()
                .filter(|a| !addrs.contains(a) && table_filter(a))
                .cloned()
                .collect();
            addrs.extend(fresh);
        }

        if let Some(conns) = self.connections.get(peer) {
            for conn in conns.values() {
                if !addrs.contains(&conn.addr) {
                    addrs.push(conn.addr.clone());
                }
            }
        }

        // Hand back addresses *without* the destination `/p2p/<peer-id>`: kad
        // stores fully-qualified ones (since libp2p 0.54) while connection
        // addresses never carry one, and callers append the id themselves — so
        // a mixed bag yields `/p2p/<id>/p2p/<id>`, which parses and then fails
        // to dial.
        //
        // Only the *destination* id goes. A circuit address also carries the
        // relay's id before `/p2p-circuit`, and that one has to survive: this
        // is the single place `connect`, the routed dial and the GUI peer table
        // all read addresses back, so stripping it here made every relay-only
        // peer undialable from the native path while p2pd reached them fine.
        for addr in &mut addrs {
            *addr = strip_dest_p2p(addr);
        }
        addrs.retain(|a| !a.is_empty());

        // An address of ours filed under someone else's id reaches our own
        // listener and fails `WrongPeerId` (issue #108, at the other supplier).
        let own = self.own_addrs();
        addrs.retain(|a| !own.is_ours(a));

        // Order-preserving, not `dedup()`: with learned addresses ahead of the
        // table the same address arriving from both sources is no longer
        // adjacent, and `Vec::dedup` only collapses neighbours.
        let mut seen: HashSet<Multiaddr> = HashSet::new();
        addrs.retain(|a| seen.insert(a.clone()));

        crate::addresses::one_circuit_per_relay(addrs, self.dials_quic)
    }

    /// Remember an address the operator supplied for `peer`; see `pinned_addrs`.
    /// Bounded like the routing table: six per peer, oldest out.
    fn pin_address(&mut self, peer: PeerId, addr: Multiaddr) {
        if addr.is_empty() {
            return;
        }
        if self.pinned_addrs.len() >= PINNED_PEERS_CAP && !self.pinned_addrs.contains_key(&peer) {
            if let Some(oldest) = self
                .pinned_addrs
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(p, _)| *p)
            {
                self.pinned_addrs.remove(&oldest);
            }
        }
        let (_, addrs) = self
            .pinned_addrs
            .entry(peer)
            .or_insert_with(|| (Instant::now(), Vec::new()));
        if addrs.contains(&addr) {
            return;
        }
        if addrs.len() >= MAX_ADDRESSES_PER_PEER {
            addrs.remove(0);
        }
        addrs.push(addr);
    }

    /// Our own listen and confirmed-external addresses, snapshotted from the
    /// swarm so they cannot drift out of step with the listener set.
    fn own_addrs(&self) -> OwnAddresses {
        let mut own = OwnAddresses::default();
        for addr in self.swarm.listeners() {
            own.insert(addr.clone());
        }
        for addr in self.swarm.external_addresses() {
            own.insert(addr.clone());
        }
        own
    }

    /// Route a stream request to `peer`, looking its addresses up in the DHT
    /// first when we have none — Go's routed-host semantics (see
    /// [`RoutedRequest`]). With a live connection, dispatch is immediate.
    fn dispatch_routed(&mut self, peer: PeerId, request: RoutedRequest) {
        if peer == *self.swarm.local_peer_id() {
            self.dispatch_local(request);
            return;
        }
        if request.is_application_traffic() {
            self.note_app_use(peer);
        }
        // A live connection always wins: no dial, and no new relay circuit.
        if self.swarm.is_connected(&peer) {
            self.forward_routed(peer, request);
            return;
        }

        let parked = self.pending_routed.entry(peer).or_default();
        // One attempt per burst: requests parked while a dial or lookup is in
        // flight ride along on its outcome.
        let first = parked.is_empty();
        parked.push(request);
        if !first {
            return;
        }

        // In backoff: one dial and one lookup per window (a peer that moved
        // relays must stay findable; re-armed for a peer we have connected
        // to, see `LOOKUP_REARM`), plus a dial whenever an address turns
        // up that this window has not tried. Further requests fail without
        // touching the network, so a retrying caller cannot spend a relay
        // circuit per request.
        let now = Instant::now();
        if let Some(remaining) = self.routed_backoff.remaining(&peer, now) {
            let can_dial = self.routed_dial_allowed(&peer);
            let can_lookup = self.routed_backoff.can_lookup(&peer, now);
            let attempt = self.routed_attempts.entry(peer).or_default();
            attempt.lookup_spent = !can_lookup;
            attempt.learned_retry_spent = true;
            debug!(%peer, secs = remaining.as_secs(), can_dial, can_lookup, "routed request to a peer in dial backoff");
            if can_dial && self.dial_routed(peer) {
                return;
            }
            if can_lookup {
                self.start_routed_lookup(peer);
                return;
            }
            self.dial_stats.routed_suppressed(peer);
            self.fail_routed(
                peer,
                format!(
                    "{peer}: in dial backoff for another {}s after failed dials; this window's dial and DHT lookup are spent (suppressed)",
                    remaining.as_secs()
                ),
            );
            return;
        }

        if !self.dial_routed(peer) {
            self.start_routed_lookup(peer);
        }
    }

    /// A routed request addressed to ourselves: the swarm refuses to dial its
    /// own peer id, but we are trivially connected and our unary handlers are
    /// right here. A raw stream has no loopback transport and is refused.
    fn dispatch_local(&mut self, request: RoutedRequest) {
        let local = *self.swarm.local_peer_id();
        match request {
            RoutedRequest::Connect { reply } => {
                // Nothing is recorded in `connections`: self is deliberately
                // not a peer in `list_peers`, there is no connection to close.
                let _ = reply.send(Ok(local));
            }
            RoutedRequest::Unary { proto, data, reply } => {
                // The same refusal a remote gives during negotiation.
                if !self.unary_handlers.contains_key(&proto) {
                    let _ = reply.send(Err(unary::UnaryError::UnsupportedProtocol(proto)));
                    return;
                }
                let (responder, result) = oneshot::channel();
                self.dispatch_unary(
                    local,
                    unary::InboundRequest {
                        proto: UnaryProtocol::new(proto),
                        data,
                        responder,
                    },
                );
                // Same budget as a remote call: callers rely on the handle
                // to bound every request and carry no timeout of their own.
                let timeout = self.swarm.behaviour().unary.request_timeout();
                tokio::spawn(async move {
                    let outcome = match tokio::time::timeout(timeout, result).await {
                        Ok(Ok(Ok(data))) => Ok(data),
                        Ok(Ok(Err(e))) => Err(unary::UnaryError::Remote(e)),
                        Ok(Err(_)) => Err(unary::UnaryError::Wire(
                            "local handler dropped the call".to_string(),
                        )),
                        Err(_) => Err(unary::UnaryError::Timeout),
                    };
                    let _ = reply.send(outcome);
                });
            }
            RoutedRequest::RawStream { protos, reply } => {
                let _ = reply.send(Err(raw_stream::RawStreamError::Io(format!(
                    "no loopback transport for a stream to self ({})",
                    protos.join(", ")
                ))));
            }
        }
    }

    /// Whether a routed dial to `peer` may go ahead: not in backoff, the
    /// window's dial unused, or a candidate address this window has not tried.
    fn routed_dial_allowed(&mut self, peer: &PeerId) -> bool {
        let now = Instant::now();
        if self.routed_backoff.can_dial(peer, now) {
            return true;
        }
        let tried = self.routed_tried.get(peer).cloned().unwrap_or_default();
        self.dial_candidates(peer)
            .iter()
            .any(|a| !tried.contains(&strip_p2p(a)))
    }

    /// Count our own routed dial's failure against `peer`, remembering what it tried.
    fn record_routed_dial_failure(&mut self, peer: PeerId, error: &DialError) {
        let delay = self.record_routed_failure(
            peer,
            dial_backoff::classify(error),
            Cause::Dial,
            failed_addresses(error),
        );
        if !delay.is_zero() {
            debug!(%peer, secs = delay.as_secs(), "routed dial failed — backing off");
        }
    }

    /// Count a routed failure against `peer`, adding `tried` to its window's
    /// tried addresses. Whatever opens a new window, dial or lookup, starts
    /// that set afresh: what an earlier window tried is old news.
    fn record_routed_failure(
        &mut self,
        peer: PeerId,
        verdict: Verdict,
        cause: Cause,
        tried: Vec<Multiaddr>,
    ) -> Duration {
        let now = Instant::now();
        let window_open = self.routed_backoff.remaining(&peer, now).is_some();
        let delay = self
            .routed_backoff
            .record_failure(peer, verdict, cause, now);
        if delay.is_zero() {
            // A failure that says nothing about the peer (a relay's refusal)
            // still tried these addresses: without this, each request re-dials them.
            if window_open && !tried.is_empty() {
                self.routed_tried.entry(peer).or_default().extend(tried);
            }
            return delay;
        }
        if !window_open {
            self.dial_stats.routed_window_opened();
            // Drop peers no longer in backoff so the map follows `routed_backoff`.
            let backoff = &self.routed_backoff;
            self.routed_tried
                .retain(|p, _| backoff.remaining(p, now).is_some() && *p != peer);
        }
        if !tried.is_empty() {
            self.routed_tried.entry(peer).or_default().extend(tried);
        }
        delay
    }

    /// Dial `peer` for its parked routed requests; `false` means nothing is in
    /// flight and the caller should fall back to a lookup. The address list is
    /// explicit so the behaviours cannot add our own address filed under `peer`.
    fn dial_routed(&mut self, peer: PeerId) -> bool {
        use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};

        // The relay transport needs the destination `/p2p/<peer>` that
        // `dial_candidates` strips, to know which end of the circuit to open.
        let addrs: Vec<Multiaddr> = self
            .dial_candidates(&peer)
            .into_iter()
            .map(|a| a.with(libp2p::multiaddr::Protocol::P2p(peer)))
            .collect();
        debug!(%peer, seeded = addrs.len(), "routed request — dialing");

        let opts = DialOpts::peer_id(peer)
            .addresses(addrs)
            .condition(PeerCondition::DisconnectedAndNotDialing)
            .build();
        let connection_id = opts.connection_id();

        let dial = match self.swarm.dial(opts) {
            Ok(()) => {
                self.routed_backoff
                    .spend(&peer, Cause::Dial, Instant::now());
                RoutedDial::Ours(connection_id)
            }
            Err(DialError::DialPeerConditionFalse(_)) => RoutedDial::Shared,
            Err(e) => {
                debug!(%peer, error = %e, "routed dial could not be started");
                return false;
            }
        };
        self.routed_attempts.entry(peer).or_default().dial = Some(dial);
        true
    }

    /// Dial `peer` once more if addresses were learned since the dial that
    /// just failed with `error`, and this burst has not already done so.
    /// Bounded twice over: once per burst, and only on addresses the failed
    /// dial did not try.
    fn retry_on_learned(&mut self, peer: PeerId, error: &DialError) -> bool {
        let failed = failed_addresses(error);
        let attempt = self.routed_attempts.entry(peer).or_default();
        if attempt.learned_retry_spent || failed.is_empty() {
            return false;
        }
        // Same normalisation as `LearnedAddrs::forget`: a dial reports the
        // fully-qualified address it tried.
        let fresh = self
            .learned_addrs
            .get(&peer)
            .iter()
            .any(|a| !failed.contains(&strip_p2p(a)));
        if !fresh {
            return false;
        }
        attempt.learned_retry_spent = true;
        self.dial_routed(peer)
    }

    /// Whether `connection_id` is the dial `peer`'s parked requests were
    /// waiting on, clearing it when it is.
    fn routed_dial_ended(&mut self, peer: &PeerId, connection_id: ConnectionId) -> bool {
        let Some(attempt) = self.routed_attempts.get_mut(peer) else {
            return false;
        };
        match attempt.dial {
            Some(RoutedDial::Ours(id)) if id != connection_id => false,
            Some(_) => {
                attempt.dial = None;
                true
            }
            None => false,
        }
    }

    /// Drop `peer` from the routing table once every address it holds has failed:
    /// kad never re-dials a tabled peer, so a walk can only re-route one it treats
    /// as new. The entry is stashed in [`RoutedAttempt::evicted`] for `fail_routed`.
    fn forget_exhausted_entry(&mut self, peer: &PeerId, error: &DialError) {
        let failed = failed_addresses(error);
        if failed.is_empty() {
            return;
        }
        let remaining = self.table_addrs(peer);
        if remaining.is_empty() || !remaining.iter().all(|a| failed.contains(&strip_p2p(a))) {
            return;
        }
        debug!(
            %peer,
            tried = failed.len(),
            "every routing-table address for the peer failed — evicting so a lookup can replace it"
        );
        self.swarm.behaviour_mut().kad.remove_peer(peer);
        self.routed_attempts.entry(*peer).or_default().evicted = remaining;
    }

    /// Walk the DHT for `peer`'s addresses on behalf of parked requests.
    fn start_routed_lookup(&mut self, peer: PeerId) {
        self.routed_attempts.entry(peer).or_default().lookup_spent = true;
        self.routed_backoff
            .spend(&peer, Cause::Lookup, Instant::now());
        let query_id = self.swarm.behaviour_mut().kad.get_closest_peers(peer);
        self.pending_kad
            .insert(query_id, PendingKad::RoutedDial { target: peer });
        debug!(%peer, "routed request — running find_peer");
    }

    /// Fail every request parked for `peer`, restoring any evicted table entry.
    fn fail_routed(&mut self, peer: PeerId, text: String) {
        let evicted = self
            .routed_attempts
            .remove(&peer)
            .map(|attempt| attempt.evicted)
            .unwrap_or_default();
        if !evicted.is_empty() {
            debug!(%peer, count = evicted.len(), "lookup found nothing better — restoring the evicted entry");
            for addr in evicted {
                self.swarm.behaviour_mut().kad.add_address(&peer, addr);
            }
        }
        let Some(parked) = self.pending_routed.remove(&peer) else {
            return;
        };
        for request in parked {
            match request {
                RoutedRequest::Unary { reply, .. } => {
                    let _ = reply.send(Err(unary::UnaryError::DialFailure(text.clone())));
                }
                RoutedRequest::RawStream { reply, .. } => {
                    let _ = reply.send(Err(raw_stream::RawStreamError::DialFailure(text.clone())));
                }
                RoutedRequest::Connect { reply } => {
                    let _ = reply.send(Err(P2PError::DialFailed(text.clone())));
                }
            }
        }
    }

    /// Hand a routed request to its behaviour, which owns `reply` from here on.
    fn forward_routed(&mut self, peer: PeerId, request: RoutedRequest) {
        match request {
            RoutedRequest::Unary { proto, data, reply } => {
                self.swarm.behaviour_mut().unary.send_request(
                    peer,
                    UnaryProtocol::new(proto),
                    data,
                    reply,
                );
            }
            RoutedRequest::RawStream { protos, reply } => {
                self.swarm.behaviour_mut().raw_stream.open_stream(
                    peer,
                    parse_protocols(&protos),
                    reply,
                );
            }
            RoutedRequest::Connect { reply } => {
                use libp2p::swarm::dial_opts::DialOpts;
                if self.swarm.is_connected(&peer) {
                    let _ = reply.send(Ok(peer));
                    return;
                }
                let opts = DialOpts::peer_id(peer).build();
                let connection_id = opts.connection_id();
                match self.swarm.dial(opts) {
                    Ok(()) => {
                        self.pending_dials.insert(connection_id, reply);
                    }
                    Err(e) => {
                        let _ = reply.send(Err(dial_error(&e, Some(peer))));
                    }
                }
            }
        }
    }

    /// Flush every request parked for `peer`: forward them when the lookup (or
    /// an incidental connection) produced a way to reach the peer, fail them
    /// with a clear error when it did not.
    fn flush_routed(&mut self, peer: PeerId) {
        if !self.pending_routed.contains_key(&peer) {
            return;
        }

        if self.swarm.is_connected(&peer) {
            self.routed_attempts.remove(&peer);
            let parked = self.pending_routed.remove(&peer).unwrap_or_default();
            for request in parked {
                self.forward_routed(peer, request);
            }
            return;
        }

        // Not connected after the walk: dial once more from whatever it learned
        // (in backoff, only if it learned an address this window has not tried).
        let found_nothing = self.dial_candidates(&peer).is_empty();
        if self.routed_dial_allowed(&peer) && self.dial_routed(peer) {
            return;
        }

        debug!(%peer, "find_peer produced no usable addresses — failing parked requests");
        if found_nothing {
            self.record_routed_failure(peer, Verdict::Failed, Cause::Lookup, Vec::new());
        }
        self.fail_routed(
            peer,
            format!("{peer}: peer not found in DHT (no addresses)"),
        );
    }

    /// Seed one routing-table address for `peer`, holding the per-peer list at
    /// `MAX_ADDRESSES_PER_PEER`.
    ///
    /// Every path that learns an address from a *remote claim* goes through
    /// here. kad applies no bound of its own (see `MAX_ADDRESSES_PER_PEER`), so
    /// without this a peer that reports a fresh address on every identify grows
    /// its entry without limit and every stale entry is redialed forever.
    ///
    /// At the cap the oldest address is evicted to make room. Refusing the new
    /// one instead would be simpler but wrong: a peer that legitimately moves
    /// would be frozen at the six addresses it happened to report first, and
    /// could never become reachable again. Oldest-out keeps the list tracking
    /// where the peer is *now*, which is also the order kad's own
    /// `Addresses::insert` appends in.
    ///
    /// Returns whether the address was seeded.
    fn add_routing_address(&mut self, peer: &PeerId, addr: Multiaddr) -> bool {
        let existing = self.table_addrs(peer);

        // Already known. kad would dedupe this itself, but returning early
        // keeps a repeat identify from counting as churn.
        //
        // Compare with `/p2p/<peer-id>` stripped: kad stores fully-qualified
        // addresses, identify reports bare ones, and treating those as distinct
        // would let the same address occupy several of the six slots.
        let bare = strip_p2p(&addr);
        if existing.iter().any(|a| strip_p2p(a) == bare) {
            return false;
        }

        if existing.len() >= MAX_ADDRESSES_PER_PEER {
            // `remove` refuses to drop the last address, which is what we want:
            // kad keeps a peer in the table with one address rather than
            // flushing it on a transient failure.
            if let Some(oldest) = existing.first() {
                let removed = self
                    .swarm
                    .behaviour_mut()
                    .kad
                    .remove_address(peer, oldest)
                    .is_none();
                trace!(
                    %peer,
                    %oldest,
                    %addr,
                    peer_removed = removed,
                    "routing address cap reached; evicting the oldest"
                );
            }
        }

        self.swarm.behaviour_mut().kad.add_address(peer, addr);
        true
    }

    /// Stop serving `proto`: drop the dispatch channel and stop advertising it.
    /// Returns whether a handler was registered. Idempotent.
    fn unregister_unary(&mut self, proto: &str) -> bool {
        let existed = self.unary_handlers.remove(proto).is_some();
        self.swarm
            .behaviour_mut()
            .unary
            .unregister_protocol(&UnaryProtocol::new(proto));
        if existed {
            debug!(%proto, "unary handler removed");
        }
        existed
    }

    /// Stop accepting raw streams on `proto`: drop the accept channel and stop
    /// advertising it. Returns whether a handler was registered. Idempotent.
    fn unregister_stream(&mut self, proto: &str) -> bool {
        let existed = self.stream_handlers.remove(proto).is_some();
        if existed {
            self.swarm
                .behaviour_mut()
                .raw_stream
                .unregister_protocol(&UnaryProtocol::new(proto));
            debug!(%proto, "raw stream handler removed");
        }
        existed
    }

    /// Route one inbound raw stream to its handler.
    ///
    /// Dispatch is by **negotiated** protocol. A stream with no handler is
    /// dropped, which resets it — the same signal Go sends (`s.Reset()` in
    /// `handleStream` when the protocol is not in its handler map). That is the
    /// rare path: an unregistered protocol is refused during negotiation, so
    /// this only fires if the handler went away between negotiation and
    /// dispatch.
    fn dispatch_stream(&mut self, inbound: raw_stream::InboundStream) {
        let proto = inbound.proto.as_ref().to_string();

        let Some(sender) = self.stream_handlers.get(&proto) else {
            debug!(%proto, "inbound raw stream with no handler; resetting");
            return;
        };

        if let Err(e) = sender.send(inbound) {
            warn!(%proto, "raw stream handler is gone; deregistering the protocol");
            self.unregister_stream(&proto);
            // `e.0` is the stream; dropping it resets, which is what the remote
            // needs to see rather than a stream that is open but never read.
            drop(e.0);
        }
    }

    /// Route one inbound unary call to its handler.
    ///
    /// Dispatch is keyed on the **negotiated** protocol, never the frame's
    /// `proto` field. Three outcomes, none of which may block:
    ///
    /// - handler present and its task alive → hand the call over; the task owns
    ///   the responder from here,
    /// - handler present but its receiver dropped (the task died) → deregister
    ///   the protocol so subsequent calls get a clean refusal instead of a
    ///   silent black hole, and fail this call,
    /// - nothing registered → fail immediately. This is the rare path: the
    ///   protocol was deregistered between negotiation and decode, since
    ///   unregistered protocols are refused during negotiation.
    fn dispatch_unary(&mut self, peer: PeerId, request: unary::InboundRequest) {
        let unary::InboundRequest {
            proto,
            data,
            responder,
        } = request;
        let proto = proto.as_ref().to_string();

        let Some(sender) = self.unary_handlers.get(&proto) else {
            let _ = responder.send(Err(format!("no handler for {proto}")));
            return;
        };

        let call = InboundUnaryCall {
            peer,
            data,
            responder,
        };
        if let Err(e) = sender.send(call) {
            warn!(%proto, "unary handler task is gone; deregistering the protocol");
            self.unregister_unary(&proto);
            let _ = e.0.responder.send(Err(format!("no handler for {proto}")));
        }
    }

    /// Resolve every parked request with `error`. Called on shutdown so no
    /// caller is left awaiting a reply that will never come.
    fn fail_all_pending(&mut self, error: P2PError) {
        for (_, reply) in self.pending_dials.drain() {
            let _ = reply.send(Err(error.clone()));
        }
        for (_, pending) in self.pending_kad.drain() {
            if let PendingKad::FindPeer { reply, .. } = pending {
                let _ = reply.send(Err(error.clone()));
            }
        }
        self.routed_attempts.clear();
        for (_, parked) in self.pending_routed.drain() {
            for request in parked {
                match request {
                    RoutedRequest::Unary { reply, .. } => {
                        let _ = reply.send(Err(unary::UnaryError::DialFailure(error.to_string())));
                    }
                    RoutedRequest::RawStream { reply, .. } => {
                        let _ = reply.send(Err(raw_stream::RawStreamError::DialFailure(
                            error.to_string(),
                        )));
                    }
                    RoutedRequest::Connect { reply } => {
                        let _ = reply.send(Err(error.clone()));
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Swarm events
    // ------------------------------------------------------------------

    fn handle_swarm_event(&mut self, event: SwarmEvent<KwaaiBehaviourEvent>) {
        match event {
            SwarmEvent::NewListenAddr {
                listener_id,
                address,
            } => {
                info!(%address, "listening on new address");
                // A circuit address on a listener we opened means the relay
                // accepted our reservation. relay-client confirms the address
                // as external itself, so there is nothing to add here.
                if self.relays.on_new_listen_addr(listener_id, &address) {
                    // `using_relay` just became true.
                    self.publish_announce_state();
                }
            }

            SwarmEvent::ListenerClosed {
                listener_id,
                reason,
                ..
            } => {
                // The authoritative signal that a reservation is gone.
                // `relay::client::Event` has no failure variant: a refusal or
                // timeout arrives here as Err, and a relay whose connection
                // died arrives as Ok.
                let reason_str;
                let reason = match &reason {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        reason_str = e.to_string();
                        Err(reason_str.as_str())
                    }
                };
                let (actions, lost) =
                    self.relays
                        .on_listener_closed(listener_id, reason, Instant::now());
                self.apply_relay_actions(actions);
                if lost {
                    // A confirmed reservation went away, so `using_relay` may
                    // have dropped. An unconfirmed one never reached the
                    // announce state in the first place.
                    self.publish_announce_state();
                }
            }

            SwarmEvent::ListenerError { listener_id, error } => {
                debug!(?listener_id, error = %error, "listener error");
            }

            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                ..
            } => {
                if self.routed_backoff.on_connected(peer_id, Instant::now()) {
                    self.dial_stats.routed_window_cleared();
                }
                self.routed_tried.remove(&peer_id);
                // `via` is the local end of an inbound connection. For a
                // relayed one that is our circuit listener, which names the
                // relay's address and peer id — the only place that appears.
                // `send_back_addr` alone is a bare `/p2p/<peer>`: it says who
                // reached us and nothing at all about how.
                let (addr, direction, via) = match &endpoint {
                    ConnectedPoint::Dialer { address, .. } => {
                        (address.clone(), Direction::Outbound, None)
                    }
                    ConnectedPoint::Listener {
                        send_back_addr,
                        local_addr,
                    } => (
                        send_back_addr.clone(),
                        Direction::Inbound,
                        // Only when it tells us something the address does not:
                        // a plain TCP listener is just our own bind address.
                        is_circuit(local_addr).then(|| local_addr.clone()),
                    ),
                };
                debug!(peer = %peer_id, %addr, direction = direction.as_str(), "connection established");

                // The probe was answered one layer down, inside `on_swarm_event`,
                // so this connection is already spent — see `take_autonat_dialback`.
                if self.take_autonat_dialback(&endpoint) && self.connections.contains_key(&peer_id)
                {
                    // Seed kad before closing: this is the one address our own
                    // dial has proved. It is still a remote claim — AutoNAT
                    // swaps in the observed IP, the peer chose the port — so it
                    // takes the same gates as an identify listen address.
                    let stripped = strip_dest_p2p(&addr);
                    if self.speaks_kad(&peer_id) && self.policy.announceable(&stripped) {
                        self.add_routing_address(&peer_id, stripped);
                    }
                    debug!(peer = %peer_id, ?connection_id, "closing autonat dial-back");
                    self.swarm.close_connection(connection_id);
                    return;
                }

                if self.last_connected.len() >= LAST_CONNECTED_CAP
                    && !self.last_connected.contains_key(&peer_id)
                {
                    if let Some(oldest) = self
                        .last_connected
                        .iter()
                        .min_by_key(|(_, at)| **at)
                        .map(|(p, _)| *p)
                    {
                        self.last_connected.remove(&oldest);
                    }
                }
                self.last_connected.insert(peer_id, Instant::now());

                let relayed = match &endpoint {
                    ConnectedPoint::Dialer { address, .. } => is_relayed(None, address),
                    ConnectedPoint::Listener {
                        local_addr,
                        send_back_addr,
                    } => is_relayed(Some(local_addr), send_back_addr),
                };
                let app_used = self
                    .swarm
                    .behaviour()
                    .keep_alive
                    .is_leased(&peer_id)
                    .then(Instant::now);
                let conns = self.connections.entry(peer_id).or_default();
                // A circuit opened after a direct path was confirmed is redundant.
                let retiring = relayed && conns.values().any(|c| c.confirmed);
                conns.insert(
                    connection_id,
                    Connection {
                        addr,
                        direction,
                        via,
                        // Set later if dcutr reports success for this id;
                        // the upgrade always follows establishment.
                        dcutr: false,
                        relayed,
                        confirmed: false,
                        retiring,
                        quiet_since: None,
                        app_used,
                    },
                );

                if let Some(reply) = self.pending_dials.remove(&connection_id) {
                    let _ = reply.send(Ok(peer_id));
                }
                self.lan_dials.remove(&connection_id);
                // A connection beat a pending routed lookup (the peer dialed
                // us, or another dial landed): flush now rather than making
                // the parked requests wait out the DHT walk. The lookup's
                // completion then finds nothing parked and is a no-op.
                if let Some(attempt) = self.routed_attempts.get_mut(&peer_id) {
                    attempt.dial = None;
                }
                if self.pending_routed.contains_key(&peer_id) {
                    self.flush_routed(peer_id);
                }
                // Note: a relay reservation is *not* requested here. It waits
                // for identify — see `RelayManager::on_relay_ready`.
            }

            SwarmEvent::ConnectionClosed {
                peer_id,
                connection_id,
                cause,
                ..
            } => {
                debug!(peer = %peer_id, ?cause, "connection closed");
                self.routed_backoff.on_closed(&peer_id);
                let last = match self.connections.entry(peer_id) {
                    Entry::Occupied(mut entry) => {
                        entry.get_mut().remove(&connection_id);
                        let empty = entry.get().is_empty();
                        if empty {
                            entry.remove();
                        }
                        empty
                    }
                    Entry::Vacant(_) => true,
                };
                if last {
                    // The capability list describes a peer we can act on; a
                    // disconnected peer's is stale by definition.
                    self.peer_protocols.remove(&peer_id);
                    self.relay_reservations.forget(&peer_id);
                    self.drop_own_circuits(peer_id);
                    // Latency and build version are properties of a live
                    // connection too. Keeping them would let a reconnected peer
                    // briefly report the *previous* session's RTT.
                    self.peer_rtt.remove(&peer_id);
                    self.peer_agent.remove(&peer_id);
                    // Same for its opinion about where it saw us. Without this
                    // the map only ever grows, and the identify-consensus
                    // fallback would keep counting observers that left —
                    // latching an address from before a network move and never
                    // letting go of it.
                    self.observed_addrs.retain(|_, observers| {
                        observers.remove(&peer_id);
                        !observers.is_empty()
                    });
                }
            }

            SwarmEvent::OutgoingConnectionError {
                connection_id,
                peer_id,
                error,
            } => {
                self.dial_stats.dial_failed(&error);
                let lan_dial = self.lan_dials.remove(&connection_id);
                // Must remove the pending entry here or `connect_peer` hangs.
                if let Some(reply) = self.pending_dials.remove(&connection_id) {
                    let _ = reply.send(Err(dial_error(&error, peer_id)));
                } else {
                    debug!(?peer_id, error = %error, "outgoing connection error");
                }

                // `WrongPeerId` is *proof* this address does not belong to the
                // peer we filed it under — somebody else answered at it. Evict
                // it, or kad hands the same wrong address back on every
                // subsequent dial and the peer stays unreachable for as long as
                // the entry lives.
                //
                // Why eviction has to be evidence-based rather than a filter:
                // kad learns addresses we never see (`Behaviour::discovered`
                // inserts what remote peers report during a query walk, verbatim
                // and inside libp2p), and a dial *by PeerId* — which is how
                // every routed unary and stream request reaches the swarm —
                // asks the behaviours for addresses directly, so it never passes
                // through `known_addresses`' filter. But we cannot pre-emptively
                // drop everything that fails `is_announceable`: that answers
                // "worth telling the world about", not "dialable by me", and
                // loopback and LAN addresses are exactly how two nodes on one
                // machine or one subnet reach each other. Only a failed dial
                // distinguishes the two, so only a failed dial evicts.
                //
                // Observed on 2026-08-10: `/ip4/127.0.0.1/tcp/8080` filed under
                // metro-win's peer id resolved to a *different local node*, so
                // every call to metro-win hit it, failed, and never tried the
                // circuit address that would have worked. Reachability flapped
                // 100%/0% as the entry aged in and out of the table.
                if let (Some(peer), libp2p::swarm::DialError::WrongPeerId { obtained, address }) =
                    (peer_id, &error)
                {
                    warn!(
                        %peer, addr = %address, %obtained,
                        "address answered with a different peer id; evicting from the routing table"
                    );
                    let addr = address.clone();
                    self.swarm.behaviour_mut().kad.remove_address(&peer, &addr);
                }

                // Same evidence, applied to the learned map: an address that
                // failed to connect is stale, and a peer whose reservation
                // rotated would otherwise be dialed at the relay it left until
                // it republishes. Unconditional rather than routed-only —
                // every dial is evidence about the address it used.
                if let Some(peer) = peer_id {
                    let failed = failed_addresses(&error);
                    if lan_dial {
                        self.on_lan_dial_failed(peer, connection_id, &error, &failed);
                    }
                    if !failed.is_empty() {
                        self.lan_peers.forget(&peer, &failed);
                        let dropped = self.learned_addrs.forget(&peer, &failed);
                        if dropped > 0 {
                            debug!(%peer, dropped, "dropping learned addresses that failed to dial");
                        }
                    }
                }

                // A routed dial's first failure buys one DHT walk. Must follow the
                // WrongPeerId eviction above so that address is never stashed and restored.
                if let Some(peer) = peer_id.filter(|_| !lan_dial) {
                    // Only our own routed dial tried every address we know for the
                    // peer, so only its failure is evidence about the peer itself.
                    let ours = self.routed_attempts.get(&peer).is_some_and(|attempt| {
                        matches!(attempt.dial, Some(RoutedDial::Ours(id)) if id == connection_id)
                    });
                    if ours {
                        self.record_routed_dial_failure(peer, &error);
                    }
                    if self.routed_dial_ended(&peer, connection_id)
                        && self.pending_routed.contains_key(&peer)
                    {
                        let spent = self
                            .routed_attempts
                            .get(&peer)
                            .is_some_and(|attempt| attempt.lookup_spent);
                        if spent {
                            // A request parked mid-dial may have brought addresses this
                            // dial never tried; spend one more dial on those before
                            // failing the burst with an error that predates them.
                            if self.retry_on_learned(peer, &error) {
                                debug!(%peer, "routed dial failed — retrying on addresses learned since");
                            } else {
                                self.fail_routed(peer, dial_error(&error, Some(peer)).to_string());
                            }
                        } else {
                            debug!(%peer, error = %error, "routed dial failed — falling back to a DHT lookup");
                            self.forget_exhausted_entry(&peer, &error);
                            self.start_routed_lookup(peer);
                        }
                    }
                }

                // A relay we cannot reach will never give us a reservation.
                if let Some(peer) = peer_id.filter(|_| !lan_dial) {
                    let actions = self.relays.on_relay_dial_failed(peer, Instant::now());
                    self.apply_relay_actions(actions);
                }
            }

            SwarmEvent::IncomingConnectionError {
                send_back_addr,
                error,
                ..
            } => {
                debug!(%send_back_addr, error = %error, "incoming connection error");
            }

            SwarmEvent::Behaviour(event) => self.handle_behaviour_event(event),

            // The candidate feed *is* DCUtR's punch-target list: `dcutr` builds
            // its address candidates from this event and nothing else — notably
            // not from `ExternalAddrConfirmed`, so what the reachability machine
            // confirms never reaches it. Logged because a punch aimed at the
            // wrong port is otherwise invisible: on a NATed node these should
            // carry the port the NAT mapped, which is only true while dials
            // leave from our listen port.
            SwarmEvent::NewExternalAddrCandidate { address } => {
                info!(%address, "external address candidate (DCUtR punch target)");
            }

            other => trace!(?other, "unhandled swarm event"),
        }
    }

    fn handle_behaviour_event(&mut self, event: KwaaiBehaviourEvent) {
        match event {
            KwaaiBehaviourEvent::Identify(event) => self.handle_identify_event(event),
            KwaaiBehaviourEvent::Kad(event) => self.handle_kad_event(event),
            KwaaiBehaviourEvent::Ping(ping::Event {
                peer,
                connection,
                result,
            }) => match result {
                Ok(rtt) => {
                    self.confirm_direct(peer, connection);
                    trace!(peer = %peer, ?rtt, "ping");
                    // Last-write-wins: the peer table reports current latency,
                    // not a smoothed average. A failed ping deliberately leaves
                    // the previous value rather than clearing it — one lost
                    // probe is not evidence the peer is gone, and libp2p will
                    // close the connection (clearing this) if it really is.
                    self.peer_rtt.insert(peer, rtt);
                }
                Err(e) => debug!(peer = %peer, error = %e, "ping failed"),
            },
            KwaaiBehaviourEvent::Unary(unary::Event::InboundRequest { peer, request }) => {
                if is_application_proto(request.proto.as_ref()) {
                    self.note_app_use(peer);
                }
                self.dispatch_unary(peer, request)
            }
            KwaaiBehaviourEvent::RawStream(raw_stream::Event::InboundStream(inbound)) => {
                self.note_app_use(inbound.peer);
                self.dispatch_stream(inbound)
            }
            KwaaiBehaviourEvent::KeepAlive(never) => match never {},

            // ---- NAT traversal -------------------------------------
            KwaaiBehaviourEvent::Autonat(event) => self.handle_autonat_event(event),

            KwaaiBehaviourEvent::RelayClient(event) => match event {
                relay::client::Event::ReservationReqAccepted {
                    relay_peer_id,
                    renewal,
                    ..
                } => info!(relay = %relay_peer_id, renewal, "relay reservation accepted"),
                relay::client::Event::OutboundCircuitEstablished { relay_peer_id, .. } => {
                    debug!(relay = %relay_peer_id, "outbound circuit established")
                }
                relay::client::Event::InboundCircuitEstablished { src_peer_id, .. } => {
                    debug!(peer = %src_peer_id, "inbound circuit established")
                }
            },

            KwaaiBehaviourEvent::RelayServer(event) => match event {
                relay::Event::ReservationReqAccepted {
                    src_peer_id,
                    renewed,
                } => {
                    self.relay_reservations.granted(src_peer_id, renewed);
                    self.relay_stats.reservation_accepted(renewed);
                    trace!(peer = %src_peer_id, renewed, "relay reservation granted");
                }
                // Both are per connection: the peer may still hold one on
                // another, and only the count knows the difference.
                relay::Event::ReservationClosed { src_peer_id }
                | relay::Event::ReservationTimedOut { src_peer_id } => {
                    self.relay_stats.reservation_ended();
                    let still_held = self.relay_reservations.released(&src_peer_id);
                    if !still_held {
                        self.drop_own_circuits(src_peer_id);
                    }
                    trace!(peer = %src_peer_id, still_held, "relay reservation ended");
                }
                relay::Event::ReservationReqDenied {
                    src_peer_id,
                    status,
                } => {
                    let src_ip = self.peer_ip(&src_peer_id);
                    self.relay_stats
                        .reservation_denied(&status, src_peer_id, src_ip);
                    debug!(peer = %src_peer_id, ?status, "relay reservation denied");
                }
                relay::Event::CircuitReqAccepted {
                    src_peer_id,
                    dst_peer_id,
                } => {
                    self.relay_stats.circuit_accepted();
                    trace!(src = %src_peer_id, dst = %dst_peer_id, "relay circuit opened");
                }
                relay::Event::CircuitReqDenied {
                    src_peer_id,
                    dst_peer_id,
                    status,
                } => {
                    let src_ip = self.peer_ip(&src_peer_id);
                    self.relay_stats
                        .circuit_denied(&status, src_peer_id, src_ip);
                    debug!(src = %src_peer_id, dst = %dst_peer_id, ?status, "relay circuit denied");
                }
                relay::Event::CircuitClosed {
                    src_peer_id,
                    dst_peer_id,
                    ..
                } => {
                    self.relay_stats.circuit_closed();
                    trace!(src = %src_peer_id, dst = %dst_peer_id, "relay circuit closed");
                }
                other => trace!(?other, "relay hop server event"),
            },

            KwaaiBehaviourEvent::Dcutr(dcutr::Event {
                remote_peer_id,
                result,
            }) => match result {
                // A success here means the relayed connection was replaced by a
                // direct one — the whole point of holding the circuit.
                Ok(connection_id) => {
                    info!(peer = %remote_peer_id, ?connection_id, "dcutr hole punch succeeded");
                    self.dial_stats.punch(true);
                    // Mark the specific connection, not the peer: a peer can
                    // hold both an upgraded connection and a plain one, and
                    // only the former was earned by DCUtR.
                    if let Some(conns) = self.connections.get_mut(&remote_peer_id) {
                        if let Some(conn) = conns.get_mut(&connection_id) {
                            conn.dcutr = true;
                        }
                    }

                    // The relayed path is retired once this connection is
                    // confirmed; see `confirm_direct`.
                }
                Err(e) => {
                    self.dial_stats.punch(false);
                    if self.dial_stats.first_punch_failure(remote_peer_id) {
                        info!(peer = %remote_peer_id, error = %e, "dcutr hole punch failed");
                    } else {
                        debug!(peer = %remote_peer_id, error = %e, "dcutr hole punch failed");
                    }
                }
            },

            KwaaiBehaviourEvent::Upnp(event) => self.handle_upnp_event(event),
            KwaaiBehaviourEvent::Mdns(event) => self.handle_mdns_event(event),
        }
    }

    /// The peer answered on `connection`. If it is direct, every relayed
    /// connection to the peer is now redundant: mark them for retirement.
    fn confirm_direct(&mut self, peer: PeerId, connection: ConnectionId) {
        let Some(conns) = self.connections.get_mut(&peer) else {
            return;
        };
        match conns.get_mut(&connection) {
            Some(c) if !c.relayed && !c.confirmed => c.confirmed = true,
            _ => return,
        }
        let mut any = false;
        for c in conns.values_mut().filter(|c| c.relayed) {
            c.retiring = true;
            any = true;
        }
        if any {
            self.retire_relayed();
        }
    }

    /// Close every retiring relayed connection that has carried no request or
    /// stream for [`RETIRE_QUIET`], freeing its slot on the relay.
    fn retire_relayed(&mut self) {
        let now = Instant::now();
        let behaviour = self.swarm.behaviour();
        let mut idle = Vec::new();
        for (peer, conns) in &mut self.connections {
            // The direct path that justified retiring may have died since.
            if !conns.values().any(|c| c.confirmed) {
                for c in conns.values_mut() {
                    c.retiring = false;
                    c.quiet_since = None;
                }
                continue;
            }
            for (id, c) in conns.iter_mut().filter(|(_, c)| c.retiring) {
                if behaviour.unary.busy(*id) || behaviour.raw_stream.busy(*id) {
                    c.quiet_since = None;
                } else if c.quiet_since.get_or_insert(now).elapsed().ge(&RETIRE_QUIET) {
                    c.retiring = false;
                    idle.push((*peer, *id));
                }
            }
        }
        for (peer, id) in idle {
            if self.swarm.close_connection(id) {
                self.relayed_released += 1;
                debug!(%peer, ?id, "closing the relayed path a direct connection replaced");
            }
        }
    }

    /// Application traffic involves `peer`: lease its direct connections and
    /// restart the short hold on its relayed ones.
    fn note_app_use(&mut self, peer: PeerId) {
        self.swarm.behaviour_mut().keep_alive.lease(peer);
        let now = Instant::now();
        for c in self
            .connections
            .get_mut(&peer)
            .into_iter()
            .flat_map(|m| m.values_mut())
        {
            c.app_used = Some(now);
        }
    }

    /// Close relayed connections that carried application traffic but have had
    /// none, and nothing in flight, for `relayed_peer_keep_alive`.
    fn idle_out_relayed(&mut self) {
        if self.relayed_keep_alive.is_zero() {
            return;
        }
        let now = Instant::now();
        let behaviour = self.swarm.behaviour();
        let mut idle = Vec::new();
        for (peer, conns) in &mut self.connections {
            for (id, c) in conns.iter_mut().filter(|(_, c)| c.relayed) {
                let Some(used) = c.app_used.as_mut() else {
                    continue;
                };
                if behaviour.unary.busy(*id) || behaviour.raw_stream.busy(*id) {
                    *used = now;
                } else if used.elapsed() >= self.relayed_keep_alive {
                    c.app_used = None;
                    idle.push((*peer, *id));
                }
            }
        }
        for (peer, id) in idle {
            if self.swarm.close_connection(id) {
                self.relayed_idled += 1;
                debug!(%peer, ?id, "closing a relayed connection with no application traffic");
            }
        }
    }

    fn hole_punch_stats(&self) -> HolePunchStats {
        let punch = self.swarm.behaviour().dcutr.stats();
        HolePunchStats {
            attempted: punch.attempted,
            succeeded: punch.succeeded,
            failed: punch.failed,
            relayed_connections: self
                .connections
                .values()
                .flat_map(|m| m.values())
                .filter(|c| c.relayed)
                .count(),
            relayed_released: self.relayed_released,
            relayed_idled: self.relayed_idled,
        }
    }

    /// Apply what the reachability machine asked for.
    ///
    /// This is the *only* place external addresses are added or removed, which
    /// is what keeps the swarm's address set and the machine's verdict from
    /// drifting apart. AutoNAT 0.12 never emits `ExternalAddrConfirmed` itself,
    /// so without this a `Public` verdict would be a log line and nothing more:
    /// identify would keep advertising nothing and kad would stay in client
    /// mode.
    fn apply_reachability_effects(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::ConfirmExternal(addr) => {
                    info!(%addr, "confirming external address");
                    self.swarm.add_external_address(addr);
                }
                Effect::RetractExternal(addr) => {
                    info!(%addr, "retracting external address");
                    self.swarm.remove_external_address(&addr);
                }
            }
        }
    }

    /// Recompute the announce state and publish it if anything a consumer acts
    /// on changed.
    ///
    /// The equality gate is the whole point. Direct addresses churn constantly
    /// — identify pushes, a re-NAT — and none of that belongs in the DHT
    /// record. What does is the *circuit* set (see [`AnnounceState`]): the
    /// record publishes those addresses, so a reservation moving between
    /// relays has to wake the announce loop or the record names a relay the
    /// node has left.
    fn publish_announce_state(&mut self) {
        let current = self.reachability.current().clone();
        let circuits = self.relays.confirmed_addrs();
        self.announce_tx.send_if_modified(|state| {
            let next = AnnounceState::derive(&current, &circuits, state.epoch);
            if !next.differs(state) {
                return false;
            }
            *state = AnnounceState {
                epoch: state.epoch + 1,
                ..next
            };
            info!(
                reachability = ?state.reachability,
                using_relay = state.using_relay,
                announceable = state.announceable,
                epoch = state.epoch,
                "announce state changed"
            );
            true
        });
    }

    /// One INFO line each for dial outcomes and, when serving as a relay, relay
    /// activity; logged even when idle, so silence means the node is not running.
    fn log_summaries(&mut self) {
        let window_secs = self.summary_window.roll(Instant::now()).as_secs();
        let skips = self.swarm.behaviour_mut().kad.take_skipped();
        self.dial_stats.walk_skips(skips);
        info!(window_secs, summary = %self.dial_stats.take(), "network summary");
        if self.swarm.behaviour().relay_server.is_enabled() {
            let relay = self.relay_stats.take(self.relay_reservations.held.len());
            info!(window_secs, summary = %relay.info, "relay server summary");
            if let Some(ips) = relay.ips {
                debug!(window_secs, sources = %ips, "relay server denied sources");
            }
        }
    }

    /// The IP a connected peer reaches us from, if any connection carries one.
    fn peer_ip(&self, peer: &PeerId) -> Option<std::net::IpAddr> {
        let conns = self.connections.get(peer)?.values();
        conns.filter(|c| !c.relayed).find_map(|c| {
            c.addr.iter().find_map(|p| match p {
                libp2p::multiaddr::Protocol::Ip4(a) => Some(a.into()),
                libp2p::multiaddr::Protocol::Ip6(a) => Some(a.into()),
                _ => None,
            })
        })
    }

    /// Turn relay-seeking on or off to match the current reachability verdict.
    ///
    /// Private wants circuits; Public does not (holding one costs a relay real
    /// resources and routes peers to us the slow way). Unknown deliberately
    /// leaves the manager as it is: during the grace period we do not yet know
    /// enough to start, and a `force_private` node was switched on at startup
    /// and must not be switched off by a transient Unknown.
    fn sync_relay_enablement(&mut self) {
        let actions = match self.reachability.current() {
            Reachability::Private => self.relays.set_enabled(true, Instant::now()),
            Reachability::Public { .. } => self.relays.set_enabled(false, Instant::now()),
            Reachability::Unknown => {
                self.publish_announce_state();
                return;
            }
        };
        self.apply_relay_actions(actions);
        // Reachability moved, and dropping reservations may have moved
        // `using_relay` with it.
        self.publish_announce_state();
    }

    /// Carry out what the relay manager asked for.
    fn apply_relay_actions(&mut self, actions: Vec<RelayAction>) {
        for action in actions {
            match action {
                RelayAction::Dial { relay, relay_addr } => {
                    // Connected *and* identified — the reservation can be
                    // negotiated right now. Having the connection is not
                    // enough: until identify lands, hop is not in the
                    // connection's supported protocol set.
                    if self.connections.contains_key(&relay)
                        && self.peer_protocols.contains_key(&relay)
                    {
                        let next = self.relays.on_relay_ready(relay, Instant::now());
                        self.apply_relay_actions(next);
                        continue;
                    }
                    let dialable = relay_addr.with(libp2p::multiaddr::Protocol::P2p(relay));
                    // AlreadyConnected is not a dial failure and must not back
                    // the candidate off: the connection this dial wanted
                    // exists. The guard above usually catches that first, but
                    // it also requires identify to have landed, so this arm is
                    // reachable in the window between the two.
                    if let Err(e) = self.dial(dialable) {
                        if matches!(e, P2PError::AlreadyConnected) {
                            continue;
                        }
                        debug!(%relay, error = %e, "dialing a relay candidate");
                        let next = self.relays.on_relay_dial_failed(relay, Instant::now());
                        self.apply_relay_actions(next);
                    }
                }

                RelayAction::Listen {
                    relay,
                    circuit_addr,
                } => {
                    match self.swarm.listen_on(circuit_addr.clone()) {
                        Ok(id) => {
                            debug!(%relay, %circuit_addr, ?id, "circuit listener opened");
                            self.relays.note_listener(id, relay, Instant::now());
                        }
                        Err(e) => {
                            // No ListenerId exists, so there is no slot to
                            // close — the manager has to be told separately or
                            // this relay would never be marked failed.
                            warn!(%relay, %circuit_addr, error = ?e, "circuit listen failed");
                            let actions = self.relays.note_listen_failed(relay, Instant::now());
                            self.apply_relay_actions(actions);
                        }
                    }
                }
                RelayAction::StopListening(id) => {
                    debug!(?id, "closing a circuit listener");
                    self.swarm.remove_listener(id);
                }
            }
        }
    }

    /// Whether this connection is the one AutoNAT's server side opened purely
    /// to dial a probing peer back, and is therefore ours to close. Consumes
    /// the pending entry.
    ///
    /// A reachability probe is only meaningful if a *fresh* dial reaches the
    /// peer, so AutoNAT dials with `PeerCondition::Always` and
    /// `allocate_new_port()`, bypassing both the connection we already hold and
    /// the port policy. It then never closes the result: `on_outbound_connection`
    /// answers the probe over the *requester's* connection and drops the
    /// dial-back for the idle timeout to reap. Ours never reaps it — identify's
    /// 5-minute interval opens a stream on every connection at half the
    /// 10-minute `idle_connection_timeout` — so each probe leaves a duplicate
    /// connection behind for good, one per probing peer per refresh.
    ///
    /// `PortUse::New` is the discriminator: nothing else here allocates a new
    /// port, DCUtR included. Narrowed to an address a probe actually named, so
    /// a future behaviour reaching for the same port policy is not caught by it.
    fn take_autonat_dialback(&mut self, endpoint: &ConnectedPoint) -> bool {
        let ConnectedPoint::Dialer {
            address,
            port_use: PortUse::New,
            ..
        } = endpoint
        else {
            return false;
        };
        self.autonat_dialbacks.take(address, Instant::now())
    }

    /// Whether `peer` advertised one of our kad protocol names over identify.
    /// No identify yet reads as no: a routing entry is only ever created for a
    /// peer known to speak kad.
    fn speaks_kad(&self, peer: &PeerId) -> bool {
        let names = self.swarm.behaviour().kad.protocol_names();
        self.peer_protocols.get(peer).is_some_and(|protocols| {
            protocols
                .iter()
                .any(|p| names.iter().any(|name| name.as_ref() == p))
        })
    }

    /// AutoNAT status and probe outcomes.
    fn handle_autonat_event(&mut self, event: autonat::Event) {
        match event {
            autonat::Event::StatusChanged { old, new } => {
                info!(?old, ?new, "autonat reachability status changed");
                let effects = match new {
                    autonat::NatStatus::Public(addr) => self.reachability.on_autonat_public(addr),
                    autonat::NatStatus::Private => self.reachability.on_autonat_private(),
                    // Unknown is not a verdict — it is autonat saying it has
                    // stopped being sure. Whatever we last concluded stands
                    // until something positive replaces it.
                    autonat::NatStatus::Unknown => Vec::new(),
                };
                self.apply_reachability_effects(effects);
                self.sync_relay_enablement();
            }
            autonat::Event::OutboundProbe(probe) => {
                trace!(?probe, "autonat outbound probe");
            }
            autonat::Event::InboundProbe(probe) => {
                trace!(?probe, "autonat inbound probe");
                // Remembered only so the dial it is about to queue can be
                // recognised when it connects. Not cleared on `Response` or
                // `Error`: the probe times out at 30 s while its dial may still
                // be walking, and a dial-back that lands late is no less a
                // duplicate.
                if let autonat::InboundProbeEvent::Request { addresses, .. } = &probe {
                    self.autonat_dialbacks
                        .note_request(addresses, Instant::now());
                }
            }
        }
    }

    /// UPnP port-mapping outcomes.
    ///
    /// Every failure arm is informational, never an error: a node with no IGD
    /// gateway, or one behind a gateway that refuses to map, is the *expected*
    /// case on most networks and is exactly what relay reservations are for.
    fn handle_upnp_event(&mut self, event: upnp::Event) {
        match event {
            upnp::Event::NewExternalAddr(addr) => {
                info!(%addr, "upnp mapped an external address");
                let effects = self.reachability.on_upnp_external(addr);
                self.apply_reachability_effects(effects);
                self.sync_relay_enablement();
            }
            upnp::Event::ExpiredExternalAddr(addr) => {
                info!(%addr, "upnp mapping expired");
                let effects = self.reachability.on_upnp_expired(&addr);
                self.apply_reachability_effects(effects);
                self.sync_relay_enablement();
            }
            upnp::Event::GatewayNotFound => {
                debug!("no upnp gateway found; relying on autonat and relays");
            }
            upnp::Event::NonRoutableGateway => {
                debug!("upnp gateway is not on a routable network; ignoring it");
            }
        }
    }

    /// Keep `listen_addrs` as LAN dial candidates for `peer` when the connection
    /// identify arrived on, one we dialed, shows that it shares our router.
    fn note_lan_addrs(
        &mut self,
        peer: PeerId,
        connection_id: ConnectionId,
        listen_addrs: &[Multiaddr],
    ) {
        let Some(conn) = self
            .connections
            .get(&peer)
            .and_then(|c| c.get(&connection_id))
        else {
            return;
        };
        if conn.via.is_some() || conn.direction != Direction::Outbound {
            return;
        }
        let remote = conn.addr.clone();
        self.subnets.refresh(Instant::now());
        let ours = self.our_public_ips(&peer);
        let Some(evidence) = lan::same_nat(&remote, &ours, &self.subnets, &self.policy) else {
            return;
        };
        let admitted: Vec<Multiaddr> = listen_addrs
            .iter()
            .filter(|a| lan::admit(a, evidence, &self.subnets, &self.policy))
            .cloned()
            .collect();
        let added = self.lan_peers.insert(peer, admitted);
        if added > 0 {
            debug!(%peer, ?evidence, added, "peer shares our router; keeping its LAN addresses");
            self.scrub_lan_from_table(peer);
        }
    }

    /// Take a LAN peer's private addresses back out of kad, which tables whatever
    /// an outbound connection used and serves it in FIND_NODE.
    fn scrub_lan_from_table(&mut self, peer: PeerId) {
        if !self.lan_peers.contains(&peer) {
            return;
        }
        let tabled = self.table_addrs(&peer);
        let pinned = self.pinned_addrs.get(&peer).map_or(&[][..], |(_, a)| a);
        for addr in lan::lan_scrub(&tabled, pinned, &self.policy) {
            trace!(%peer, %addr, "keeping a private address out of the routing table");
            self.swarm.behaviour_mut().kad.remove_address(&peer, &addr);
        }
    }

    /// Our public IPs as peers other than `peer` observe them, plus any confirmed
    /// external address.
    fn our_public_ips(&self, peer: &PeerId) -> HashSet<std::net::IpAddr> {
        let mut ips =
            lan::observed_public_ips(&self.observed_addrs, peer, self.min_observers, &self.policy);
        for addr in self.swarm.external_addresses() {
            if !is_circuit(addr) && self.policy.announceable(addr) {
                ips.extend(lan::leading_ip(addr));
            }
        }
        ips
    }

    /// Whether `peer` has a connection that does not run through a relay.
    fn has_direct_connection(&self, peer: &PeerId) -> bool {
        self.connections
            .get(peer)
            .is_some_and(|conns| conns.values().any(|c| !c.relayed))
    }

    /// mDNS found peers on our link: keep their LAN addresses and dial any we
    /// reach only through a relay, or not at all.
    fn handle_mdns_event(&mut self, event: mdns::Event) {
        match event {
            mdns::Event::Discovered(found) => {
                self.subnets.refresh(Instant::now());
                let own = self.own_addrs();
                let mut by_peer: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
                for (peer, addr) in found {
                    let bare = strip_p2p(&addr);
                    if !own.is_ours(&bare)
                        && uses_dialable_transport(&bare, self.dials_quic)
                        && lan::admit(&bare, Evidence::OnLink, &self.subnets, &self.policy)
                    {
                        by_peer.entry(peer).or_default().push(bare);
                    } else {
                        trace!(%peer, %addr, "mDNS address not on our LAN; ignoring it");
                    }
                }
                for (peer, addrs) in by_peer {
                    if self.lan_peers.insert_on_link(peer, addrs) > 0 {
                        self.dial_lan(peer);
                    }
                }
            }
            mdns::Event::Expired(gone) => {
                for (peer, addr) in gone {
                    self.lan_peers.expire(&peer, &[strip_p2p(&addr)]);
                }
            }
        }
    }

    /// Re-dial mDNS-found peers that still have no direct connection, each on
    /// its own backoff: mDNS reports a peer once, so a first dial that failed
    /// would otherwise leave it on a relay, or unconnected, for good.
    fn retry_lan_dials(&mut self, now: Instant) {
        for peer in self.lan_peers.due(now) {
            if self.has_direct_connection(&peer) {
                self.lan_peers.reset_backoff(&peer);
            } else {
                self.dial_lan(peer);
            }
        }
    }

    /// Dial `peer` on its LAN addresses unless a direct connection already exists.
    fn dial_lan(&mut self, peer: PeerId) {
        use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
        if self.has_direct_connection(&peer) || self.lan_peers.is_refused(&peer) {
            return;
        }
        let own = self.own_addrs();
        let addrs: Vec<Multiaddr> = self
            .lan_peers
            .dial_addrs(&peer)
            .into_iter()
            .filter(|a| !own.is_ours(a))
            .map(|a| a.with(libp2p::multiaddr::Protocol::P2p(peer)))
            .collect();
        if addrs.is_empty() {
            return;
        }
        // `NotDialing`, not `Disconnected`: a relayed connection is what this replaces.
        // A fresh port: mDNS tells both ends at once, and two dials sharing the
        // listen port form one TCP simultaneous open whose noise handshake fails.
        let opts = DialOpts::peer_id(peer)
            .addresses(addrs)
            .condition(PeerCondition::NotDialing)
            .allocate_new_port()
            .build();
        let connection_id = opts.connection_id();
        match self.swarm.dial(opts) {
            // Backoff only for a dial that started: mDNS reports each address
            // in its own event, and the refused repeats must not stretch it.
            Ok(()) => {
                self.lan_dials.insert(connection_id);
                self.lan_peers.dialed(peer, Instant::now());
                debug!(%peer, "dialing a peer on our LAN directly");
            }
            Err(e) => trace!(%peer, error = %e, "LAN dial not started"),
        }
    }

    /// A `dial_lan` dial failed. Strike its advertised addresses (a different
    /// peer answering drops one at once), and give requests parked behind it
    /// a dial of their own: this one never tried the peer's public or circuit addresses.
    fn on_lan_dial_failed(
        &mut self,
        peer: PeerId,
        connection_id: ConnectionId,
        error: &DialError,
        failed: &[Multiaddr],
    ) {
        let dropped = match error {
            DialError::WrongPeerId { address, .. } => {
                self.lan_peers.expire(&peer, &[strip_p2p(address)]);
                1
            }
            _ => self.lan_peers.strike(&peer, failed),
        };
        if dropped > 0 {
            debug!(%peer, dropped, "LAN address keeps failing; no longer dialing it");
        }
        if self.routed_dial_ended(&peer, connection_id)
            && self.pending_routed.contains_key(&peer)
            && !self.dial_routed(peer)
        {
            let spent = self
                .routed_attempts
                .get(&peer)
                .is_some_and(|attempt| attempt.lookup_spent);
            if spent {
                self.fail_routed(peer, dial_error(error, Some(peer)).to_string());
            } else {
                self.start_routed_lookup(peer);
            }
        }
    }

    fn handle_identify_event(&mut self, event: identify::Event) {
        match event {
            identify::Event::Received {
                peer_id,
                connection_id,
                info,
            } => {
                self.confirm_direct(peer_id, connection_id);
                debug!(
                    peer = %peer_id,
                    protocol_version = %info.protocol_version,
                    agent_version = %info.agent_version,
                    observed_addr = %info.observed_addr,
                    listen_addrs = info.listen_addrs.len(),
                    protocols = ?info.protocols,
                    "identify received"
                );

                // (a) Feed the routing table. Only addresses the peer actually
                // claims to listen on — the connection's ephemeral source port
                // is useless to anyone else — and only those a *third* party
                // could dial.
                //
                // identify advertises every address the peer is listening on,
                // loopback and LAN-private included, and rust-libp2p filters
                // none of it (`Behaviour::all_addresses` chains listen and
                // external addresses verbatim; the receive side drops only
                // peer-id mismatches). go-libp2p strips these before sending,
                // so this only bites on the native path.
                //
                // Storing them is worse than useless. A peer's `127.0.0.1`
                // resolves to *us*, so dialing it opens a connection to
                // ourselves that fails `WrongPeerId` — and it does so
                // repeatedly, because kad keeps handing back the entry. Its
                // RFC1918 address is unroutable from any other subnet. Both
                // crowd out the circuit address that would actually have
                // worked, which is how a NATed peer ends up unreachable to
                // another NATed peer that can see it perfectly well in the DHT.
                //
                // `is_announceable_with` is the same test the reachability
                // state and relay manager already apply, so a node cannot
                // conclude an address is worth advertising while its peers
                // conclude the reverse. Circuit addresses pass regardless —
                // reaching the relay is what makes them dialable, and that is
                // exactly the address a NATed peer needs.
                let speaks_kad = info
                    .protocols
                    .iter()
                    .any(|p| self.swarm.behaviour().kad.protocol_names().contains(p));
                if speaks_kad {
                    for addr in &info.listen_addrs {
                        if !self.policy.announceable(addr) {
                            trace!(
                                peer = %peer_id,
                                %addr,
                                "skipping undialable listen addr from identify"
                            );
                            continue;
                        }
                        self.add_routing_address(&peer_id, addr.clone());
                    }
                } else if self
                    .swarm
                    .behaviour_mut()
                    .kad
                    .remove_peer(&peer_id)
                    .is_some()
                {
                    // Tabled by the V1Lazy false confirm (or `dial()`) before
                    // identify could say no; left in place it is served to every
                    // FIND_NODE caller. Table membership only: an address the
                    // operator supplied survives in `pinned_addrs`.
                    debug!(peer = %peer_id, agent = %info.agent_version, "dropped non-kad peer from the routing table");
                }

                // (a') A peer behind our own router is also dialable on its LAN
                // addresses, held apart from kad so nothing serves them on.
                if speaks_kad {
                    self.note_lan_addrs(peer_id, connection_id, &info.listen_addrs);
                } else if self.lan_peers.contains(&peer_id) {
                    debug!(peer = %peer_id, agent = %info.agent_version, "LAN peer does not speak our kad; no longer dialing it");
                    self.lan_peers.refuse(peer_id);
                }

                // (b) Record what this peer observed our address to be. Counting
                // *distinct observers* is what makes this evidence rather than
                // one peer's opinion.
                self.observed_addrs
                    .entry(info.observed_addr)
                    .or_default()
                    .insert(peer_id);

                // (c) Remember what the peer can do. Relay-hop, AutoNAT and
                // dcutr capability are all read off this list. The agent
                // version rides along: purely descriptive (nothing branches on
                // it), but it is what makes a peer table diagnosable when one
                // build in the mesh misbehaves.
                self.peer_agent.insert(peer_id, info.agent_version.clone());
                let protocols: Vec<String> = info.protocols.iter().map(|p| p.to_string()).collect();
                // Recorded *before* the relay manager runs: `apply_relay_actions`
                // reads this map to decide whether a reservation can be
                // negotiated immediately, and this identify is precisely what
                // makes that true.
                self.peer_protocols.insert(peer_id, protocols.clone());

                // (d) A peer advertising relay hop is a relay candidate — and
                // an identify from a relay we are already dialing is the signal
                // that its reservation can now be requested at all.
                let actions = self.relays.note_identify(
                    peer_id,
                    &protocols,
                    &info.listen_addrs,
                    Instant::now(),
                );
                self.apply_relay_actions(actions);
            }
            identify::Event::Error { peer_id, error, .. } => {
                debug!(peer = %peer_id, error = %error, "identify failed");
            }
            other => trace!(?other, "identify event"),
        }
    }

    fn handle_kad_event(&mut self, event: kad::Event) {
        match event {
            kad::Event::OutboundQueryProgressed {
                id, result, step, ..
            } => {
                // Only act on the final step; intermediate steps would resolve
                // a `oneshot` early and leave the query untracked.
                if !step.last {
                    return;
                }
                match (self.pending_kad.remove(&id), result) {
                    (
                        Some(PendingKad::FindPeer { target, reply }),
                        kad::QueryResult::GetClosestPeers(result),
                    ) => {
                        // Since libp2p 0.54 a closest-peers result carries
                        // `PeerInfo { peer_id, addrs }` rather than a bare
                        // `PeerId`, so match on the id field.
                        let found = self.seed_walk_addrs(target, &result);
                        let addrs = self.known_addresses(&target);
                        debug!(peer = %target, found, addrs = addrs.len(), "dht find_peer complete");
                        let _ = reply.send(Ok(addrs));
                    }
                    (Some(PendingKad::FindPeer { target, reply }), other) => {
                        warn!(peer = %target, ?other, "unexpected result for find_peer query");
                        let _ = reply.send(Err(P2PError::DhtError(
                            "unexpected query result for find_peer".to_string(),
                        )));
                    }
                    // Whatever the walk's own outcome, it has populated the
                    // routing table with everything it found — flush decides
                    // between forwarding and failing from there.
                    (Some(PendingKad::RoutedDial { target }), result) => {
                        if let kad::QueryResult::GetClosestPeers(result) = result {
                            self.seed_walk_addrs(target, &result);
                        }
                        self.flush_routed(target);
                    }
                    (Some(PendingKad::Bootstrap), kad::QueryResult::Bootstrap(result)) => {
                        match result {
                            Ok(ok) => info!(
                                peer = %ok.peer,
                                remaining = ok.num_remaining,
                                "kad bootstrap step complete"
                            ),
                            Err(e) => warn!(error = ?e, "kad bootstrap failed"),
                        }
                    }
                    (Some(PendingKad::Maintenance), _) => {
                        trace!("kad maintenance refresh complete");
                    }
                    (Some(PendingKad::Bootstrap), other) => {
                        trace!(?other, "unexpected result for bootstrap query");
                    }
                    // A query we did not park (e.g. kad's own automatic
                    // republishing) — nothing to resolve.
                    (None, other) => trace!(?other, "untracked kad query completed"),
                }
            }

            kad::Event::RoutingUpdated {
                peer, addresses, ..
            } => {
                trace!(%peer, addrs = addresses.len(), "kad routing table updated");
                self.scrub_lan_from_table(peer);
            }

            kad::Event::ModeChanged { new_mode } => {
                info!(?new_mode, "kad mode changed");
            }

            other => trace!(?other, "kad event"),
        }
    }
}

/// The addresses a failed dial actually tried, bare, or nothing.
///
/// Only two `DialError` variants name addresses at all, and only those two are
/// evidence *about an address*: `Transport` is "this address did not answer",
/// `WrongPeerId` is "somebody else answered at it". Everything else — the dial
/// conditions, a local error, no addresses at all — says nothing about the
/// addresses we hold and must not evict any.
fn failed_addresses(error: &DialError) -> Vec<Multiaddr> {
    match error {
        DialError::Transport(attempts) => attempts.iter().map(|(a, _)| strip_p2p(a)).collect(),
        DialError::WrongPeerId { address, .. } => vec![strip_p2p(address)],
        _ => Vec::new(),
    }
}

/// Map a `DialError` onto our error type, keeping the original text — the exact
/// wording matters when diagnosing handshake failures against foreign stacks.
fn dial_error(error: &DialError, peer_id: Option<PeerId>) -> P2PError {
    let who = peer_id
        .map(|p| p.to_base58())
        .unwrap_or_else(|| "unknown peer".to_string());
    match error {
        DialError::NoAddresses => P2PError::InvalidAddress(format!("{who}: no addresses to dial")),
        DialError::WrongPeerId { obtained, .. } => P2PError::ConnectionFailed(format!(
            "{who}: peer id mismatch, remote identified as {obtained}"
        )),
        other => P2PError::ConnectionFailed(format!("{who}: {other}")),
    }
}

/// Which configured bootstraps [`NetworkService::reseed_lost_bootstraps`] should
/// re-dial: those we hold no connection to and have not connected to within
/// `stale_after`.
///
/// Routing-table membership is deliberately not the test, for the reason
/// `last_connected`'s field comment gives: kad holds a bootstrap's address
/// before any dial succeeds, so membership proves nothing. `dial` calls
/// `kad.add_address` *before* dialing, so one re-seed would satisfy a
/// membership test forever while the node stayed exactly as wedged; and kad
/// never drops a peer's last address, so an entry can survive holding only a
/// stale one.
///
/// Addresses with no `/p2p/` are skipped — nothing to test recency against.
/// The bias is toward dialing: a redundant dial answers `AlreadyConnected`.
fn bootstraps_to_reseed<'a>(
    addrs: &'a [Multiaddr],
    connected: &HashSet<PeerId>,
    last_connected: &HashMap<PeerId, Instant>,
    now: Instant,
    stale_after: Duration,
) -> Vec<&'a Multiaddr> {
    addrs
        .iter()
        .filter(|addr| {
            dest_peer_id(addr).is_some_and(|peer| {
                !connected.contains(&peer)
                    && last_connected
                        .get(&peer)
                        .is_none_or(|seen| now.duration_since(*seen) >= stale_after)
            })
        })
        .collect()
}

/// The addresses a walk answer for a peer may seed into the routing table:
/// a remote claim, so filtered as identify's is, minus anything that just
/// failed on every address (`evicted`).
fn walk_addrs_to_seed(addrs: &[Multiaddr], evicted: &[Multiaddr], strict: bool) -> Vec<Multiaddr> {
    let evicted: Vec<Multiaddr> = evicted.iter().map(strip_dest_p2p).collect();
    addrs
        .iter()
        .map(strip_dest_p2p)
        .filter(|a| !a.is_empty() && is_announceable_with(a, strict) && is_dialable_shape(a))
        .filter(|a| !evicted.contains(a))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_secs(300);

    /// A base instant far enough ahead of the process start that a test can
    /// subtract from it.
    ///
    /// `Instant` is monotonic from an arbitrary epoch, and on Windows that
    /// epoch is close enough to boot that `Instant::now() - TICK * 10` (50
    /// minutes) underflows on a runner that booted more recently than that.
    /// `Instant`'s `Sub` impl `expect`s on the overflow, so the test panics
    /// rather than failing an assertion — and only on Windows, and only when
    /// the runner happens to be fresh. Shifting the base forward keeps the
    /// arithmetic identical and cannot underflow.
    fn base_instant() -> Instant {
        Instant::now() + TICK * 100
    }

    fn addr_of(peer: PeerId) -> Multiaddr {
        format!("/ip4/198.51.100.1/tcp/8000/p2p/{peer}")
            .parse()
            .expect("test address should parse")
    }

    #[test]
    fn a_bootstrap_we_are_connected_to_is_left_alone() {
        let peer = PeerId::random();
        let now = base_instant();
        let connected = HashSet::from([peer]);
        // Stale `last_connected` on purpose: a long-lived connection is not
        // re-established, so recency alone would misread it as lost.
        let last = HashMap::from([(peer, now - TICK * 10)]);
        assert!(bootstraps_to_reseed(&[addr_of(peer)], &connected, &last, now, TICK).is_empty());
    }

    #[test]
    fn a_bootstrap_seen_within_the_window_is_left_alone() {
        let peer = PeerId::random();
        let now = base_instant();
        let last = HashMap::from([(peer, now - TICK / 2)]);
        let addrs = [addr_of(peer)];
        let selected = bootstraps_to_reseed(&addrs, &HashSet::new(), &last, now, TICK);
        assert!(
            selected.is_empty(),
            "a bootstrap that dropped an idle connection since the last tick is healthy"
        );
    }

    #[test]
    fn a_bootstrap_never_connected_is_redialled_every_tick() {
        // The one the membership test got wrong: `dial` tables the peer before
        // the dial resolves, so after a single re-seed a membership test sees a
        // healthy bootstrap and stops trying. Nothing here reads the table, so
        // an unreachable bootstrap is retried for as long as it stays that way.
        let peer = PeerId::random();
        let now = Instant::now();
        let addrs = [addr_of(peer)];
        for tick in 1..=3 {
            let selected = bootstraps_to_reseed(
                &addrs,
                &HashSet::new(),
                &HashMap::new(),
                now + TICK * tick,
                TICK,
            );
            assert_eq!(selected.len(), 1, "tick {tick} should still re-dial");
        }
    }

    #[test]
    fn a_bootstrap_last_seen_before_the_window_is_redialled() {
        let peer = PeerId::random();
        let now = base_instant();
        let last = HashMap::from([(peer, now - TICK * 2)]);
        let addrs = [addr_of(peer)];
        let selected = bootstraps_to_reseed(&addrs, &HashSet::new(), &last, now, TICK);
        assert_eq!(selected, vec![&addrs[0]]);
    }

    #[test]
    fn an_address_with_no_peer_id_is_skipped() {
        let addr: Multiaddr = "/ip4/198.51.100.1/tcp/8000"
            .parse()
            .expect("test address should parse");
        let now = Instant::now();
        assert!(
            bootstraps_to_reseed(&[addr], &HashSet::new(), &HashMap::new(), now, TICK).is_empty()
        );
    }

    fn direct(ip: &str, port: u16) -> Multiaddr {
        format!("/ip4/{ip}/tcp/{port}").parse().unwrap()
    }

    #[test]
    fn a_reservation_on_another_connection_survives_one_closing() {
        let peer = PeerId::random();
        let mut held = RelayReservations::default();
        held.granted(peer, false);
        held.granted(peer, false);
        assert!(
            held.released(&peer),
            "the second connection still holds one"
        );
        assert!(!held.released(&peer), "the last one has now ended");
    }

    #[test]
    fn a_renewal_does_not_count_as_a_second_reservation() {
        let peer = PeerId::random();
        let mut held = RelayReservations::default();
        held.granted(peer, false);
        held.granted(peer, true);
        assert!(!held.released(&peer), "one connection, one reservation");
    }

    #[test]
    fn releasing_an_unknown_reservation_is_harmless() {
        let mut held = RelayReservations::default();
        assert!(!held.released(&PeerId::random()));
    }

    #[test]
    fn a_walk_does_not_reseed_what_eviction_just_removed() {
        let peer = PeerId::random();
        let dead = direct("198.51.100.1", 8080);
        let fresh = direct("198.51.100.2", 8080);
        // The table stores fully-qualified addresses; the walk's answer may
        // carry the destination too. Neither must defeat the comparison.
        let evicted = vec![dead.clone().with(libp2p::multiaddr::Protocol::P2p(peer))];
        let answer = vec![
            dead.clone().with(libp2p::multiaddr::Protocol::P2p(peer)),
            fresh.clone(),
            direct("192.168.1.10", 8080),
        ];
        assert_eq!(walk_addrs_to_seed(&answer, &evicted, false), vec![fresh]);
    }

    #[test]
    fn a_dial_back_is_recognised_until_its_ttl_expires_not_until_the_probe_ends() {
        let addr = addr_of(PeerId::random());
        let now = base_instant();
        let mut pending = PendingDialBacks::default();

        pending.note_request(std::slice::from_ref(&addr), now);
        // Past autonat's 30 s request timeout — the probe has already reported
        // an error by now — the dial-back must still be recognised, once.
        assert!(pending.take(&addr, now + Duration::from_secs(60)));
        assert!(!pending.take(&addr, now + Duration::from_secs(60)));

        pending.note_request(std::slice::from_ref(&addr), now);
        assert!(!pending.take(&addr, now + AUTONAT_DIALBACK_TTL));
    }

    #[test]
    fn a_dial_back_for_an_address_no_probe_named_is_not_recognised() {
        let now = base_instant();
        let mut pending = PendingDialBacks::default();
        pending.note_request(&[addr_of(PeerId::random())], now);
        assert!(!pending.take(&addr_of(PeerId::random()), now));
    }
}

#[cfg(test)]
mod ipv6_resolution {
    use super::*;

    /// All six combinations. The row that matters is `(On, false)`: before the
    /// loopback probe existed the unspecified bind succeeded on a host with
    /// IPv6 disabled, so `ipv6: true` started happily and reported "active".
    #[test]
    fn the_mode_and_the_host_together_decide() {
        for (mode, loopback_ok, want) in [
            (Ipv6Mode::Off, true, Some(false)),
            (Ipv6Mode::Off, false, Some(false)),
            (Ipv6Mode::Auto, true, Some(true)),
            (Ipv6Mode::Auto, false, Some(false)),
            (Ipv6Mode::On, true, Some(true)),
            (Ipv6Mode::On, false, None),
        ] {
            let got = resolve_ipv6(mode, loopback_ok);
            match want {
                Some(open) => assert_eq!(got.unwrap(), open, "{mode:?}/{loopback_ok}"),
                None => {
                    let e = got
                        .expect_err("ipv6: true on a v4-only host must fail")
                        .to_string();
                    assert!(e.contains("no IPv6 loopback"), "unhelpful error: {e}");
                }
            }
        }
    }

    /// The address policy follows the host, not the mode: `auto` on a v4-only
    /// box must drop v6 from the dial and announce sets, or the node keeps
    /// addresses it can never use.
    #[test]
    fn the_policy_follows_what_opened_not_what_was_asked() {
        let policy = |mode, loopback_ok| AddrPolicy {
            strict: false,
            ipv6: resolve_ipv6(mode, loopback_ok).unwrap(),
        };
        let v6: Multiaddr = "/ip6/2606:4700::1111/tcp/8080".parse().unwrap();
        assert!(!policy(Ipv6Mode::Auto, false).dialable(&v6));
        assert!(!policy(Ipv6Mode::Auto, false).announceable(&v6));
        assert!(policy(Ipv6Mode::Auto, true).dialable(&v6));
        assert!(policy(Ipv6Mode::Auto, true).announceable(&v6));
    }

    /// `off` never consults the host: a node told not to use IPv6 must not
    /// fail to start on a box that happens to lack it.
    #[test]
    fn off_ignores_the_host_entirely() {
        assert!(!resolve_ipv6(Ipv6Mode::Off, false).unwrap());
        assert!(!resolve_ipv6(Ipv6Mode::Off, true).unwrap());
    }
}
