//! Dial backoff bookkeeping: a negative cache of things whose dials failed.
//!
//! It is fed only by evidence about the thing it is keyed on, and consulted only
//! where that evidence applies, so there is no swarm-wide gate:
//!
//! - Per address, in [`crate::kad_dials`]: a kad walk dials a peer's direct
//!   addresses only, so a failed walk dial says those addresses did not answer.
//!   The next walk leaves them out, and is refused if nothing else is left.
//! - Per peer, in the service's routed path: a routed dial tries every address
//!   we know for the peer, and a lookup that finds no address says the DHT does
//!   not know it either. A backed-off peer gets one routed dial and one lookup
//!   per window, and a dial on any address the window has not tried. A peer we
//!   have connected to gets another lookup every [`LOOKUP_REARM`] while asked for.
//!
//! Dials of any other origin (LAN, kad's bucket liveness check, dial-on-demand
//! in the request behaviours, dcutr, the relay client) are neither refused nor
//! counted.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

use libp2p::core::transport::TransportError;
use libp2p::swarm::DialError;
use libp2p::Multiaddr;

/// First backoff for something we have connected to before.
pub const SEEN_BASE: Duration = Duration::from_secs(30);
/// First backoff for something we have never connected to: no evidence it exists.
pub const UNSEEN_BASE: Duration = Duration::from_secs(2 * 60);
/// Ceiling on any backoff.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// How long after a window's lookup a seen peer may have another, if still asked
/// for. Each lookup dials the peer's circuits, spending the relay's per-IP
/// circuit budget that every node behind one router shares; at 30 s a client
/// asking through a 10-minute outage was refused by the relay.
pub const LOOKUP_REARM: Duration = Duration::from_secs(2 * 60);
/// Keys tracked at once, per map; a memory bound, oldest out.
const MAX_TRACKED: usize = 4096;

/// What a failed dial says about its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Says nothing about the target (our own refusal, a dial condition, no addresses).
    Ignore,
    /// The target did not answer.
    Failed,
    /// A relay reported no reservation for the peer: it has most likely left.
    Gone,
}

/// What opened, or fell inside, a backoff window; it spends that window's one of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A dial failed.
    Dial,
    /// A DHT lookup found no address.
    Lookup,
}

/// Classify a whole dial. Gone only if every address said so. Any attempt that
/// says nothing about the peer (a relay's own refusal) makes the whole dial say
/// nothing: the peer's working path was never tested, and the direct addresses
/// beside a circuit are usually a NATed peer's LAN address or stale NAT port,
/// whose failure is no news. Wrong-peer answers are about the address.
///
/// An attempt our own host had no route for (`NetworkUnreachable`) was never
/// sent, so it is left out rather than silencing the dial: a node without IPv6
/// would otherwise never back off a peer that also advertises an IPv6 address.
/// A dial whose every attempt had no route (a local outage) says nothing.
pub fn classify(error: &DialError) -> Verdict {
    let DialError::Transport(attempts) = error else {
        return Verdict::Ignore;
    };
    let verdicts: Vec<Verdict> = attempts
        .iter()
        .filter(|(_, e)| !no_local_route(e))
        .map(|(_, e)| classify_attempt(e))
        .collect();
    if verdicts.is_empty() || verdicts.contains(&Verdict::Ignore) {
        Verdict::Ignore
    } else if verdicts.iter().all(|v| *v == Verdict::Gone) {
        Verdict::Gone
    } else {
        Verdict::Failed
    }
}

/// Each address a dial tried, with what its error says about it. Empty for
/// errors that name no address (refusals, dial conditions, wrong peer id).
pub fn attempt_verdicts(error: &DialError) -> Vec<(Multiaddr, Verdict)> {
    let DialError::Transport(attempts) = error else {
        return Vec::new();
    };
    attempts
        .iter()
        .map(|(addr, e)| (addr.clone(), classify_attempt(e)))
        .collect()
}

fn classify_attempt(error: &TransportError<std::io::Error>) -> Verdict {
    if no_local_route(error) {
        return Verdict::Ignore;
    }
    classify_text(&chain_text(error))
}

