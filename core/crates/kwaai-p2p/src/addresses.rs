//! Multiaddr classification: which addresses are worth telling the world about.
//!
//! One question runs through the whole NAT slice — *is this address any use to
//! a peer that is not us?* The reachability state machine asks it of every
//! identify-observed address before treating it as evidence; the relay manager
//! asks it of a candidate relay's listen addresses before dialing one.
//!
//! The rules are a port of the p2pd path's `is_announceable_addr` /
//! `is_globally_routable_v4` (`kwaai-cli::node`), kept deliberately faithful
//! rather than "improved", because they encode two decisions that the obvious
//! implementation gets wrong:
//!
//! 1. **A circuit address is always announceable.** `/…/p2p-circuit` says
//!    "reach me through this relay", and the relay's own address is the part
//!    that has to be routable. Classifying the circuit by the IP in front of it
//!    would reject every reservation held on a relay we reached over a LAN.
//! 2. **The IANA-reserved ranges are governed by `only_global_ips`.**
//!    RFC5737 (`192.0.2/24`, `198.51.100/24`, `203.0.113/24`), RFC2544
//!    (`198.18/15`), IPv6 unique-local `fc00::/7` and the v6 documentation and
//!    benchmarking prefixes are not on the internet, and with the key on — the
//!    default — they are rejected like any private range. But they are not
//!    LAN-private either: a sealed network built on reserved space is a
//!    legitimate deployment, and its operator declares that by turning the key
//!    off, which selects the lenient tier ([`is_routable_v4`] /
//!    [`is_routable_v6`]). Nothing here knows about any particular such
//!    network. The transition ranges (Teredo, 6to4, ORCHID) name a v4 endpoint
//!    or an overlay rather than a v6 host and are rejected in both tiers.
//!
//! rust-libp2p 0.53 does its own filtering in exactly one place that matters:
//! `autonat::Config::only_global_ips`, whose `is_benchmarking` check rejects
//! RFC2544. It is driven from the same key, so neither can be tightened
//! without the other; kad, identify, dcutr and the swarm itself do no
//! address-class filtering whatsoever.

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use libp2p::swarm::FromSwarm;
use libp2p::{multiaddr::Protocol, Multiaddr, PeerId};

/// Whether `addr` is worth advertising to other peers, under the default
/// (`only_global_ips: true`) policy. Code that has a configured
/// [`AddrPolicy`] should ask it instead.
pub fn is_announceable(addr: &Multiaddr) -> bool {
    is_announceable_with(addr, true)
}

/// The lenient tier of [`is_announceable_with`].
///
/// True for any address carrying a `/p2p-circuit` segment (rule 1 above), and
/// for direct addresses whose every IP component is routable. An address that
/// mixes a routable and an unroutable IP is rejected: the unroutable one is
/// almost always a local interface that leaked into the list.
fn is_announceable_lenient(addr: &Multiaddr) -> bool {
    let mut has_circuit = false;
    let mut routable_ip = false;
    let mut bad_ip = false;

    for proto in addr.iter() {
        match proto {
            Protocol::P2pCircuit => has_circuit = true,
            Protocol::Ip4(a) => {
                if is_routable_v4(a) {
                    routable_ip = true;
                } else {
                    bad_ip = true;
                }
            }
            Protocol::Ip6(a) => {
                if is_routable_v6(a) {
                    routable_ip = true;
                } else {
                    bad_ip = true;
                }
            }
            _ => {}
        }
    }

    if has_circuit {
        return true;
    }
    routable_ip && !bad_ip
}

/// The lenient v4 tier, selected by `only_global_ips: false`.
///
/// Rejects unspecified, loopback, link-local, broadcast, multicast, the RFC1918
/// private ranges and RFC6598 carrier-grade NAT (`100.64/10`).
///
/// **Accepts** the RFC5737 documentation ranges and RFC2544 benchmarking range
/// — rule 2 in the module docs.
pub fn is_routable_v4(a: Ipv4Addr) -> bool {
    if a.is_unspecified()
        || a.is_loopback()
        || a.is_link_local()
        || a.is_broadcast()
        || a.is_multicast()
        || a.is_private()
    {
        return false;
    }
    // RFC6598 carrier-grade NAT: 100.64.0.0/10. A node behind CGNAT cannot be
    // dialed at this address any more than it can at an RFC1918 one.
    let [b0, b1, ..] = a.octets();
    if b0 == 100 && (64..=127).contains(&b1) {
        return false;
    }
    true
}

/// The default v4 classification (`only_global_ips: true`).
///
/// Adds the reserved ranges [`is_routable_v4`] permits back onto the reject
/// list, matching what `autonat::Config::only_global_ips` enforces internally.
/// On the internet a documentation-range address in the announce set could
/// only ever be a misconfiguration.
pub fn is_globally_routable_v4(a: Ipv4Addr) -> bool {
    if !is_routable_v4(a) {
        return false;
    }
    let [b0, b1, b2, _] = a.octets();
    // RFC2544 benchmarking: 198.18.0.0/15.
    if b0 == 198 && (b1 == 18 || b1 == 19) {
        return false;
    }
    // RFC5737 documentation: 192.0.2/24, 198.51.100/24, 203.0.113/24.
    if (b0 == 192 && b1 == 0 && b2 == 2)
        || (b0 == 198 && b1 == 51 && b2 == 100)
        || (b0 == 203 && b1 == 0 && b2 == 113)
    {
        return false;
    }
    true
}

/// The lenient v6 tier, the counterpart of [`is_routable_v4`].
///
/// Rejects unspecified, loopback, multicast, link-local `fe80::/10`, the
/// deprecated site-local `fec0::/10` and IPv4-compatible `::a.b.c.d` forms, the
/// discard-only `100::/64`, and the transition and overlay ranges — Teredo
/// `2001::/32`, 6to4 `2002::/16`, ORCHID `2001:10::/28` and `2001:20::/28`. An
/// IPv4-mapped address is classified as the v4 address it carries.
///
/// **Accepts** unique-local `fc00::/7` and the documentation and benchmarking
/// prefixes — rule 2 in the module docs.
pub fn is_routable_v6(a: Ipv6Addr) -> bool {
    if let Some(v4) = a.to_ipv4_mapped() {
        return is_routable_v4(v4);
    }
    if a.is_unspecified() || a.is_loopback() || a.is_multicast() || a.is_unicast_link_local() {
        return false;
    }
    let s = a.segments();
    // Deprecated site-local fec0::/10.
    if s[0] & 0xffc0 == 0xfec0 {
        return false;
    }
    // RFC6666 discard-only 100::/64: a black hole by definition.
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }
    // Deprecated IPv4-compatible ::a.b.c.d — 96 zero bits, and not the mapped
    // form, which was handled above.
    if s[..6].iter().all(|seg| *seg == 0) {
        return false;
    }
    // Teredo 2001::/32, 6to4 2002::/16, and the ORCHID overlays 2001:10::/28
    // and 2001:20::/28.
    if s[0] == 0x2002
        || (s[0] == 0x2001 && (s[1] == 0 || s[1] & 0xfff0 == 0x0010 || s[1] & 0xfff0 == 0x0020))
    {
        return false;
    }
    true
}

