//! Projecting a [`NetworkSnapshot`] onto the view `Network.Peers` and the old
//! `Session` network feed both return.
//!
//! Classification (relay-vs-direct, bootstrap, trusted relay) and the sort
//! order come from [`crate::peers_view`], shared with `kwaainet p2p peers
//! list`, so every surface describes the same network the same way.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use libp2p::kad::NodeStatus;
use libp2p::PeerId;

use crate::peers_view::{classify_addr, dht_role, group_index, ConnKind, DhtRole};
use crate::reachability::{Reachability, Source};
use crate::NetworkSnapshot;

/// This node, its connections and its routing table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeersView {
    pub self_status: SelfView,
    /// One row per connection, ordered by group then peer id.
    pub connected: Vec<ConnectedView>,
    /// The routing table, by peer id.
    pub routing: Vec<RoutingView>,
    pub bootstrap_total: u32,
    pub bootstrap_reachable: u32,
}

/// This node as it sees itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelfView {
    pub peer_id: String,
    /// `"unknown"`, `"public"` or `"private"`.
    pub reachability: String,
    /// For `"public"`: `"identify"`, `"upnp"`, `"autonat"` or `"declared"`.
    pub reachability_source: String,
    pub using_relay: bool,
    pub announceable: bool,
    pub listen_addrs: Vec<String>,
    pub observed_addrs: Vec<String>,
    pub relay_addrs: Vec<String>,
    pub local_protocols: Vec<String>,
    pub ipv6: String,
}

/// One live connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedView {
    pub peer_id: String,
    pub addr: String,
    pub kind: ConnKind,
    /// `"inbound"` or `"outbound"`.
    pub direction: String,
    pub is_bootstrap: bool,
    pub is_trusted_relay: bool,
    pub protocols: Vec<String>,
    /// 0 when not yet measured.
    pub rtt_ms: u32,
    pub agent_version: String,
    /// The relay a relayed connection runs through, empty otherwise.
    pub via: String,
    pub dcutr: bool,
    pub dht_role: DhtRole,
}

/// One routing-table entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingView {
    pub peer_id: String,
    pub connected: bool,
    pub is_bootstrap: bool,
    pub addrs: Vec<String>,
    /// Kademlia's own connected/disconnected status for the entry.
    pub kad_connected: bool,
    pub bucket: u32,
    pub bucket_entries: u32,
    pub bucket_capacity: u32,
    pub bucket_pending: bool,
    /// 64 hex digits, so distances compare as strings.
    pub distance: String,
    pub last_contact_secs: Option<u32>,
}

/// A bootstrap counts as reachable while it is connected or accepted a
/// connection within this window. Recency rather than the live set because
/// bootstraps close idle connections (~30 s), and the announce loop
/// re-contacts every bootstrap every ~300 s ± 30 s — so a healthy idle node
/// refreshes well inside the window, while one that cannot reach any
/// bootstrap ages out after missing two-plus cycles. The routing table is
/// deliberately not consulted: kad seeds it with the configured addresses
/// before any dial succeeds, so membership proves nothing.
pub const BOOTSTRAP_CONTACT_WINDOW: Duration = Duration::from_secs(900);

/// `(bootstrap_total, bootstrap_reachable)` for the configured bootstrap set:
/// the one computation behind the status frame and the network view.
pub fn bootstrap_health(snapshot: &NetworkSnapshot, bootstraps: &HashSet<PeerId>) -> (u32, u32) {
    // Both checks are load-bearing: `last_contact` is stamped at establish
    // time, so a connection older than the window that is still open would
    // read as gone without the live-set check.
    let connected: HashSet<_> = snapshot.peers.iter().map(|p| p.peer_id).collect();
    let recent: HashSet<_> = snapshot
        .last_contact
        .iter()
        .filter(|(_, ago)| *ago <= BOOTSTRAP_CONTACT_WINDOW)
        .map(|(p, _)| *p)
        .collect();
    let reachable = bootstraps
        .iter()
        .filter(|b| connected.contains(b) || recent.contains(b))
        .count();
    (bootstraps.len() as u32, reachable as u32)
}