/// Whether the attempt failed because this host has no route to the address's
/// network (`ENETUNREACH`). That is about us, not the target. `HostUnreachable`
/// is not included: routers send it for real remote hosts that are down.
/// `io::Error::source` skips a custom error's own frame, so `get_ref` is
/// followed as well.
fn no_local_route(error: &TransportError<std::io::Error>) -> bool {
    let TransportError::Other(io) = error else {
        return false;
    };
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(io);
    while let Some(err) = cur {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::NetworkUnreachable {
                return true;
            }
            if let Some(inner) = io.get_ref() {
                cur = Some(inner);
                continue;
            }
        }
        cur = err.source();
    }
    false
}

/// One address's error, with its whole source chain.
fn chain_text(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(e) = source {
        text.push_str(": ");
        text.push_str(&e.to_string());
        source = e.source();
    }
    text
}

/// The relay errors are matched by display text because the transport stack
/// boxes them into `io::Error`. `the_matched_error_texts_are_pinned` fails on a
/// libp2p upgrade that rewords them, so the match is re-checked by hand.
fn classify_text(text: &str) -> Verdict {
    use libp2p::relay::{client::transport::Error, outbound::hop::ConnectError};
    if text.contains(&ConnectError::NoReservation.to_string()) {
        return Verdict::Gone;
    }
    let not_the_peer = [
        ConnectError::ResourceLimitExceeded.to_string(),
        ConnectError::PermissionDenied.to_string(),
        Error::ResponseFromBehaviourCanceled(futures::channel::oneshot::Canceled).to_string(),
    ];
    if not_the_peer.iter().any(|t| text.contains(t.as_str())) {
        Verdict::Ignore
    } else {
        Verdict::Failed
    }
}

#[derive(Debug, Clone)]
struct Entry {
    failures: u32,
    until: Instant,
    /// When this window's DHT lookup was last used.
    lookup_at: Option<Instant>,
    /// Whether this window's one dial has been used.
    dial_spent: bool,
}

/// The backoff bookkeeping for keys of type `K` (a peer id or an address), with
/// time passed in so it can be tested.
#[derive(Debug)]
pub struct DialBackoff<K> {
    entries: HashMap<K, Entry>,
    /// Keys we have held a connection to, with when it was last established.
    seen: HashMap<K, Instant>,
    /// Keys with a live connection: never in backoff.
    connected: HashMap<K, usize>,
}

impl<K> Default for DialBackoff<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            seen: HashMap::new(),
            connected: HashMap::new(),
        }
    }
}

impl<K: Hash + Eq + Clone> DialBackoff<K> {
    /// How long until `key` may be dialed again, if it is in backoff.
    pub fn remaining(&self, key: &K, now: Instant) -> Option<Duration> {
        if self.connected.contains_key(key) {
            return None;
        }
        let until = self.entries.get(key)?.until;
        (now < until).then(|| until - now)
    }

    /// Count a failure for `key`, returning the backoff it now serves. A failure
    /// inside a running window does not extend it; either way `cause` spends
    /// the window's dial or lookup.
    pub fn record_failure(
        &mut self,
        key: K,
        verdict: Verdict,
        cause: Cause,
        now: Instant,
    ) -> Duration {
        if verdict == Verdict::Ignore || self.connected.contains_key(&key) {
            return Duration::ZERO;
        }
        if let Some(entry) = self.entries.get_mut(&key).filter(|e| now < e.until) {
            entry.spend(cause, now);
            return entry.until - now;
        }
        let seen = self.seen.contains_key(&key);
        // A key quiet for a full cap past its last window starts the schedule over.
        let failures = match self.entries.get(&key) {
            Some(e) if now < e.until + MAX_BACKOFF => e.failures + 1,
            _ => 1,
        };
        let delay = backoff_for(failures, seen, verdict == Verdict::Gone);
        self.prune(now);
        let mut entry = Entry {
            failures,
            until: now + delay,
            lookup_at: None,
            dial_spent: false,
        };
        entry.spend(cause, now);
        self.entries.insert(key, entry);
        delay
    }