/// The default v6 classification (`only_global_ips: true`), the counterpart
/// of [`is_globally_routable_v4`].
///
/// Drops what [`is_routable_v6`] permits: unique-local `fc00::/7`,
/// documentation `2001:db8::/32` and `3fff::/20`, benchmarking `2001:2::/48`.
pub fn is_globally_routable_v6(a: Ipv6Addr) -> bool {
    if let Some(v4) = a.to_ipv4_mapped() {
        return is_globally_routable_v4(v4);
    }
    if !is_routable_v6(a) || a.is_unique_local() {
        return false;
    }
    let s = a.segments();
    // Documentation: 2001:db8::/32 (RFC3849) and 3fff::/20 (RFC9637);
    // benchmarking 2001:2::/48.
    if (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x3fff && s[1] & 0xf000 == 0)
        || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0)
    {
        return false;
    }
    true
}

/// Whether `addr` names an IPv6 host.
pub fn has_ip6(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| matches!(p, Protocol::Ip6(_)))
}

/// Whether this host has a usable IPv6 stack.
///
/// Binding the *unspecified* `[::]` is not a probe: on Linux it succeeds even
/// with `net.ipv6.conf.all.disable_ipv6=1`, so a node concluded IPv6 was
/// working and reported itself dual-stack while every concrete v6 address on
/// the box was unassignable. A concrete address is the question actually worth
/// asking, and loopback is the one address every v6 host has.
pub fn ipv6_loopback_available() -> bool {
    match std::net::TcpListener::bind("[::1]:0") {
        Ok(_) => true,
        Err(e) => {
            tracing::debug!(error = %e, "no IPv6 loopback on this host");
            false
        }
    }
}

/// The two address-class decisions a node makes, carried together.
///
/// They travel as a pair because every call site that filters addresses needs
/// both, and deriving either one separately is how the reachability state and
/// the identify filter drifted apart before.
#[derive(Clone, Copy, Debug)]
pub struct AddrPolicy {
    /// `only_global_ips`: the default. Off selects the lenient tier, which
    /// admits the IANA-reserved ranges (rule 2 in the module docs).
    pub strict: bool,
    /// Whether IPv6 addresses are usable at all on this node.
    pub ipv6: bool,
}

impl AddrPolicy {
    /// Whether `addr` is worth advertising, and worth storing for a peer.
    pub fn announceable(&self, addr: &Multiaddr) -> bool {
        (self.ipv6 || !has_ip6(addr)) && is_announceable_with(addr, self.strict)
    }

    /// Whether `addr` may be dialed. Deliberately weaker than
    /// [`Self::announceable`]: loopback and LAN addresses stay dialable, which
    /// is how two nodes on one host reach each other.
    pub fn dialable(&self, addr: &Multiaddr) -> bool {
        self.ipv6 || !has_ip6(addr)
    }

    /// Whether a peer reachable at `addr` can serve as *our* relay.
    ///
    /// Deliberately **not** [`Self::announceable`], which answers a different
    /// question. That one says "is this address worth telling the world about"
    /// and returns true for any circuit address unconditionally (rule 1 in the
    /// module docs) — correct for advertising our own reserved address, wrong
    /// for picking a relay.
    ///
    /// A relay has to be **directly dialable, by us**. A peer that is itself
    /// only reachable through someone else's circuit cannot host our
    /// reservation: asking for one builds `<their-circuit>/p2p/<them>/p2p-circuit`,
    /// a doubly-nested address that `Swarm::listen_on` rejects outright. And a
    /// v6 address on a v4-only host is just as undialable: pinning it means
    /// every reservation attempt fails, forever, on backoff.
    ///
    /// Observed on metro-win 2026-08-11: its one good reservation lapsed, the
    /// relay manager rotated onto identify-discovered candidates that were
    /// themselves relay-only, and it never obtained another circuit — 2350
    /// `listen_on refused` failures across ~12 candidates, while the node still
    /// reported healthy because DHT re-announce kept succeeding.
    pub fn relay_candidate(&self, addr: &Multiaddr) -> bool {
        self.announceable(addr) && !is_circuit(addr)
    }
}

/// Whether `addr` is worth advertising, with the reserved ranges rejected when
/// `strict` (`only_global_ips`).
///
/// The one entry point callers should use, so the `only_global_ips` decision
/// lives in one place rather than being re-derived at each call site.
pub fn is_announceable_with(addr: &Multiaddr, strict: bool) -> bool {
    if !is_announceable_lenient(addr) {
        return false;
    }
    if !strict {
        return true;
    }
    // A circuit address is still announceable under `strict` — what has to be
    // routable is the relay's address, and we reached the relay to get here.
    if is_circuit(addr) {
        return true;
    }
    addr.iter().all(|p| match p {
        Protocol::Ip4(a) => is_globally_routable_v4(a),
        Protocol::Ip6(a) => is_globally_routable_v6(a),
        _ => true,
    })
}

/// Whether `addr` routes through a circuit relay.
pub fn is_circuit(addr: &Multiaddr) -> bool {
    addr.iter().any(|p| matches!(p, Protocol::P2pCircuit))
}

/// Whether a connection runs over a relay circuit — the one test for
/// "relayed" that every behaviour and the service share.
///
/// `local_addr` is our end of an inbound connection and `None` for an
/// outbound one. An outbound circuit names the relay in the address we
/// dialled; an inbound one names it only in our local (circuit listener)
/// address, because its send-back address is a bare `/p2p/<peer>`.
pub fn is_relayed(local_addr: Option<&Multiaddr>, remote_addr: &Multiaddr) -> bool {
    local_addr.is_some_and(is_circuit) || is_circuit(remote_addr)
}

/// Whether `addr` names its first hop by DNS name rather than IP.
pub fn is_dns_hosted(addr: &Multiaddr) -> bool {
    matches!(
        addr.iter().next(),
        Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Dnsaddr(_))
    )
}

/// Rank of a circuit form, lower first: IPv4- or DNS-hosted on a transport
/// dialable with `quic`, then IP-hosted over DNS-hosted.
pub fn circuit_preference(addr: &Multiaddr, quic: bool) -> (bool, bool) {
    let ip6 = matches!(
        addr.iter().next(),
        Some(Protocol::Ip6(_) | Protocol::Dns6(_))
    );
    (
        ip6 || !uses_dialable_transport(addr, quic),
        is_dns_hosted(addr),
    )
}

/// Keeps one circuit address per relay, the best by [`circuit_preference`],
/// since each circuit dial spends a request from that relay's rate limit.
/// Direct addresses and the surviving order are untouched.
pub fn one_circuit_per_relay(addrs: Vec<Multiaddr>, quic: bool) -> Vec<Multiaddr> {
    let mut best: std::collections::HashMap<PeerId, usize> = std::collections::HashMap::new();
    for (i, addr) in addrs.iter().enumerate() {
        let Some(relay) = circuit_relay(addr) else {
            continue;
        };
        let better =
            |cur: usize| circuit_preference(addr, quic) < circuit_preference(&addrs[cur], quic);
        best.entry(relay)
            .and_modify(|cur| {
                if better(*cur) {
                    *cur = i;
                }
            })
            .or_insert(i);
    }
    addrs
        .into_iter()
        .enumerate()
        .filter(|(i, a)| circuit_relay(a).is_none_or(|relay| best.get(&relay) == Some(i)))
        .map(|(_, a)| a)
        .collect()
}

