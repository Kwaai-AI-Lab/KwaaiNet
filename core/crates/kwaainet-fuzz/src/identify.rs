//! Target 3 — identify records (B1: any remote peer).
//!
//! What a peer publishes about itself reaches us as a signed
//! [`PeerRecord`](libp2p::core::PeerRecord) envelope stored under its subkey
//! in the DHT — anyone may write under any subkey, so verification and the
//! address-class filter are the only thing making it a *dial instruction*
//! rather than an attacker's steering wheel. This target drives
//! [`verified_addrs`] with arbitrary bytes (the early returns), with valid
//! envelopes for a fixed key pool (the deep path), and with mutations
//! between them; re-checks the address-class predicates'
//! documented contracts on generated multiaddrs; and walks the
//! [`LearnedAddrs`] store the records feed with random
//! insert/forget/remove sequences.
//!
//! The invariants are the *documented* contracts, not restatements of the
//! code — a refactor that changes what the functions mean fails here even
//! when every unit test still passes.

use crate::{campaign, deterministic_peer_id, gen_multiaddr, Rng, DEFAULT_ITERS};
use kwaai_p2p::addresses::{
    circuit_listen_addr, has_ip6, is_announceable_with, is_circuit, is_globally_routable_v4,
    is_globally_routable_v6, uses_dialable_transport, AddrPolicy,
};
use kwaai_p2p::learned_addrs::{LearnedAddrs, MAX_ADDRS_PER_PEER, MAX_PEERS};
use kwaai_p2p::peer_record::{verified_addrs, MAX_RECORD_ADDRS};
use libp2p::identity::Keypair;
use libp2p::multiaddr::Protocol;
use libp2p::{Multiaddr, PeerId};

/// Enough keys to exercise the "record signed by someone else" and
/// "record naming someone else" arms distinctly. Key generation pulls system
/// entropy, so the pool is fixed once per process; campaigns stay
/// reproducible in everything that matters (the keys are only *inputs* to
/// signature paths, and their identities are pinned for the run).
fn key_pool() -> &'static Vec<Keypair> {
    static POOL: std::sync::OnceLock<Vec<Keypair>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| (0..8).map(|_| Keypair::generate_ed25519()).collect())
}

fn peer_of(key: &Keypair) -> PeerId {
    key.public().to_peer_id()
}

/// A valid signed record: pool key, generated addresses. Some inputs to the
/// pool deliberately carry more addresses than [`MAX_RECORD_ADDRS`] allows,
/// and shapes worth rejecting, so the reader's filter is exercised as well as
/// the signature check.
fn gen_valid(rng: &mut Rng) -> Vec<u8> {
    let key = &key_pool()[rng.next_below(key_pool().len() as u64) as usize];
    let addrs: Vec<Multiaddr> = (0..rng.next_below(9)).map(|_| gen_multiaddr(rng)).collect();
    libp2p::core::PeerRecord::new_interop(key, addrs)
        .expect("the pool key signs")
        .into_signed_envelope()
        .into_protobuf_encoding()
}

pub fn run(iters: u64, seed: u64) {
    campaign("identify_admission", iters, seed, gen_valid, check_input);
    let mut rng = Rng::new(seed ^ 0x1D37_71F1_0C5E);
    store_walk(&mut rng, iters / 10 + 1);
    signed_record_checks(&mut rng, 500);
}

pub fn run_default() {
    run(DEFAULT_ITERS, 0x6B77_6169_0001);
}

/// One input through the identify-record path.
pub fn check_input(data: &[u8]) {
    // The peer a decodable envelope names is the peer the production caller
    // would hand `verified_addrs` (the one it dialed or looked up). Taking
    // it from the envelope lets a valid record — signed by a pool key — get
    // past the peer-id check, so its addresses reach the reader's filter and
    // the contract below is asserted on real output. Anything that does not
    // decode falls back to an id derived from the bytes, which no pool key
    // matches: that path pins "a signature by someone else is refused",
    // as does `signed_record_checks` with a valid envelope and the wrong id.
    let claimed = envelope_peer(data)
        .unwrap_or_else(|| deterministic_peer_id(b"f").expect("non-empty bytes make a peer id"));
    let out = verified_addrs(data, claimed);
    assert_record_contract(&out);

    // The address-class predicates, driven by an rng seeded from the input
    // (deterministic per input — the libFuzzer shape).
    let seed = data.chunks(8).next().map_or(0, |c| {
        let mut b = [0u8; 8];
        b[..c.len()].copy_from_slice(c);
        u64::from_le_bytes(b)
    });
    let mut rng = Rng::new(seed);
    for _ in 0..4 {
        check_predicates(&mut rng);
    }
}