    /// Whether `key` may be dialed now: not in backoff, or its window's dial is unused.
    pub fn can_dial(&self, key: &K, now: Instant) -> bool {
        self.open_window(key, now).is_none_or(|e| !e.dial_spent)
    }

    /// Whether a lookup for `key` may run now: not in backoff, its window's lookup
    /// unused, or, for a key we have connected to, [`LOOKUP_REARM`] since the last.
    pub fn can_lookup(&self, key: &K, now: Instant) -> bool {
        match self.open_window(key, now).map(|e| e.lookup_at) {
            None | Some(None) => true,
            Some(Some(at)) => self.seen.contains_key(key) && now >= at + LOOKUP_REARM,
        }
    }

    /// Mark the running window's dial or lookup used; nothing outside a window.
    pub fn spend(&mut self, key: &K, cause: Cause, now: Instant) {
        if self.remaining(key, now).is_some() {
            if let Some(entry) = self.entries.get_mut(key) {
                entry.spend(cause, now);
            }
        }
    }

    fn open_window(&self, key: &K, now: Instant) -> Option<&Entry> {
        self.remaining(key, now)?;
        self.entries.get(key)
    }

    /// A connection to `key` was established: it is alive, forget its failures.
    /// Returns whether that ended a running backoff window early.
    pub fn on_connected(&mut self, key: K, now: Instant) -> bool {
        let cleared = self.remaining(&key, now).is_some();
        self.entries.remove(&key);
        *self.connected.entry(key.clone()).or_default() += 1;
        if self.seen.len() >= MAX_TRACKED && !self.seen.contains_key(&key) {
            evict_oldest(&mut self.seen);
        }
        self.seen.insert(key, now);
        cleared
    }

    /// One connection to `key` closed; call once per [`Self::on_connected`].
    pub fn on_closed(&mut self, key: &K) {
        if let Some(n) = self.connected.get_mut(key) {
            *n -= 1;
            if *n == 0 {
                self.connected.remove(key);
            }
        }
    }