/// Whether this swarm could dial `addr` if a peer published it.
///
/// The swarm is built with TCP always and QUIC only when `enable_quic` is set
/// (`service.rs`, `with_tcp` → `with_quic` → `with_dns`), so a
/// `/webtransport`, `/webrtc-direct` or `/ws` address — or a `/quic` one on a
/// swarm built without it — is not merely unlikely to work: there is no
/// transport registered that can attempt it, and the dial fails with
/// `MultiaddrNotSupported`. A relay that speaks those advertises them
/// alongside its TCP listeners, so our own circuit list picks them up and
/// would otherwise publish them.
///
/// Worth filtering rather than letting the dial fail, on two counts: a
/// certhash-bearing webtransport address is ~250 bytes against a DHT record
/// replicated under every block key, and each undialable entry a peer
/// publishes costs the dialer one more attempt before it reaches a usable one.
pub fn uses_dialable_transport(addr: &Multiaddr, quic: bool) -> bool {
    !addr.iter().any(|p| {
        matches!(
            p,
            Protocol::WebTransport
                | Protocol::WebRTCDirect
                | Protocol::Ws(_)
                | Protocol::Wss(_)
                | Protocol::Certhash(_)
        ) || (!quic && matches!(p, Protocol::Quic | Protocol::QuicV1))
    })
}

/// Drop a trailing `/p2p/<peer-id>` component.
///
/// Kademlia stores addresses without it and re-attaches it itself, so anything
/// handed to `kad::Behaviour::add_address` has to come through here first.
pub fn strip_p2p(addr: &Multiaddr) -> Multiaddr {
    addr.iter()
        .filter(|p| !matches!(p, Protocol::P2p(_)))
        .collect()
}

/// Drop the *destination* `/p2p/<peer-id>` while keeping a circuit's relay hop.
///
/// [`strip_p2p`] removes every `/p2p` component. That is right for a direct
/// address, where the only one names the peer the caller re-attaches anyway,
/// and wrong for a circuit address, where there are two with different jobs:
///
/// ```text
/// /ip4/<relay-ip>/tcp/<port>/p2p/<relay>/p2p-circuit/p2p/<dest>
///                           ^^^^^^^^^^^^             ^^^^^^^^^^
///                           which relay to           who to reach
///                           dial *through*           through it
/// ```
///
/// Stripping the relay hop leaves `/ip4/…/tcp/…/p2p-circuit/p2p/<dest>`, which
/// rust-libp2p refuses to dial outright — `Missing relay peer id.` — because a
/// circuit dial has to name the relay to ask. go-libp2p accepts the shortened
/// form (it learned the address *from* that relay, so the identity is implicit),
/// which is why the p2pd path reached relay-only peers that the native path
/// could not. Observed live against metro-win, 2026-08-10.
///
/// Only the component *after* `/p2p-circuit` is the destination, so only that
/// one is safe to drop.
pub fn strip_dest_p2p(addr: &Multiaddr) -> Multiaddr {
    if !is_circuit(addr) {
        return strip_p2p(addr);
    }
    let mut past_circuit = false;
    addr.iter()
        .filter(|p| {
            if matches!(p, Protocol::P2pCircuit) {
                past_circuit = true;
                return true;
            }
            !(past_circuit && matches!(p, Protocol::P2p(_)))
        })
        .collect()
}

/// Extract the `/p2p/<peer-id>` component from a multiaddr, if present.
///
/// Returns the **first** one. On a circuit address that is the *relay*, not the
/// destination — use [`dest_peer_id`] when you want "who does this address
/// reach".
pub fn peer_id_from_multiaddr(addr: &Multiaddr) -> Option<PeerId> {
    addr.iter().find_map(|p| match p {
        Protocol::P2p(peer) => Some(peer),
        _ => None,
    })
}

/// The peer this address *reaches*, as opposed to the one it routes through.
///
/// For a direct address that is the only `/p2p` component. For a circuit it is
/// the one after `/p2p-circuit`; the one before names the relay. Returns `None`
/// for a circuit address that names a relay but no destination.
pub fn dest_peer_id(addr: &Multiaddr) -> Option<PeerId> {
    if !is_circuit(addr) {
        return peer_id_from_multiaddr(addr);
    }
    let mut past_circuit = false;
    addr.iter().find_map(|p| match p {
        Protocol::P2pCircuit => {
            past_circuit = true;
            None
        }
        Protocol::P2p(peer) if past_circuit => Some(peer),
        _ => None,
    })
}

/// The relay a circuit address routes through: the `/p2p/<relay>` directly
/// before its single `/p2p-circuit`. `None` for a direct address, for a
/// circuit that names no relay (`/ip4/…/tcp/…/p2p-circuit`, which rust-libp2p
/// refuses to dial — `Missing relay peer id.`) and for a nested circuit.
pub fn circuit_relay(addr: &Multiaddr) -> Option<PeerId> {
    let protos: Vec<Protocol> = addr.iter().collect();
    let hops: Vec<usize> = protos
        .iter()
        .enumerate()
        .filter(|(_, p)| matches!(p, Protocol::P2pCircuit))
        .map(|(i, _)| i)
        .collect();
    let [hop] = hops[..] else {
        return None;
    };
    match protos.get(hop.checked_sub(1)?)? {
        Protocol::P2p(relay) => Some(*relay),
        _ => None,
    }
}

/// Whether `addr` is a direct address or a circuit [`circuit_relay`] can
/// name — the only two shapes a dial can act on.
pub fn is_dialable_shape(addr: &Multiaddr) -> bool {
    !is_circuit(addr) || circuit_relay(addr).is_some()
}