/// Project a snapshot, labelling the configured bootstraps and trusted relays.
pub fn peers_view(
    snapshot: &NetworkSnapshot,
    bootstraps: &HashSet<PeerId>,
    trusted_relays: &HashSet<PeerId>,
) -> PeersView {
    let connected_ids: HashSet<PeerId> = snapshot.peers.iter().map(|p| p.peer_id).collect();

    let mut connected: Vec<(u8, ConnectedView)> = snapshot
        .peers
        .iter()
        .map(|p| {
            let kind = classify_addr(&p.addr);
            let is_bootstrap = bootstraps.contains(&p.peer_id);
            let is_trusted_relay = trusted_relays.contains(&p.peer_id);
            let row = ConnectedView {
                peer_id: p.peer_id.to_base58(),
                addr: p.addr.to_string(),
                kind,
                direction: p.direction.as_str().to_string(),
                is_bootstrap,
                is_trusted_relay,
                protocols: p.protocols.clone(),
                // Saturating rather than wrapping: an absurd RTT should show as
                // "very large", never as a small number.
                rtt_ms: p
                    .rtt
                    .map(|d| d.as_millis().min(u32::MAX as u128) as u32)
                    .unwrap_or(0),
                agent_version: p.agent_version.clone().unwrap_or_default(),
                via: p.via.as_ref().map(|a| a.to_string()).unwrap_or_default(),
                dcutr: p.dcutr,
                dht_role: dht_role(&p.protocols),
            };
            (group_index(is_bootstrap, is_trusted_relay, kind), row)
        })
        .collect();

    // Stable across polls: group, then peer id. An unstable order makes a live
    // view flicker as rows swap under the user.
    connected.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.peer_id.cmp(&b.1.peer_id)));

    let last_contact: HashMap<_, _> = snapshot
        .last_contact
        .iter()
        .map(|(p, ago)| (*p, *ago))
        .collect();

    let mut routing: Vec<RoutingView> = snapshot
        .routing
        .iter()
        .map(|p| RoutingView {
            peer_id: p.peer_id.to_base58(),
            connected: connected_ids.contains(&p.peer_id),
            is_bootstrap: bootstraps.contains(&p.peer_id),
            addrs: p.addrs.iter().map(|a| a.to_string()).collect(),
            kad_connected: matches!(p.status, NodeStatus::Connected),
            bucket: p.bucket as u32,
            bucket_entries: p.bucket_entries as u32,
            bucket_capacity: libp2p::kad::K_VALUE.get() as u32,
            bucket_pending: p.bucket_pending,
            distance: format!("{:064x}", p.distance.0),
            last_contact_secs: last_contact.get(&p.peer_id).map(|ago| ago.as_secs() as u32),
        })
        .collect();
    routing.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));

    // Spelled out rather than derived from Debug: these strings are wire
    // contract, so they must not follow a Rust variant rename.
    let (reachability, reachability_source) = match &snapshot.reachability {
        Reachability::Unknown => ("unknown", ""),
        Reachability::Public { source, .. } => (
            "public",
            match source {
                Source::IdentifyConsensus => "identify",
                Source::Upnp => "upnp",
                Source::AutoNat => "autonat",
                Source::Declared => "declared",
            },
        ),
        Reachability::Private => ("private", ""),
    };

    let (bootstrap_total, bootstrap_reachable) = bootstrap_health(snapshot, bootstraps);

    PeersView {
        self_status: SelfView {
            peer_id: snapshot.local_peer_id.to_base58(),
            reachability: reachability.to_string(),
            reachability_source: reachability_source.to_string(),
            using_relay: !snapshot.relay_addrs.is_empty(),
            // Mirrors the announce loop's own gate: a node that does not know
            // where it stands should not be telling the network it is direct.
            announceable: !matches!(snapshot.reachability, Reachability::Unknown),
            listen_addrs: snapshot
                .listen_addrs
                .iter()
                .map(|a| a.to_string())
                .collect(),
            observed_addrs: snapshot
                .observed_addrs
                .iter()
                .map(|(a, _)| a.to_string())
                .collect(),
            relay_addrs: snapshot.relay_addrs.iter().map(|a| a.to_string()).collect(),
            local_protocols: snapshot.local_protocols.clone(),
            ipv6: snapshot.ipv6.as_str().to_string(),
        },
        connected: connected.into_iter().map(|(_, row)| row).collect(),
        routing,
        bootstrap_total,
        bootstrap_reachable,
    }
}