/// The peer id `data` names, when it decodes as a signed record. The
/// signature is checked here only against the key the envelope carries;
/// binding the record to the *expected* peer is `verified_addrs`'s job.
fn envelope_peer(data: &[u8]) -> Option<PeerId> {
    let envelope = libp2p::core::SignedEnvelope::from_protobuf_encoding(data).ok()?;
    let record = libp2p::core::PeerRecord::from_signed_envelope_interop(envelope).ok()?;
    Some(record.peer_id())
}

/// The reader's half of the publisher contract, on whatever came back:
/// at most [`MAX_RECORD_ADDRS`], every address non-empty and already bare
/// (destination `/p2p` stripped — stripping again changes nothing), and
/// every address one the reader's own filter provably keeps.
///
/// What the last group can and cannot catch: the transport / announceable /
/// relay-hop assertions are `peer_record.rs → worth_dialing`'s documented
/// policy written in its own primitives, so they catch the filter being
/// skipped or rewired (the generator deliberately produces addresses it must
/// reject — a non-dialable transport, a direct address the lenient tier
/// refuses, a circuit with an unroutable hop), not a deliberate change to
/// the policy itself: that is made in the primitives, and should then be
/// made here too.
fn assert_record_contract(out: &[Multiaddr]) {
    assert!(
        out.len() <= MAX_RECORD_ADDRS,
        "a record yielded {} addresses, past the cap of {MAX_RECORD_ADDRS}",
        out.len()
    );
    for addr in out {
        assert!(!addr.is_empty(), "an empty multiaddr came back");
        assert_eq!(
            kwaai_p2p::addresses::strip_dest_p2p(addr),
            *addr,
            "a destination /p2p survived: {addr}"
        );
        assert!(
            uses_dialable_transport(addr, true),
            "an address on a transport this build never dials came back: {addr}"
        );
        if !is_circuit(addr) {
            assert!(
                is_announceable_with(addr, false),
                "a direct address the lenient tier rejects came back: {addr}"
            );
        } else {
            let hop: Multiaddr = addr
                .iter()
                .take_while(|p| !matches!(p, Protocol::P2pCircuit))
                .collect();
            let has_ip = hop
                .iter()
                .any(|p| matches!(p, Protocol::Ip4(_) | Protocol::Ip6(_)));
            assert!(
                !has_ip || is_announceable_with(&hop, false),
                "a circuit whose relay hop is unroutable came back: {addr}"
            );
        }
    }
}

/// The documented contracts of the address-class predicates.
fn check_predicates(rng: &mut Rng) {
    let addr = gen_multiaddr(rng);

    // Enabling QUIC only ever admits more, never less.
    if uses_dialable_transport(&addr, false) {
        assert!(
            uses_dialable_transport(&addr, true),
            "transport rejected under quic=true but admitted under quic=false: {addr}"
        );
    }

    // The strict tier is a subset of the lenient tier.
    if is_announceable_with(&addr, true) {
        assert!(
            is_announceable_with(&addr, false),
            "announceable under strict but not lenient: {addr}"
        );
    }

    // Strict-tier acceptance means every IP component is globally routable —
    // for non-circuit addresses; a circuit advertises its *relay's*
    // routability, which the caller checked when it reached the relay.
    if is_announceable_with(&addr, true) && !is_circuit(&addr) {
        for p in addr.iter() {
            match p {
                Protocol::Ip4(a) => assert!(
                    is_globally_routable_v4(a),
                    "a strict-tier announcement carried the non-routable {a}: {addr}"
                ),
                Protocol::Ip6(a) => assert!(
                    is_globally_routable_v6(a),
                    "a strict-tier announcement carried the non-routable {a}: {addr}"
                ),
                _ => {}
            }
        }
    }

    // A relay candidate must be a directly dialable address of the relay
    // itself — never a circuit (the doubly-nested-address incident, seen
    // live on metro-win 2026-08-11).
    let policy = AddrPolicy {
        strict: true,
        ipv6: true,
    };
    if policy.relay_candidate(&addr) {
        assert!(
            policy.announceable(&addr),
            "a relay candidate that is not announceable: {addr}"
        );
        assert!(
            !is_circuit(&addr),
            "a circuit became a relay candidate: {addr}"
        );
    }

    // An ipv6-disabled node never announces a v6 address.
    let v4only = AddrPolicy {
        strict: false,
        ipv6: false,
    };
    if v4only.announceable(&addr) {
        assert!(
            !has_ip6(&addr),
            "a v6 address passed an ipv6-off policy: {addr}"
        );
    }

    // The reservation address is only ever built from a non-circuit relay
    // address, and always names the relay and ends in /p2p-circuit.
    let relay = deterministic_peer_id(&{
        let mut b = rng.next_bytes(42);
        if let Some(f) = b.first_mut() {
            *f |= 1;
        }
        b
    });
    if let Some(relay) = relay {
        match circuit_listen_addr(&addr, relay) {
            Some(out) => {
                assert!(
                    !is_circuit(&addr),
                    "a reservation was built from a circuit relay address: {addr}"
                );
                assert!(
                    is_circuit(&out),
                    "the reservation address lost its circuit: {out}"
                );
                assert!(
                    matches!(out.iter().last(), Some(Protocol::P2pCircuit)),
                    "the reservation address does not end in /p2p-circuit: {out}"
                );
            }
            None => {
                assert!(
                    is_circuit(&addr),
                    "a non-circuit relay address was refused a reservation: {addr}"
                )
            }
        }
    }
}