/// The circuit-listen address for a reservation on `relay` at `relay_addr`:
/// `<relay_addr>/p2p/<relay>/p2p-circuit`.
///
/// This is what `Swarm::listen_on` is given to request a reservation. The relay
/// address must *not* already carry a `/p2p` component, or the peer id ends up
/// in the address twice and the dial resolves to nothing.
pub fn circuit_listen_addr(relay_addr: &Multiaddr, relay: PeerId) -> Option<Multiaddr> {
    // A relay reached through another relay cannot host a reservation, and
    // appending to its circuit address silently produces
    // `<their-circuit>/p2p/<them>/p2p-circuit` — nested, undialable, and
    // rejected by `listen_on` on every retry. Refuse to build it at all;
    // `AddrPolicy::relay_candidate` should have filtered this out upstream,
    // and a `None` here means it did not.
    if is_circuit(relay_addr) {
        return None;
    }
    Some(
        strip_p2p(relay_addr)
            .with(Protocol::P2p(relay))
            .with(Protocol::P2pCircuit),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().expect("test multiaddr should parse")
    }

    #[test]
    fn is_relayed_sees_a_circuit_at_either_end() {
        let relay =
            "/ip4/1.2.3.4/tcp/4001/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN";
        let peer = "/p2p/12D3KooWRBhwfeP2Y4TCx1SM6s9rUoHhR5STiGwxBhgFRcw3UERE";
        let circuit = ma(&format!("{relay}/p2p-circuit{peer}"));
        let listener = ma(&format!("{relay}/p2p-circuit"));
        let direct = ma(&format!("/ip4/5.6.7.8/tcp/4001{peer}"));
        // Outbound: the dialled address names the relay.
        assert!(is_relayed(None, &circuit));
        assert!(!is_relayed(None, &direct));
        // Inbound: only our circuit listener does; the send-back address is bare.
        assert!(is_relayed(Some(&listener), &ma(peer)));
        assert!(!is_relayed(Some(&ma("/ip4/0.0.0.0/tcp/4001")), &direct));
    }

    fn v4(s: &str) -> Ipv4Addr {
        s.parse().expect("test ipv4 should parse")
    }

    // -- transports this build can dial ---------------------------------

    #[test]
    fn tcp_and_quic_are_dialable_and_the_browser_transports_are_not() {
        assert!(uses_dialable_transport(&ma("/ip4/1.2.3.4/tcp/4001"), true));
        assert!(uses_dialable_transport(
            &ma("/ip4/1.2.3.4/udp/4001/quic-v1"),
            true
        ));
        assert!(!uses_dialable_transport(
            &ma("/ip4/1.2.3.4/udp/4001/webrtc-direct/certhash/uEiChFgLr6nfyrSBnELIvIQ0nEWo1hPP2shkHIZpFxRttKw"),
            true
        ));
        assert!(!uses_dialable_transport(
            &ma("/dns4/example.libp2p.direct/tcp/4001/tls/ws"),
            true
        ));
    }

    /// A swarm built without QUIC has no transport for a `/quic-v1` address,
    /// direct or as a circuit's relay hop; TCP is unaffected.
    #[test]
    fn quic_is_dialable_only_on_a_swarm_that_enabled_it() {
        let direct = ma("/ip4/1.2.3.4/udp/4001/quic-v1");
        let circuit = ma("/ip4/76.13.5.74/udp/4001/quic-v1/p2p/12D3KooWF7ckKo2HQojbtueQNuLYRT2XC2yzbvBbh4NK2rbi2Azg/p2p-circuit");
        assert!(!uses_dialable_transport(&direct, false));
        assert!(!uses_dialable_transport(&circuit, false));
        assert!(uses_dialable_transport(&circuit, true));
        assert!(uses_dialable_transport(&ma("/ip4/1.2.3.4/tcp/4001"), false));
    }

    /// A relay offering webtransport puts the certhash *before* the
    /// `/p2p-circuit`, so the check has to look at the whole address rather
    /// than just its tail.
    #[test]
    fn a_webtransport_circuit_is_rejected_despite_the_circuit_suffix() {
        assert!(!uses_dialable_transport(
            &ma("/ip4/76.13.5.74/udp/4001/quic-v1/webtransport/certhash/uEiBIeyYi7BYMq_u71nPi3WJna-9kL5yAURJ5HYy0qXW3YQ/p2p/12D3KooWF7ckKo2HQojbtueQNuLYRT2XC2yzbvBbh4NK2rbi2Azg/p2p-circuit"),
            true
        ));
    }

    fn v6(s: &str) -> Ipv6Addr {
        s.parse().expect("test ipv6 should parse")
    }

    // -- the golden case ------------------------------------------------

    #[test]
    fn rfc2544_benchmarking_addresses_are_lenient_only() {
        // Reserved but not LAN-private: admitted by the lenient tier an
        // operator selects with `only_global_ips: false`, and by nothing
        // else. `is_announceable` is the default, so it says no.
        assert!(is_routable_v4(v4("198.18.0.20")));
        assert!(is_routable_v4(v4("198.19.255.254")));
        assert!(is_announceable_with(
            &ma("/ip4/198.18.0.20/tcp/8080"),
            false
        ));

        assert!(!is_globally_routable_v4(v4("198.18.0.20")));
        assert!(!is_announceable(&ma("/ip4/198.18.0.20/tcp/8080")));
        assert!(!is_announceable_with(
            &ma("/ip4/198.18.0.20/tcp/8080"),
            true
        ));
    }

    #[test]
    fn rfc5737_documentation_ranges_are_lenient_only() {
        for addr in ["192.0.2.1", "198.51.100.7", "203.0.113.9"] {
            assert!(
                is_routable_v4(v4(addr)),
                "{addr} should be lenient-routable"
            );
            assert!(
                !is_globally_routable_v4(v4(addr)),
                "{addr} should fail the default check"
            );
        }
    }

    // -- the reject list ------------------------------------------------

    #[test]
    fn private_and_local_ranges_are_not_routable() {
        for addr in [
            "0.0.0.0",         // unspecified
            "127.0.0.1",       // loopback
            "169.254.1.1",     // link-local
            "255.255.255.255", // broadcast
            "224.0.0.1",       // multicast
            "10.0.0.1",        // RFC1918
            "172.16.0.1",      // RFC1918
            "192.168.1.10",    // RFC1918
            "100.64.0.1",      // RFC6598 CGNAT, low edge
            "100.127.255.254", // RFC6598 CGNAT, high edge
        ] {
            assert!(!is_routable_v4(v4(addr)), "{addr} should not be routable");
        }
    }

    #[test]
    fn cgnat_boundaries_are_exact() {
        // 100.64/10 is 100.64.0.0 – 100.127.255.255. One octet either side of
        // that window is ordinary public space.
        assert!(is_routable_v4(v4("100.63.255.255")));
        assert!(!is_routable_v4(v4("100.64.0.0")));
        assert!(!is_routable_v4(v4("100.127.255.255")));
        assert!(is_routable_v4(v4("100.128.0.0")));
    }

    #[test]
    fn ordinary_public_addresses_pass_both_checks() {
        for addr in ["18.219.43.67", "52.23.252.2", "8.8.8.8"] {
            assert!(is_routable_v4(v4(addr)));
            assert!(is_globally_routable_v4(v4(addr)));
        }
    }

    // -- multiaddr level ------------------------------------------------

    #[test]
    fn loopback_and_lan_addresses_are_not_announceable() {
        assert!(!is_announceable(&ma("/ip4/127.0.0.1/tcp/8080")));
        assert!(!is_announceable(&ma("/ip4/192.168.1.10/tcp/8080")));
        assert!(!is_announceable(&ma("/ip6/::1/tcp/8080")));
        assert!(!is_announceable(&ma("/ip4/0.0.0.0/tcp/8080")));
    }

    #[test]
    fn public_ipv6_is_announceable() {
        // 2001:db8::/32 is documentation space: lenient-only, like RFC5737.
        assert!(!is_announceable(&ma("/ip6/2001:db8::1/tcp/8080")));
        assert!(is_announceable_with(
            &ma("/ip6/2001:db8::1/tcp/8080"),
            false
        ));
        assert!(is_announceable(&ma("/ip6/2606:4700::1111/tcp/8080")));
    }

    // -- the IPv6 classifier ---------------------------------------------

    /// ULA is reserved, not LAN-private, and gets the same treatment as
    /// RFC2544 on the v4 side: lenient tier only.
    #[test]
    fn unique_local_addresses_are_lenient_only() {
        for addr in ["fd00::1", "fd7a:115c:a1e0::1", "fc00::1"] {
            assert!(
                is_routable_v6(v6(addr)),
                "{addr} should be lenient-routable"
            );
            assert!(!is_globally_routable_v6(v6(addr)));
            assert!(!is_announceable(&ma(&format!("/ip6/{addr}/tcp/8080"))));
            assert!(is_announceable_with(
                &ma(&format!("/ip6/{addr}/tcp/8080")),
                false
            ));
        }
    }

    #[test]
    fn the_v6_reject_list() {
        for addr in [
            "::",        // unspecified
            "::1",       // loopback
            "fe80::1",   // link-local
            "ff02::1",   // multicast
            "fec0::1",   // deprecated site-local
            "100::1",    // RFC6666 discard-only
            "::1.2.3.4", // deprecated IPv4-compatible
        ] {
            assert!(!is_routable_v6(v6(addr)), "{addr} should not be routable");
            assert!(!is_globally_routable_v6(v6(addr)));
        }
        assert!(!is_announceable(&ma("/ip6/fe80::1/tcp/8080")));
        assert!(!is_announceable(&ma("/ip6/ff02::1/tcp/8080")));
    }

    /// A mapped address is the v4 address it carries, or the v4 filters could
    /// be walked straight past by spelling the same address in v6.
    #[test]
    fn ipv4_mapped_addresses_are_classified_as_ipv4() {
        assert!(!is_routable_v6(v6("::ffff:10.0.0.1")));
        assert!(is_routable_v6(v6("::ffff:8.8.8.8")));
        assert!(is_globally_routable_v6(v6("::ffff:8.8.8.8")));
        assert!(!is_globally_routable_v6(v6("::ffff:198.18.0.20")));
    }

    #[test]
    fn documentation_and_benchmarking_ranges_are_lenient_only() {
        for addr in ["2001:db8::1", "3fff::1", "2001:2::1"] {
            assert!(
                is_routable_v6(v6(addr)),
                "{addr} should be lenient-routable"
            );
            assert!(!is_globally_routable_v6(v6(addr)));
        }
    }

    /// Teredo and 6to4 name a v4 endpoint wrapped in a v6 address, ORCHID an
    /// overlay; none is a host on the v6 internet.
    #[test]
    fn transition_ranges_are_not_routable() {
        for addr in ["2001::1", "2002:c000:204::1", "2001:10::1", "2001:20::1"] {
            assert!(!is_routable_v6(v6(addr)), "{addr}");
            assert!(!is_globally_routable_v6(v6(addr)), "{addr}");
        }
    }

    #[test]
    fn ordinary_global_v6_passes_both_checks() {
        assert!(is_routable_v6(v6("2606:4700::1111")));
        assert!(is_globally_routable_v6(v6("2606:4700::1111")));
    }

    #[test]
    fn a_mixed_v4_v6_address_is_rejected() {
        // Same rule as the v4 case: the unroutable half is a local interface
        // that leaked into the list, so the whole address is suspect.
        assert!(!is_announceable(&ma(
            "/ip4/1.2.3.4/tcp/8080/ip6/fe80::1/tcp/9"
        )));
    }

    // -- AddrPolicy -------------------------------------------------------

    #[test]
    fn a_v4_only_policy_rejects_every_v6_address() {
        let v4_only = AddrPolicy {
            strict: false,
            ipv6: false,
        };
        let global_v6 = ma("/ip6/2606:4700::1111/tcp/8080");
        assert!(!v4_only.announceable(&global_v6));
        assert!(!v4_only.dialable(&global_v6));
        assert!(!v4_only.dialable(&ma("/ip6/::1/tcp/8080")));

        // v4 is untouched, and loopback stays dialable — that is the whole
        // difference between the two questions.
        assert!(v4_only.announceable(&ma("/ip4/8.8.8.8/tcp/8080")));
        assert!(v4_only.dialable(&ma("/ip4/127.0.0.1/tcp/8080")));

        let dual = AddrPolicy {
            strict: false,
            ipv6: true,
        };
        assert!(dual.announceable(&global_v6));
        assert!(dual.dialable(&ma("/ip6/::1/tcp/8080")));
    }

    #[test]
    fn a_circuit_address_is_announceable_whatever_fronts_it() {
        // The relay was reached over a LAN; the reservation is still real and
        // the circuit address is still how peers get to us.
        let addr = ma(
            "/ip4/192.168.1.5/tcp/8080/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN/p2p-circuit",
        );
        assert!(is_announceable(&addr));
        assert!(
            is_announceable_with(&addr, true),
            "strict must not break it"
        );
        assert!(is_circuit(&addr));
    }

    // -- circuit addresses must keep the relay hop ------------------------
    //
    // Regression cover for the 2026-08-10 finding: a relay-only peer was
    // reachable from the Go p2pd path and undialable from the native one,
    // because `known_addresses` ran every address through `strip_p2p` and that
    // deleted the relay's peer id along with the destination's. rust-libp2p
    // then rejected the result with "Missing relay peer id."

    const RELAY: &str = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc";
    const DEST: &str = "12D3KooWLMizEbViSoL4WGJUMsLVRyLccyymosX36MDKdbYgGFzE";

    fn full_circuit() -> Multiaddr {
        ma(&format!(
            "/ip4/18.219.43.67/tcp/8000/p2p/{RELAY}/p2p-circuit/p2p/{DEST}"
        ))
    }

    #[test]
    fn strip_dest_p2p_keeps_the_relay_and_drops_the_destination() {
        assert_eq!(
            strip_dest_p2p(&full_circuit()).to_string(),
            format!("/ip4/18.219.43.67/tcp/8000/p2p/{RELAY}/p2p-circuit"),
        );
    }

    #[test]
    fn a_stripped_circuit_readdressed_to_its_destination_is_dialable() {
        // Exactly the round trip `known_addresses` -> caller performs: strip on
        // the way out, re-attach the destination on the way in. The relay hop
        // has to survive it, or the dial fails before it leaves the process.
        let round_tripped = strip_dest_p2p(&full_circuit())
            .with(Protocol::P2p(DEST.parse().expect("dest peer id")));
        assert_eq!(round_tripped, full_circuit());
        assert!(
            round_tripped
                .iter()
                .any(|p| matches!(p, Protocol::P2p(id) if id.to_string() == RELAY)),
            "the relay hop is what makes a circuit address dialable"
        );
    }

    #[test]
    fn the_old_strip_p2p_would_have_broken_the_circuit() {
        // Pins *why* `strip_dest_p2p` exists. `strip_p2p` is still correct for
        // a plain relay address (see `circuit_listen_addr`), so it stays — this
        // asserts the two are genuinely different on a circuit.
        let broken = strip_p2p(&full_circuit());
        assert_eq!(broken.to_string(), "/ip4/18.219.43.67/tcp/8000/p2p-circuit");
        assert!(
            !broken.iter().any(|p| matches!(p, Protocol::P2p(_))),
            "no relay named — this is the address rust-libp2p refuses"
        );
        assert_ne!(broken, strip_dest_p2p(&full_circuit()));
    }

    #[test]
    fn strip_dest_p2p_matches_strip_p2p_on_direct_addresses() {
        let direct = ma(&format!("/ip4/75.141.127.202/tcp/8080/p2p/{DEST}"));
        assert_eq!(strip_dest_p2p(&direct), strip_p2p(&direct));
        assert_eq!(
            strip_dest_p2p(&direct).to_string(),
            "/ip4/75.141.127.202/tcp/8080"
        );
    }

    #[test]
    fn dest_peer_id_reads_through_the_relay_not_the_relay_itself() {
        // `peer_id_from_multiaddr` returns the *first* /p2p, which on a circuit
        // is the relay. Filing a circuit under that key would leave the
        // destination with no route at all.
        assert_eq!(
            dest_peer_id(&full_circuit()).map(|p| p.to_string()),
            Some(DEST.to_string())
        );
        assert_eq!(
            peer_id_from_multiaddr(&full_circuit()).map(|p| p.to_string()),
            Some(RELAY.to_string()),
            "documents the trap dest_peer_id exists to avoid"
        );
    }

    #[test]
    fn dest_peer_id_is_none_when_a_circuit_names_no_destination() {
        // Our own reservation-listen address: a relay and a circuit, nobody on
        // the far end yet. Nothing to file it under.
        let listen = ma(&format!(
            "/ip4/18.219.43.67/tcp/8000/p2p/{RELAY}/p2p-circuit"
        ));
        assert_eq!(dest_peer_id(&listen), None);
    }

    #[test]
    fn one_circuit_per_relay_prefers_the_ip_form_and_keeps_direct_addrs() {
        let a = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc";
        let b = "Qmd3A8N5aQBATe2SYvNikaeCS9CAKN4E86jdCPacZ6RZJY";
        let dest = "12D3KooWLMizEbViSoL4WGJUMsLVRyLccyymosX36MDKdbYgGFzE";
        let input = vec![
            ma(&format!(
                "/dnsaddr/bootstrap.kwaai.ai/p2p/{a}/p2p-circuit/p2p/{dest}"
            )),
            ma("/ip4/203.0.113.9/tcp/8080"),
            ma(&format!(
                "/ip4/198.51.100.1/tcp/8000/p2p/{b}/p2p-circuit/p2p/{dest}"
            )),
            ma(&format!(
                "/ip4/198.51.100.2/tcp/8000/p2p/{a}/p2p-circuit/p2p/{dest}"
            )),
            ma(&format!(
                "/dnsaddr/bootstrap.kwaai.ai/p2p/{b}/p2p-circuit/p2p/{dest}"
            )),
            ma("/ip6/2001:db8::9/tcp/8080"),
        ];
        let kept: Vec<String> = one_circuit_per_relay(input, false)
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert_eq!(
            kept,
            vec![
                "/ip4/203.0.113.9/tcp/8080".to_string(),
                format!("/ip4/198.51.100.1/tcp/8000/p2p/{b}/p2p-circuit/p2p/{dest}"),
                format!("/ip4/198.51.100.2/tcp/8000/p2p/{a}/p2p-circuit/p2p/{dest}"),
                "/ip6/2001:db8::9/tcp/8080".to_string(),
            ]
        );
    }

    #[test]
    fn one_circuit_per_relay_keeps_a_dns_circuit_when_it_is_the_only_one() {
        let a = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc";
        let only = ma(&format!("/dnsaddr/bootstrap.kwaai.ai/p2p/{a}/p2p-circuit"));
        assert_eq!(one_circuit_per_relay(vec![only.clone()], false), vec![only]);
    }

    #[test]
    fn one_circuit_per_relay_skips_a_quic_circuit_this_swarm_cannot_dial() {
        let r = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc";
        let quic = ma(&format!(
            "/ip4/198.51.100.2/udp/4001/quic-v1/p2p/{r}/p2p-circuit"
        ));
        let dns = ma(&format!("/dnsaddr/bootstrap.kwaai.ai/p2p/{r}/p2p-circuit"));
        let both = vec![quic.clone(), dns.clone()];
        assert_eq!(one_circuit_per_relay(both.clone(), false), vec![dns]);
        assert_eq!(one_circuit_per_relay(both, true), vec![quic]);
    }

    #[test]
    fn one_circuit_per_relay_prefers_ipv4_tcp_then_dns_over_ipv6() {
        let r = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc";
        let v6 = ma(&format!("/ip6/2001:db8::2/tcp/4001/p2p/{r}/p2p-circuit"));
        let dns = ma(&format!("/dnsaddr/bootstrap.kwaai.ai/p2p/{r}/p2p-circuit"));
        let v4 = ma(&format!("/ip4/198.51.100.2/tcp/4001/p2p/{r}/p2p-circuit"));
        assert_eq!(
            one_circuit_per_relay(vec![v6.clone(), dns.clone()], true),
            vec![dns.clone()]
        );
        assert_eq!(
            one_circuit_per_relay(vec![v6, dns, v4.clone()], true),
            vec![v4]
        );
    }

    #[test]
    fn circuit_relay_is_the_hop_before_the_single_circuit() {
        let relay = PeerId::random();
        let dest = PeerId::random();
        let addr: Multiaddr =
            format!("/ip4/198.51.100.1/tcp/4001/p2p/{relay}/p2p-circuit/p2p/{dest}")
                .parse()
                .unwrap();
        assert_eq!(circuit_relay(&addr), Some(relay));
        assert!(is_dialable_shape(&addr));
    }

    #[test]
    fn a_circuit_naming_no_relay_is_not_dialable() {
        // The go-libp2p shorthand seen live on metro-win: rust-libp2p refuses
        // it with `Missing relay peer id.`, so it must never be served.
        let dest = PeerId::random();
        let addr: Multiaddr = format!("/ip4/198.51.100.1/tcp/4001/p2p-circuit/p2p/{dest}")
            .parse()
            .unwrap();
        assert_eq!(circuit_relay(&addr), None);
        assert!(!is_dialable_shape(&addr));
        assert!(
            is_announceable(&addr),
            "the announceable check alone lets it through"
        );
    }

    #[test]
    fn a_nested_circuit_is_not_dialable() {
        let a = PeerId::random();
        let b = PeerId::random();
        let addr: Multiaddr =
            format!("/ip4/198.51.100.1/tcp/4001/p2p/{a}/p2p-circuit/p2p/{b}/p2p-circuit")
                .parse()
                .unwrap();
        assert_eq!(circuit_relay(&addr), None);
        assert!(!is_dialable_shape(&addr));
    }

    #[test]
    fn a_direct_address_has_a_dialable_shape_and_no_relay() {
        let addr: Multiaddr = "/ip4/198.51.100.1/tcp/4001".parse().unwrap();
        assert_eq!(circuit_relay(&addr), None);
        assert!(is_dialable_shape(&addr));
    }

    #[test]
    fn dest_peer_id_on_a_direct_address_is_the_peer() {
        let direct = ma(&format!("/ip4/75.141.127.202/tcp/8080/p2p/{DEST}"));
        assert_eq!(
            dest_peer_id(&direct).map(|p| p.to_string()),
            Some(DEST.to_string())
        );
    }

    #[test]
    fn a_circuit_address_is_never_a_relay_candidate() {
        // `is_announceable` says yes to every circuit address by design; the
        // relay-candidate question is a different one and must say no.
        let circuit = ma(&format!(
            "/ip4/18.219.43.67/tcp/8000/p2p/{RELAY}/p2p-circuit"
        ));
        assert!(is_announceable(&circuit), "still announceable as our own");
        let lenient = AddrPolicy {
            strict: false,
            ipv6: true,
        };
        assert!(
            !lenient.relay_candidate(&circuit),
            "but useless as a relay we reserve on"
        );
        let direct = ma("/ip4/198.51.100.7/tcp/8080");
        assert!(lenient.relay_candidate(&direct));
        assert!(
            !lenient.relay_candidate(&ma("/ip4/192.168.1.7/tcp/8080")),
            "LAN-only relays are still rejected"
        );
    }

    #[test]
    fn a_v4_only_host_never_picks_a_v6_relay_address() {
        // The relay is fine; *we* cannot dial v6. Pinning its v6 address would
        // fail every reservation attempt, forever, on backoff.
        let v6 = ma("/ip6/2606:4700::1/tcp/8080");
        let v4 = ma("/ip4/1.1.1.1/tcp/8080");
        let v4_only = AddrPolicy {
            strict: true,
            ipv6: false,
        };
        assert!(!v4_only.relay_candidate(&v6));
        assert!(v4_only.relay_candidate(&v4));
        let dual = AddrPolicy {
            strict: true,
            ipv6: true,
        };
        assert!(dual.relay_candidate(&v6));
    }

    #[test]
    fn circuit_listen_addr_refuses_to_nest_circuits() {
        // The doubly-nested address that listen_on rejected forever.
        let relay: PeerId = RELAY.parse().unwrap();
        let already_circuit = ma("/ip4/18.219.43.67/tcp/8000/p2p-circuit");
        assert_eq!(circuit_listen_addr(&already_circuit, relay), None);

        let direct = ma("/ip4/18.219.43.67/tcp/8000");
        assert_eq!(
            circuit_listen_addr(&direct, relay).map(|a| a.to_string()),
            Some(format!(
                "/ip4/18.219.43.67/tcp/8000/p2p/{RELAY}/p2p-circuit"
            ))
        );
    }

    #[test]
    fn a_mixed_address_is_rejected() {
        // Routable and unroutable IPs in one address: the unroutable one is a
        // local interface that leaked in, so the whole address is suspect.
        assert!(!is_announceable(&ma(
            "/ip4/1.2.3.4/tcp/8080/ip4/127.0.0.1/tcp/9"
        )));
    }

    #[test]
    fn an_address_with_no_ip_component_is_not_announceable() {
        // A `/dns/` address has no IP to classify. Nothing here promotes it —
        // the reachability machine only ever sees IP addresses from identify.
        assert!(!is_announceable(&ma("/dns/bootstrap-1.kwaai.ai/tcp/8000")));
    }

    // -- helpers --------------------------------------------------------

    #[test]
    fn strips_the_p2p_component() {
        let addr = ma("/ip4/1.2.3.4/tcp/8000/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc");
        assert_eq!(strip_p2p(&addr).to_string(), "/ip4/1.2.3.4/tcp/8000");
    }

    #[test]
    fn extracts_peer_id_from_multiaddr() {
        let addr = ma(
            "/dns/bootstrap-1.kwaai.ai/tcp/8000/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc",
        );
        let peer = peer_id_from_multiaddr(&addr).expect("peer id present");
        assert_eq!(
            peer.to_base58(),
            "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc"
        );
        assert!(peer_id_from_multiaddr(&ma("/ip4/127.0.0.1/tcp/4001")).is_none());
    }

    #[test]
    fn builds_a_circuit_listen_address() {
        let relay: PeerId = "QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc"
            .parse()
            .unwrap();
        // The relay address arrives with a /p2p already attached; appending a
        // second one would produce an address that dials nowhere.
        let with_p2p =
            ma("/ip4/198.18.0.20/tcp/8080/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc");
        let listen = circuit_listen_addr(&with_p2p, relay).expect("a direct relay address builds");
        assert_eq!(
            listen.to_string(),
            "/ip4/198.18.0.20/tcp/8080/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc/p2p-circuit"
        );
        assert_eq!(
            listen
                .iter()
                .filter(|p| matches!(p, Protocol::P2p(_)))
                .count(),
            1,
            "exactly one /p2p component"
        );
        assert!(is_circuit(&listen));
    }

    // -- what the identify → kad filter admits ---------------------------

    /// The exact set `service.rs` applies to a peer's advertised listen
    /// addresses before storing them in the routing table.
    ///
    /// identify sends every address a peer is listening on and rust-libp2p
    /// filters none of it, so this is the only thing standing between the
    /// routing table and entries that cannot be dialed. Two of these are worse
    /// than merely useless: a peer's loopback resolves to *us*, so dialing it
    /// connects to ourselves and fails `WrongPeerId` — repeatedly, because kad
    /// keeps handing the entry back — and a LAN address from another subnet
    /// crowds out the circuit address that would have worked.
    #[test]
    fn identify_learned_addrs_admit_only_dialable_ones() {
        // Rejected: nothing outside the advertising peer's own host or LAN can
        // use these.
        assert!(!is_announceable_with(&ma("/ip4/127.0.0.1/tcp/8080"), false));
        assert!(!is_announceable_with(
            &ma("/ip4/192.168.1.10/tcp/8080"),
            false
        ));
        assert!(!is_announceable_with(&ma("/ip4/10.0.0.5/tcp/8080"), false));
        assert!(!is_announceable_with(
            &ma("/ip4/172.16.0.9/tcp/8080"),
            false
        ));
        assert!(!is_announceable_with(&ma("/ip6/::1/tcp/8080"), false));
        assert!(!is_announceable_with(
            &ma("/ip4/169.254.1.1/tcp/8080"),
            false
        ));
        assert!(!is_announceable_with(
            &ma("/ip4/100.64.0.1/tcp/8080"),
            false
        ));

        // Accepted: a real public address.
        assert!(is_announceable_with(
            &ma("/ip4/18.219.43.67/tcp/8080"),
            false
        ));

        // Accepted, and load-bearing: this is how a NATed peer says "reach me
        // through this relay". Filtering it out is what leaves two NATed peers
        // unable to connect while each sees the other in the DHT.
        let circuit = ma("/ip4/198.18.0.20/tcp/8080/p2p/\
             QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc/p2p-circuit");
        assert!(is_announceable_with(&circuit, false));
    }

    /// The identify filter follows the key: reserved space passes only when
    /// the operator has declared it routable.
    #[test]
    fn reserved_ranges_pass_the_identify_filter_only_when_lenient() {
        let reserved = ma("/ip4/198.18.0.20/tcp/8080");
        assert!(is_announceable_with(&reserved, false));
        assert!(!is_announceable_with(&reserved, true));
    }
}