    /// Drop entries whose backoff ended long enough ago that a new failure
    /// should start the schedule over, then hold the map under its cap.
    fn prune(&mut self, now: Instant) {
        if self.entries.len() < MAX_TRACKED {
            return;
        }
        self.entries
            .retain(|_, e| now.saturating_duration_since(e.until) < MAX_BACKOFF);
        while self.entries.len() >= MAX_TRACKED {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.until)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

impl Entry {
    fn spend(&mut self, cause: Cause, now: Instant) {
        match cause {
            Cause::Dial => self.dial_spent = true,
            Cause::Lookup => self.lookup_at = Some(now),
        }
    }
}

fn evict_oldest<K: Hash + Eq + Clone>(map: &mut HashMap<K, Instant>) {
    if let Some(oldest) = map
        .iter()
        .min_by_key(|(_, at)| **at)
        .map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
}

/// The backoff after `failures` consecutive failures. A relay's "no reservation"
/// sends a never-seen peer straight to the cap; a seen peer is likely restarting.
pub fn backoff_for(failures: u32, seen: bool, gone: bool) -> Duration {
    let base = if seen { SEEN_BASE } else { UNSEEN_BASE };
    let doublings = failures.saturating_sub(1).min(16);
    let delay = base.saturating_mul(1 << doublings).min(MAX_BACKOFF);
    if gone && !seen {
        MAX_BACKOFF
    } else {
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::relay::{client::transport::Error as RelayError, outbound::hop::ConnectError};
    use libp2p::swarm::ConnectionDenied;
    use libp2p::PeerId;

    fn peer() -> PeerId {
        PeerId::random()
    }

    fn attempt(
        addr: &str,
        inner: Box<dyn std::error::Error + Send + Sync>,
    ) -> (Multiaddr, TransportError<std::io::Error>) {
        (
            addr.parse().unwrap(),
            TransportError::Other(std::io::Error::other(inner)),
        )
    }

    fn relay(e: ConnectError) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(RelayError::Connect(e))
    }

    fn refused() -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
    }

    fn io_kind(kind: std::io::ErrorKind) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::from(kind))
    }

    const IPV6: &str = "/ip6/2001:db8::1/tcp/8000";
    const CIRCUIT_A: &str = "/ip4/198.51.100.1/tcp/8000/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN/p2p-circuit";
    const CIRCUIT_B: &str = "/ip4/198.51.100.2/tcp/8000/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN/p2p-circuit";
    const DIRECT: &str = "/ip4/198.51.100.3/tcp/8000";

    #[test]
    fn schedule_doubles_from_the_seen_base_to_the_cap() {
        assert_eq!(backoff_for(1, true, false), SEEN_BASE);
        assert_eq!(backoff_for(2, true, false), SEEN_BASE * 2);
        assert_eq!(backoff_for(3, true, false), SEEN_BASE * 4);
        assert_eq!(backoff_for(40, true, false), MAX_BACKOFF);
        assert_eq!(backoff_for(u32::MAX, false, false), MAX_BACKOFF);
    }

    #[test]
    fn a_never_seen_peer_starts_higher() {
        assert_eq!(backoff_for(1, false, false), UNSEEN_BASE);
        assert!(UNSEEN_BASE > SEEN_BASE);
    }

    #[test]
    fn gone_doubles_like_any_failure_for_a_seen_peer_and_caps_a_never_seen_one() {
        assert_eq!(backoff_for(1, true, true), SEEN_BASE);
        assert_eq!(backoff_for(3, true, true), SEEN_BASE * 4);
        assert_eq!(backoff_for(1, false, true), MAX_BACKOFF);
    }

    #[test]
    fn failures_back_off_and_expire() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        assert_eq!(b.remaining(&p, t0), None);

        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t0),
            UNSEEN_BASE
        );
        assert_eq!(b.remaining(&p, t0), Some(UNSEEN_BASE));
        assert_eq!(b.remaining(&p, t0 + UNSEEN_BASE), None);

        // The count survives expiry, so the next failure waits longer.
        let t1 = t0 + UNSEEN_BASE;
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t1),
            UNSEEN_BASE * 2
        );
    }

    #[test]
    fn a_failure_inside_the_window_does_not_extend_it() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        b.record_failure(p, Verdict::Failed, Cause::Dial, t0);
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(
            b.record_failure(p, Verdict::Gone, Cause::Dial, t1),
            UNSEEN_BASE - Duration::from_secs(10)
        );
        // Still the first failure: the next window doubles once, not twice.
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t0 + UNSEEN_BASE),
            UNSEEN_BASE * 2
        );
    }

    #[test]
    fn a_long_quiet_peer_starts_the_schedule_over() {
        let mut b = DialBackoff::default();
        let p = peer();
        let mut t = Instant::now();
        for _ in 0..8 {
            let d = b.record_failure(p, Verdict::Failed, Cause::Dial, t);
            t += d;
        }
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t),
            MAX_BACKOFF
        );
        let quiet = t + MAX_BACKOFF + MAX_BACKOFF;
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, quiet),
            UNSEEN_BASE
        );
    }

    #[test]
    fn a_window_opened_by_a_dial_has_spent_its_dial_but_not_its_lookup() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        assert!(
            b.can_dial(&p, t0) && b.can_lookup(&p, t0),
            "no window, no limit"
        );

        b.record_failure(p, Verdict::Failed, Cause::Dial, t0);
        assert!(
            !b.can_dial(&p, t0),
            "the dial that failed was the window's one"
        );
        assert!(
            b.can_lookup(&p, t0),
            "a peer that moved relays must stay findable"
        );
        b.spend(&p, Cause::Lookup, t0);
        assert!(!b.can_lookup(&p, t0), "one lookup per window");

        let t1 = t0 + UNSEEN_BASE;
        assert!(
            b.can_dial(&p, t1) && b.can_lookup(&p, t1),
            "a new window resets both"
        );
    }

    /// Fail `p` at the end of each window until one outlasts two re-arms;
    /// returns when that window opened.
    fn long_window(b: &mut DialBackoff<PeerId>, p: PeerId, mut t: Instant) -> Instant {
        loop {
            let delay = b.record_failure(p, Verdict::Failed, Cause::Dial, t);
            if delay > LOOKUP_REARM * 2 {
                return t;
            }
            t += delay;
        }
    }

    #[test]
    fn a_seen_peer_may_look_up_again_after_the_rearm() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        b.on_connected(p, t0);
        b.on_closed(&p);
        let t = long_window(&mut b, p, t0);
        b.spend(&p, Cause::Lookup, t);
        assert!(!b.can_lookup(&p, t + LOOKUP_REARM - Duration::from_secs(1)));
        assert!(
            b.can_lookup(&p, t + LOOKUP_REARM),
            "a restarted peer that moved relays is found within one re-arm"
        );
        assert!(
            b.remaining(&p, t + LOOKUP_REARM).is_some(),
            "still in the window"
        );
    }

    #[test]
    fn a_never_seen_peer_gets_one_lookup_per_window() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t = long_window(&mut b, p, Instant::now());
        b.spend(&p, Cause::Lookup, t);
        assert!(b.remaining(&p, t + LOOKUP_REARM).is_some());
        assert!(
            !b.can_lookup(&p, t + LOOKUP_REARM),
            "no evidence it exists: a stale record must not buy a lookup per re-arm"
        );
    }

    #[test]
    fn a_window_opened_by_a_lookup_still_offers_one_dial() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        b.record_failure(p, Verdict::Failed, Cause::Lookup, t0);
        assert!(!b.can_lookup(&p, t0));
        assert!(
            b.can_dial(&p, t0),
            "an address learned since may be dialed once"
        );
        // That dial failing inside the window spends it without extending the window.
        b.record_failure(p, Verdict::Failed, Cause::Dial, t0 + Duration::from_secs(1));
        assert!(!b.can_dial(&p, t0 + Duration::from_secs(1)));
        assert_eq!(b.remaining(&p, t0), Some(UNSEEN_BASE));
    }

    #[test]
    fn spending_outside_a_window_is_a_no_op() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        b.spend(&p, Cause::Dial, t0);
        assert!(b.can_dial(&p, t0));
        assert_eq!(b.remaining(&p, t0), None);
    }

    #[test]
    fn a_connection_clears_the_backoff_and_marks_the_peer_seen() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        assert!(!b.on_connected(p, t0), "no window to clear");
        b.on_closed(&p);
        b.record_failure(p, Verdict::Failed, Cause::Dial, t0);
        assert!(b.on_connected(p, t0), "the open window was cleared");
        assert_eq!(b.remaining(&p, t0), None);
        b.on_closed(&p);
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t0),
            SEEN_BASE
        );
    }

    #[test]
    fn a_connected_key_is_never_backed_off() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        b.on_connected(p, t0);
        b.on_connected(p, t0);
        assert_eq!(
            b.record_failure(p, Verdict::Gone, Cause::Dial, t0),
            Duration::ZERO
        );
        b.on_closed(&p);
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t0),
            Duration::ZERO,
            "one of two connections is still open"
        );
        b.on_closed(&p);
        assert_eq!(
            b.record_failure(p, Verdict::Failed, Cause::Dial, t0),
            SEEN_BASE
        );
    }

    #[test]
    fn keys_may_be_addresses() {
        let mut b = DialBackoff::default();
        let a: Multiaddr = DIRECT.parse().unwrap();
        let other: Multiaddr = "/ip4/198.51.100.4/tcp/8000".parse().unwrap();
        let t0 = Instant::now();
        b.record_failure(a.clone(), Verdict::Failed, Cause::Dial, t0);
        assert!(b.remaining(&a, t0).is_some());
        assert_eq!(b.remaining(&other, t0), None);
    }

    #[test]
    fn ignored_errors_leave_no_entry() {
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        assert_eq!(
            b.record_failure(p, Verdict::Ignore, Cause::Dial, t0),
            Duration::ZERO
        );
        assert_eq!(b.remaining(&p, t0), None);
    }

    #[test]
    fn classify_spots_a_missing_reservation_through_the_wrapping() {
        let gone =
            DialError::Transport(vec![attempt(CIRCUIT_A, relay(ConnectError::NoReservation))]);
        assert_eq!(classify(&gone), Verdict::Gone);
        let refused = DialError::Transport(vec![attempt(DIRECT, refused())]);
        assert_eq!(classify(&refused), Verdict::Failed);
    }

    #[test]
    fn gone_needs_every_address_to_say_so() {
        let mixed = DialError::Transport(vec![
            attempt(CIRCUIT_A, relay(ConnectError::NoReservation)),
            attempt(DIRECT, refused()),
        ]);
        assert_eq!(classify(&mixed), Verdict::Failed);
        let limited = DialError::Transport(vec![
            attempt(CIRCUIT_A, relay(ConnectError::NoReservation)),
            attempt(CIRCUIT_B, relay(ConnectError::ResourceLimitExceeded)),
        ]);
        assert_eq!(classify(&limited), Verdict::Ignore);
        let both = DialError::Transport(vec![
            attempt(CIRCUIT_A, relay(ConnectError::NoReservation)),
            attempt(CIRCUIT_B, relay(ConnectError::NoReservation)),
        ]);
        assert_eq!(classify(&both), Verdict::Gone);
    }

    #[test]
    fn a_relay_refusal_beside_a_failed_direct_address_says_nothing_about_the_peer() {
        let mixed = DialError::Transport(vec![
            attempt(DIRECT, refused()),
            attempt(CIRCUIT_A, relay(ConnectError::ResourceLimitExceeded)),
        ]);
        assert_eq!(classify(&mixed), Verdict::Ignore);
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        assert_eq!(
            b.record_failure(p, classify(&mixed), Cause::Dial, t0),
            Duration::ZERO
        );
        assert!(b.can_dial(&p, t0), "no window, so the dial is not spent");
        // Gone beside a failed direct address is still a failure, not Ignore.
        let gone_and_refused = DialError::Transport(vec![
            attempt(DIRECT, refused()),
            attempt(CIRCUIT_A, relay(ConnectError::NoReservation)),
        ]);
        assert_eq!(classify(&gone_and_refused), Verdict::Failed);
    }

    #[test]
    fn no_local_route_says_nothing_about_the_peer() {
        use std::io::ErrorKind::NetworkUnreachable;
        // A local outage: every attempt had no route.
        let outage = DialError::Transport(vec![
            attempt(DIRECT, io_kind(NetworkUnreachable)),
            attempt(IPV6, io_kind(NetworkUnreachable)),
        ]);
        assert_eq!(classify(&outage), Verdict::Ignore);
        assert_eq!(attempt_verdicts(&outage)[0].1, Verdict::Ignore);
        // As the OS reports it, a raw errno, not a constructed kind.
        #[cfg(target_os = "linux")]
        const ENETUNREACH: i32 = 101;
        // WSAENETUNREACH. Windows' error 51 is ERROR_REM_NOT_LIST, which is Uncategorized.
        #[cfg(windows)]
        const ENETUNREACH: i32 = 10051;
        #[cfg(not(any(target_os = "linux", windows)))]
        const ENETUNREACH: i32 = 51;
        let os = std::io::Error::from_raw_os_error(ENETUNREACH);
        assert_eq!(os.kind(), NetworkUnreachable, "{os}");
        let raw = DialError::Transport(vec![attempt(DIRECT, Box::new(os))]);
        assert_eq!(classify(&raw), Verdict::Ignore);
        let mut b = DialBackoff::default();
        let p = peer();
        let t0 = Instant::now();
        b.record_failure(p, classify(&outage), Cause::Dial, t0);
        assert_eq!(b.remaining(&p, t0), None, "an outage opens no window");
    }

    #[test]
    fn an_unroutable_address_does_not_silence_the_rest_of_the_dial() {
        use std::io::ErrorKind::NetworkUnreachable;
        // A node without IPv6 dialing a dual-stack peer that is down.
        let v6_and_refused = DialError::Transport(vec![
            attempt(IPV6, io_kind(NetworkUnreachable)),
            attempt(DIRECT, refused()),
        ]);
        assert_eq!(classify(&v6_and_refused), Verdict::Failed);
        let v6_and_gone = DialError::Transport(vec![
            attempt(IPV6, io_kind(NetworkUnreachable)),
            attempt(CIRCUIT_A, relay(ConnectError::NoReservation)),
        ]);
        assert_eq!(classify(&v6_and_gone), Verdict::Gone);
    }

    #[test]
    fn host_unreachable_still_counts_against_the_peer() {
        // Routers send this for real remote hosts that are down.
        let dial = DialError::Transport(vec![attempt(
            DIRECT,
            io_kind(std::io::ErrorKind::HostUnreachable),
        )]);
        assert_eq!(classify(&dial), Verdict::Failed);
    }

    #[test]
    fn each_attempt_gets_its_own_verdict() {
        let mixed = DialError::Transport(vec![
            attempt(CIRCUIT_A, relay(ConnectError::ResourceLimitExceeded)),
            attempt(DIRECT, refused()),
        ]);
        let verdicts = attempt_verdicts(&mixed);
        assert_eq!(verdicts.len(), 2);
        assert_eq!(verdicts[0].1, Verdict::Ignore);
        assert_eq!(verdicts[1], (DIRECT.parse().unwrap(), Verdict::Failed));
    }

    #[test]
    fn relay_side_refusals_do_not_count_against_the_destination() {
        for e in [
            relay(ConnectError::ResourceLimitExceeded),
            relay(ConnectError::PermissionDenied),
            Box::new(RelayError::ResponseFromBehaviourCanceled(
                futures::channel::oneshot::Canceled,
            )),
        ] {
            let text = e.to_string();
            let dial = DialError::Transport(vec![attempt(CIRCUIT_A, e)]);
            assert_eq!(classify(&dial), Verdict::Ignore, "{text}");
        }
    }

    /// `classify_text` matches these by display text. A libp2p upgrade that
    /// rewords one fails here, so the match (and the chain it reads through) is
    /// re-checked rather than silently misclassifying. Update the strings only
    /// after confirming the classifier still sees the new wording.
    #[test]
    fn the_matched_error_texts_are_pinned() {
        let pinned = [
            (
                ConnectError::NoReservation.to_string(),
                "Relay has no reservation for destination.",
            ),
            (
                ConnectError::ResourceLimitExceeded.to_string(),
                "Remote reported resource limit exceeded.",
            ),
            (
                ConnectError::PermissionDenied.to_string(),
                "Remote denied permission.",
            ),
            (
                RelayError::ResponseFromBehaviourCanceled(futures::channel::oneshot::Canceled)
                    .to_string(),
                "Response from behaviour was canceled",
            ),
        ];
        for (actual, expected) in pinned {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn classify_ignores_errors_that_say_nothing_about_the_peer() {
        assert_eq!(classify(&DialError::NoAddresses), Verdict::Ignore);
        assert_eq!(classify(&DialError::Aborted), Verdict::Ignore);
        let wrong = DialError::WrongPeerId {
            obtained: peer(),
            address: DIRECT.parse().unwrap(),
        };
        assert_eq!(classify(&wrong), Verdict::Ignore);
        let denied = DialError::Denied {
            cause: ConnectionDenied::new(std::io::Error::other("refused locally")),
        };
        assert_eq!(classify(&denied), Verdict::Ignore);
    }

    #[test]
    fn the_map_stays_bounded() {
        let mut b = DialBackoff::default();
        let t0 = Instant::now();
        for _ in 0..MAX_TRACKED + 10 {
            b.record_failure(peer(), Verdict::Failed, Cause::Dial, t0);
        }
        assert!(b.entries.len() <= MAX_TRACKED);
    }
}