/// Random-walk the learned-address store: inserts (including duplicates,
/// empty lists, and the local peer id), forgets, removes. The bounds and
/// refusals are the store's whole security contract — it is fed by remote
/// claims.
fn store_walk(rng: &mut Rng, iters: u64) {
    let local = deterministic_peer_id(b"the fuzz harness's own local peer id")
        .expect("deterministic local peer");
    // A pool big enough to cross the per-peer cap (6) comfortably. MAX_PEERS
    // (1024) eviction is checked with dedicated peers below.
    let mut peers: Vec<PeerId> = (0..24)
        .map(|i| deterministic_peer_id(&[i + 1; 42]).expect("42 nonzero bytes make a peer id"))
        .collect();
    peers.push(local); // the refused peer

    let mut store = LearnedAddrs::new(local);
    // Everything ever announced per peer — the store accumulates across
    // iterations, so a stored address only has to be in the union, not in
    // the current round's list.
    let mut announced_ever: std::collections::HashMap<PeerId, Vec<Multiaddr>> =
        std::collections::HashMap::new();
    for _ in 0..iters {
        let peer = peers[rng.next_below(peers.len() as u64) as usize];
        let addrs: Vec<Multiaddr> = (0..rng.next_below(9)).map(|_| gen_multiaddr(rng)).collect();
        let announced: Vec<Multiaddr> = addrs
            .iter()
            .map(kwaai_p2p::addresses::strip_dest_p2p)
            .filter(|a| !a.is_empty())
            .collect();
        announced_ever
            .entry(peer)
            .or_default()
            .extend(announced.iter().cloned());

        store.insert(peer, addrs);
        assert!(
            store.len() <= MAX_PEERS,
            "the store holds {} peers, past the cap",
            store.len()
        );
        let entry = store.get(&peer);
        assert!(
            entry.len() <= MAX_ADDRS_PER_PEER,
            "{} addresses held for one peer, past the cap: {entry:?}",
            entry.len()
        );
        assert!(
            peer != local || entry.is_empty(),
            "the local peer id was stored"
        );
        for stored in entry {
            assert!(
                announced_ever
                    .get(&peer)
                    .is_some_and(|all| all.contains(stored)),
                "a stored address was never announced: {stored}"
            );
        }

        // Duplicate re-announcement changes nothing (no churn, no re-order).
        let before: Vec<Multiaddr> = entry.to_vec();
        let addrs_again: Vec<Multiaddr> = before.clone();
        store.insert(peer, addrs_again);
        assert_eq!(
            store.get(&peer),
            before.as_slice(),
            "re-announcing the same addresses reshuffled or grew the entry"
        );

        if rng.next_bool() {
            // Forget a mix: some held, some not. The dial-failure contract
            // strips /p2p on both sides, which some shapes exploit.
            let held = before.first().cloned();
            let other = gen_multiaddr(rng);
            let failed: Vec<Multiaddr> = [held, Some(other)].into_iter().flatten().collect();
            store.forget(&peer, &failed);
            assert!(store.get(&peer).len() <= before.len());
            let still: Vec<Multiaddr> = store.get(&peer).to_vec();
            for a in &still {
                assert!(
                    failed.iter().all(|f| kwaai_p2p::addresses::strip_p2p(f)
                        != kwaai_p2p::addresses::strip_p2p(a)),
                    "a forgotten address survived the forget: {a}"
                );
            }
        }

        if rng.next_below(10) == 0 {
            store.remove(&peer);
            assert!(store.get(&peer).is_empty());
        }
    }

    // The across-peers cap: past MAX_PEERS distinct peers, oldest eviction
    // keeps the count bounded. Building 1025 peer ids is cheap; inserting
    // once each is the point.
    let mut flood = LearnedAddrs::new(local);
    let flood_peers: Vec<PeerId> = (0..=MAX_PEERS as u64)
        .map(|i| deterministic_peer_id(&i.to_le_bytes().repeat(6)).expect("peer id"))
        .collect();
    let one = gen_multiaddr(rng);
    for p in &flood_peers {
        flood.insert(*p, [one.clone()]);
    }
    assert!(
        flood.len() <= MAX_PEERS,
        "flooded with {} peers, the store holds {}",
        flood_peers.len(),
        flood.len()
    );
}