/// This node's own addresses, so a behaviour never dials itself.
///
/// A peer may advertise an address that happens to be *ours* — most obviously
/// `127.0.0.1` on our own listen port, which peers do publish and which nothing
/// in libp2p filters. Dialing it connects us to ourselves, the handshake
/// reports the wrong peer ID, and the dial fails. That is not merely wasteful:
/// the failures feed the circuit breaker, and three in a row latch it against a
/// peer that is perfectly healthy, until the process restarts. See issue #108.
///
/// Filtering by *routability* would be wrong here — `is_routable_v4` rejects
/// loopback and RFC1918 alike, which would break both the local two-node test
/// topology and any two peers on the same LAN. The precise invariant is
/// narrower and exact: **do not dial an address that is one of ours.** A second
/// local node on a different port is still reachable, because its address is
/// not ours.
///
/// Addresses arrive concrete: listening on `0.0.0.0` makes the transport emit
/// one `NewListenAddr` per interface, including the loopback one, so exact
/// comparison is enough. `/p2p/…` is stripped from both sides before comparing,
/// since dial candidates often carry it and listen addresses do not.
///
/// Circuit addresses are out of scope on both sides: stripped of `/p2p` hops,
/// our own relay reservation and another peer's circuit through the same relay
/// are the same string, and a circuit can only ever reach the destination the
/// swarm appends to it.
#[derive(Debug, Default)]
pub struct OwnAddresses {
    addrs: HashSet<Multiaddr>,
}

