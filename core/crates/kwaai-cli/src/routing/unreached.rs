//! The daemon's memory of peers a run failed to dial, so a dead peer costs
//! one dial, not one per run (#354). Losable by design, like the
//! conversation cache.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use libp2p::PeerId;

/// How long a failed dial counts against a peer. It must expire: a penalised
/// peer is only dialed again when nothing else serves its blocks, so without
/// a limit one that came back would stay sidelined for the daemon's lifetime.
const REMEMBER_FOR: Duration = Duration::from_secs(5 * 60);

/// Peers whose last dial failed, and when.
#[derive(Default)]
pub struct UnreachedPeers(Mutex<HashMap<PeerId, Instant>>);

impl UnreachedPeers {
    /// The peers a run starting at `now` should prefer to avoid.
    pub fn at(&self, now: Instant) -> HashSet<PeerId> {
        let mut peers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        peers.retain(|_, failed| now.duration_since(*failed) < REMEMBER_FOR);
        peers.keys().copied().collect()
    }

    /// Record what one pin's dials changed: `after` gained the peers that
    /// failed and lost the ones that answered. Only the difference is taken,
    /// so concurrent runs do not undo each other.
    pub fn record(&self, before: &HashSet<PeerId>, after: &HashSet<PeerId>, now: Instant) {
        let mut peers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for answered in before.difference(after) {
            peers.remove(answered);
        }
        for failed in after.difference(before) {
            peers.insert(*failed, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_dial_is_remembered_until_it_expires() {
        let (memory, dead) = (UnreachedPeers::default(), PeerId::random());
        let (none, one) = (HashSet::new(), HashSet::from([dead]));
        let t0 = Instant::now();
        memory.record(&none, &one, t0);
        assert_eq!(memory.at(t0 + REMEMBER_FOR / 2), one);
        assert_eq!(memory.at(t0 + REMEMBER_FOR), none, "it gets another try");
    }

    #[test]
    fn one_run_does_not_undo_what_another_learned() {
        let (memory, a, b) = (
            UnreachedPeers::default(),
            PeerId::random(),
            PeerId::random(),
        );
        let none = HashSet::new();
        let now = Instant::now();
        // Two runs start knowing nothing; each finds a different peer down.
        memory.record(&none, &HashSet::from([a]), now);
        memory.record(&none, &HashSet::from([b]), now);
        assert_eq!(memory.at(now), HashSet::from([a, b]));
        // A third dials `a`, which answers.
        memory.record(&HashSet::from([a, b]), &HashSet::from([b]), now);
        assert_eq!(memory.at(now), HashSet::from([b]));
    }
}