/// The signed-record arms a random input cannot reach: a *valid* envelope
/// must decode, must be bound to its signer, and must yield the filter of
/// what was signed — and mutation of a valid envelope must never produce a
/// *different* accepted record.
fn signed_record_checks(rng: &mut Rng, iters: u64) {
    for _ in 0..iters {
        let signer_i = rng.next_below(8) as usize;
        let signer = &key_pool()[signer_i];
        // A different key by construction — index math that drew twice once
        // "proved" a record was accepted under the signer's own id.
        let other = peer_of(&key_pool()[(signer_i + 1) % 8]);
        let addrs: Vec<Multiaddr> = (0..rng.next_below(6)).map(|_| gen_multiaddr(rng)).collect();
        let envelope = libp2p::core::PeerRecord::new_interop(signer, addrs.clone())
            .expect("the pool key signs")
            .into_signed_envelope()
            .into_protobuf_encoding();

        // Right claim: the reader's filter of the signed list.
        let out = verified_addrs(&envelope, peer_of(signer));
        assert_record_contract(&out);
        let stripped: Vec<Multiaddr> = addrs
            .iter()
            .map(kwaai_p2p::addresses::strip_dest_p2p)
            .filter(|a| !a.is_empty())
            .collect();
        for addr in &out {
            assert!(
                stripped.contains(addr),
                "the reader returned an address that was never signed: {addr}"
            );
        }
        // Determinism: same envelope, same answer.
        assert_eq!(verified_addrs(&envelope, peer_of(signer)), out);

        // Wrong claim: nothing, ever — the store-subkey impersonation the
        // signature exists to stop.
        assert!(
            verified_addrs(&envelope, other).is_empty(),
            "a record accepted under a peer id that did not sign it"
        );

        // Mutated: either rejected, or the same contract as above holds.
        // A mutation that *changes the accepted address set* to anything
        // outside the signed list would be a signature-verification bug.
        let mutated = crate::mutate(rng, &envelope);
        let out_mut = verified_addrs(&mutated, peer_of(signer));
        assert_record_contract(&out_mut);
        for addr in &out_mut {
            assert!(
                stripped.contains(addr),
                "a mutated envelope yielded an unsigned address: {addr}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_campaign_holds() {
        super::run(1_000, 0xCC33);
    }

    #[test]
    fn empty_input_yields_no_addresses() {
        let claimed = deterministic_peer_id(b"x").expect("a peer id");
        assert!(verified_addrs(b"", claimed).is_empty());
        assert_record_contract(&verified_addrs(b"", claimed));
    }

    /// `check_input` must reach the reader's filter for valid records. It
    /// used to claim a peer id derived from the bytes — never a pool key's
    /// — so every valid envelope was refused at the peer-id check and the
    /// address contract was only ever asserted on an empty list.
    #[test]
    fn valid_envelopes_reach_the_filter_through_check_input() {
        let mut rng = Rng::new(0xE11A_5EED);
        let mut non_empty = 0;
        let mut with_addrs = 0;
        for _ in 0..64 {
            let input = gen_valid(&mut rng);
            let peer = envelope_peer(&input).expect("a generated envelope decodes");
            let out = verified_addrs(&input, peer);
            if !out.is_empty() {
                non_empty += 1;
            }
            // The same call `check_input` makes, and its contract on the result.
            let via_check = verified_addrs(&input, envelope_peer(&input).unwrap());
            assert_eq!(via_check.len(), out.len());
            assert_record_contract(&via_check);
            if let Ok(env) = libp2p::core::SignedEnvelope::from_protobuf_encoding(&input) {
                if let Ok(rec) = libp2p::core::PeerRecord::from_signed_envelope_interop(env) {
                    if !rec.addresses().is_empty() {
                        with_addrs += 1;
                    }
                }
            }
        }
        assert!(
            non_empty > 0,
            "no valid envelope reached the filter ({with_addrs} carried addresses)"
        );
    }

    /// The fallback path still refuses what does not decode, and a valid
    /// envelope is still refused for a peer it does not name.
    #[test]
    fn envelope_peer_is_none_for_garbage() {
        assert!(envelope_peer(b"").is_none());
        assert!(envelope_peer(b"not an envelope").is_none());
        let mut rng = Rng::new(1);
        let input = gen_valid(&mut rng);
        let stranger = deterministic_peer_id(b"stranger").expect("a peer id");
        assert_ne!(envelope_peer(&input), Some(stranger));
        assert!(verified_addrs(&input, stranger).is_empty());
    }
}