impl OwnAddresses {
    /// Track our own listen and confirmed-external addresses. Call from every
    /// behaviour's `on_swarm_event`, before using [`Self::is_ours`].
    pub fn on_swarm_event(&mut self, event: &FromSwarm) {
        match event {
            FromSwarm::NewListenAddr(e) => self.insert(e.addr.clone()),
            FromSwarm::ExpiredListenAddr(e) => {
                self.addrs.remove(&strip_p2p(e.addr));
            }
            FromSwarm::ExternalAddrConfirmed(e) => self.insert(e.addr.clone()),
            FromSwarm::ExternalAddrExpired(e) => {
                self.addrs.remove(&strip_p2p(e.addr));
            }
            _ => {}
        }
    }

    /// Record one of our own addresses directly, for callers reading
    /// `listeners()` and `external_addresses()` off a swarm they already hold.
    pub fn insert(&mut self, addr: Multiaddr) {
        if is_circuit(&addr) {
            return;
        }
        self.addrs.insert(strip_p2p(&addr));
    }

    /// True when `addr` is one of ours and must not be dialed.
    pub fn is_ours(&self, addr: &Multiaddr) -> bool {
        !is_circuit(addr) && self.addrs.contains(&strip_p2p(addr))
    }

    /// Drop our own addresses from a set of dial candidates.
    pub fn reject_self<I>(&self, candidates: I) -> Vec<Multiaddr>
    where
        I: IntoIterator<Item = Multiaddr>,
    {
        candidates
            .into_iter()
            .filter(|a| !self.is_ours(a))
            .collect()
    }
}

#[cfg(test)]
mod own_addresses {
    use super::*;

    fn ma(s: &str) -> Multiaddr {
        s.parse().expect("test multiaddr")
    }

    fn with(addrs: &[&str]) -> OwnAddresses {
        let mut own = OwnAddresses::default();
        for a in addrs {
            own.addrs.insert(strip_p2p(&ma(a)));
        }
        own
    }

    // -- the bug in issue #108 -------------------------------------------

    #[test]
    fn our_own_loopback_listener_is_not_a_dial_candidate() {
        let own = with(&["/ip4/127.0.0.1/tcp/8080"]);
        assert!(own.is_ours(&ma("/ip4/127.0.0.1/tcp/8080")));
        assert!(own
            .reject_self(vec![ma("/ip4/127.0.0.1/tcp/8080")])
            .is_empty());
    }

    #[test]
    fn a_p2p_suffix_does_not_hide_our_own_address() {
        // Dial candidates learned from identify/DHT usually carry `/p2p/…`;
        // listen addresses do not. Both sides are stripped before comparing.
        let own = with(&["/ip4/127.0.0.1/tcp/8080"]);
        let candidate =
            ma("/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWLMizEbViSoL4WGJUMsLVRyLccyymosX36MDKdbYgGFzE");
        assert!(
            own.is_ours(&candidate),
            "the /p2p/ suffix must not defeat the check"
        );
    }

    // -- circuits: shared relays must not look like us ---------------------

    #[test]
    fn another_peers_circuit_through_our_relay_is_not_ours() {
        // Stripped of `/p2p` hops these two are the same string.
        let mut own = OwnAddresses::default();
        own.insert(ma(
            "/ip4/198.18.0.10/tcp/8000/p2p/12D3KooWLMizEbViSoL4WGJUMsLVRyLccyymosX36MDKdbYgGFzE/p2p-circuit",
        ));
        let x_via_same_relay = ma(
            "/ip4/198.18.0.10/tcp/8000/p2p/12D3KooWLMizEbViSoL4WGJUMsLVRyLccyymosX36MDKdbYgGFzE/p2p-circuit/p2p/12D3KooWSPadT7aj7Ff3Z9ZuY4qW3zjyj6BnWuq3Cz4nbbNxHi3h",
        );
        assert!(
            !own.is_ours(&x_via_same_relay),
            "a circuit names its destination; it cannot reach us under X's id"
        );
        assert_eq!(
            own.reject_self(vec![x_via_same_relay.clone()]),
            vec![x_via_same_relay]
        );
        assert!(own.addrs.is_empty(), "a reservation is not recorded at all");
    }

    // -- what a routability filter would have broken ----------------------

    #[test]
    fn another_local_node_on_a_different_port_is_still_dialable() {
        // The two-node local test topology. Rejecting loopback wholesale would
        // have broken this; rejecting only *our own* address does not.
        let own = with(&["/ip4/127.0.0.1/tcp/8080"]);
        let peer = ma("/ip4/127.0.0.1/tcp/8081");
        assert!(!own.is_ours(&peer));
        assert_eq!(own.reject_self(vec![peer.clone()]), vec![peer]);
    }

    #[test]
    fn a_lan_peer_is_still_dialable() {
        // `is_routable_v4` rejects RFC1918, so filtering by routability would
        // have stopped two peers on the same LAN from reaching each other.
        let own = with(&["/ip4/192.168.1.10/tcp/8080"]);
        let peer = ma("/ip4/192.168.1.11/tcp/8080");
        assert!(!own.is_ours(&peer));
        assert!(!is_routable_v4("192.168.1.11".parse().unwrap()));
    }

    #[test]
    fn only_the_exact_address_is_rejected() {
        let own = with(&["/ip4/127.0.0.1/tcp/8080"]);
        for other in [
            "/ip4/127.0.0.2/tcp/8080",
            "/ip4/127.0.0.1/udp/8080/quic-v1",
            "/ip4/10.0.0.5/tcp/8080",
        ] {
            assert!(!own.is_ours(&ma(other)), "{other} is not ours");
        }
    }

    // -- lifecycle --------------------------------------------------------

    #[test]
    fn an_expired_listener_stops_being_ours() {
        let mut own = with(&["/ip4/127.0.0.1/tcp/8080"]);
        let a = ma("/ip4/127.0.0.1/tcp/8080");
        assert!(own.is_ours(&a));
        own.addrs.remove(&strip_p2p(&a));
        assert!(
            !own.is_ours(&a),
            "a released port may legitimately belong to someone else later"
        );
    }

    #[test]
    fn nothing_is_ours_before_we_listen() {
        let own = OwnAddresses::default();
        assert!(!own.is_ours(&ma("/ip4/127.0.0.1/tcp/8080")));
        let c = vec![ma("/ip4/1.2.3.4/tcp/8080")];
        assert_eq!(
            own.reject_self(c.clone()),
            c,
            "an empty set filters nothing"
        );
    }
}
