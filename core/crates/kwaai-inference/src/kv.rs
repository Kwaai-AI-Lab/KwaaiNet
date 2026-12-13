//! Cross-turn KV reuse: what a client expects a session to hold, and what a
//! server reports it holds. Both ride the inference wire as optional fields.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::debug;

/// The state a client last saw a session in; a server refuses a step that
/// carries one its session does not match (or cannot rewind to).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvExpect {
    pub len: u32,
    pub digest: [u8; 32],
}

/// A session's state after a step: positions held, the running digest of
/// everything it consumed, and the idle time left before it is evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvState {
    pub len: u32,
    pub digest: [u8; 32],
    pub expires_in_s: u32,
}

/// Refusal: the server holds no session with this id.
pub const KV_MISS: &str = "KV_MISS: no such session on this server";
/// Refusal: the session does not hold the expected length and digest.
pub const KV_MISMATCH: &str = "KV_MISMATCH: session does not hold the expected state";
/// In the refusal of a step the session's KV already holds. A client that
/// sees it knows this server ran the step, e.g. a resend after a lost reply.
pub const STEP_ALREADY_IN_KV: &str = "is already in this session's KV";

/// `shard.kv_idle_secs` when unset.
pub const DEFAULT_KV_IDLE_SECS: u64 = 600;
/// `shard.kv_max_sessions` when unset.
pub const DEFAULT_KV_MAX_SESSIONS: usize = 64;

/// The least a session must have been idle before the cap may evict it.
pub const EVICTION_GRACE_SECS: u64 = 300;

/// How long an idle session lives, and how many a shard holds at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvLimits {
    pub idle_secs: u64,
    pub max_sessions: usize,
}

impl Default for KvLimits {
    fn default() -> Self {
        Self {
            idle_secs: DEFAULT_KV_IDLE_SECS,
            max_sessions: DEFAULT_KV_MAX_SESSIONS,
        }
    }
}

/// What one step brings to a session's ledger.
#[derive(Debug, Clone, Copy, Default)]
pub struct KvStep {
    pub expect: Option<KvExpect>,
    /// SHA-256 of the step's input payload bytes.
    pub input: [u8; 32],
}

impl KvStep {
    pub fn new(expect: Option<KvExpect>, payload: &[u8]) -> Self {
        Self {
            expect,
            input: Sha256::digest(payload).into(),
        }
    }
}

/// A session's running digest, with a checkpoint at every step boundary so
/// the session can be verified, or rewound, at any of them.
#[derive(Debug, Clone)]
pub struct KvLedger {
    /// `(position, digest)`, ascending; the first is `(0, d0)`.
    checkpoints: Vec<(u32, [u8; 32])>,
    last_access: Instant,
}

impl KvLedger {
    pub fn new(session_id: u64, start_block: u32, end_block: u32) -> Self {
        let mut h = Sha256::new();
        h.update(b"kwaai-kv/1");
        h.update(session_id.to_le_bytes());
        h.update(start_block.to_le_bytes());
        h.update(end_block.to_le_bytes());
        Self {
            checkpoints: vec![(0, h.finalize().into())],
            last_access: Instant::now(),
        }
    }

    /// Positions held: where the next step must start.
    pub fn next_pos(&self) -> u32 {
        self.checkpoints.last().map_or(0, |c| c.0)
    }

    pub fn digest(&self) -> [u8; 32] {
        self.checkpoints.last().map_or([0; 32], |c| c.1)
    }

    /// The digest at step boundary `pos`, if there is one.
    pub fn at(&self, pos: u32) -> Option<[u8; 32]> {
        self.checkpoints
            .binary_search_by_key(&pos, |c| c.0)
            .ok()
            .map(|i| self.checkpoints[i].1)
    }

    /// Drop every checkpoint past `pos`, which must be one.
    pub fn rewind(&mut self, pos: u32) {
        let keep = self.checkpoints.partition_point(|c| c.0 <= pos);
        self.checkpoints.truncate(keep.max(1));
    }

    /// Fold a step in and mark the session used.
    pub fn fold(&mut self, seq_pos: u32, seq_len: u32, input: &[u8; 32]) {
        let mut h = Sha256::new();
        h.update(self.digest());
        h.update(seq_pos.to_le_bytes());
        h.update(seq_len.to_le_bytes());
        h.update(input);
        self.checkpoints
            .push((seq_pos + seq_len, h.finalize().into()));
        self.last_access = Instant::now();
    }

    pub fn idle(&self) -> Duration {
        self.last_access.elapsed()
    }

    pub fn last_access(&self) -> Instant {
        self.last_access
    }

    /// What the server reports after a step; the TTL restarts on every step.
    pub fn state(&self, limits: &KvLimits) -> KvState {
        KvState {
            len: self.next_pos(),
            digest: self.digest(),
            expires_in_s: u32::try_from(limits.idle_secs).unwrap_or(u32::MAX),
        }
    }
}

/// How a step lands on a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvPlan {
    /// No session yet: start one.
    Create,
    /// Append to the session as it is.
    Continue,
    /// Truncate the session to this many positions first.
    Rewind(u32),
}

/// Why a step was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvRefusal {
    Miss { seq_pos: u32 },
    Mismatch { len: u32, held: u32 },
    AlreadyHeld { seq_pos: u32, next: u32 },
    PastEnd { seq_pos: u32, next: u32 },
    Overflow { seq_pos: u32, seq_len: u32 },
}

impl std::fmt::Display for KvRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Miss { seq_pos } => write!(f, "{KV_MISS} (step at position {seq_pos})"),
            Self::Mismatch { len, held } => {
                write!(f, "{KV_MISMATCH} (expected at {len}, holds {held})")
            }
            Self::AlreadyHeld { seq_pos, next } => write!(
                f,
                "step at position {seq_pos} {STEP_ALREADY_IN_KV} (next is {next})"
            ),
            Self::PastEnd { seq_pos, next } => write!(
                f,
                "step at position {seq_pos} is past the end of this session's KV (next is {next})"
            ),
            Self::Overflow { seq_pos, seq_len } => {
                write!(f, "seq_pos {seq_pos} + seq_len {seq_len} overflows u32")
            }
        }
    }
}

impl std::error::Error for KvRefusal {}

/// Decide how a step lands on the session `held`, before touching anything,
/// so a refused step leaves the session exactly as it was.
pub fn plan_step(
    held: Option<&KvLedger>,
    seq_pos: u32,
    seq_len: u32,
    expect: Option<&KvExpect>,
) -> Result<KvPlan, KvRefusal> {
    if seq_pos.checked_add(seq_len).is_none() {
        return Err(KvRefusal::Overflow { seq_pos, seq_len });
    }
    let Some(l) = held else {
        // A continuation on a session this server never held (or lost)
        // would run on an empty cache.
        return match expect {
            None if seq_pos == 0 => Ok(KvPlan::Create),
            _ => Err(KvRefusal::Miss { seq_pos }),
        };
    };
    let (plan, next) = match expect {
        Some(e) => {
            // Position 0's digest is derivable by every hop on the path, so
            // an expectation there proves nothing: never rewind to empty.
            if e.len == 0 || l.at(e.len) != Some(e.digest) {
                return Err(KvRefusal::Mismatch {
                    len: e.len,
                    held: l.next_pos(),
                });
            }
            let plan = if e.len < l.next_pos() {
                KvPlan::Rewind(e.len)
            } else {
                KvPlan::Continue
            };
            (plan, e.len)
        }
        None => (KvPlan::Continue, l.next_pos()),
    };
    match seq_pos.cmp(&next) {
        std::cmp::Ordering::Less => Err(KvRefusal::AlreadyHeld { seq_pos, next }),
        std::cmp::Ordering::Greater => Err(KvRefusal::PastEnd { seq_pos, next }),
        std::cmp::Ordering::Equal => Ok(plan),
    }
}

/// A session whose ledger a [`KvTable`] can read.
pub trait KvSession {
    fn ledger(&self) -> &KvLedger;
}

/// A shard's sessions, bounded by [`KvLimits`].
#[derive(Debug)]
pub struct KvTable<S> {
    sessions: HashMap<u64, S>,
    limits: KvLimits,
}

impl<S: KvSession> Default for KvTable<S> {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            limits: KvLimits::default(),
        }
    }
}

impl<S: KvSession> KvTable<S> {
    pub fn limits(&self) -> KvLimits {
        self.limits
    }
    pub fn set_limits(&mut self, limits: KvLimits) {
        self.limits = limits;
    }
    pub fn len(&self) -> usize {
        self.sessions.len()
    }
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
    pub fn get(&self, id: u64) -> Option<&S> {
        self.sessions.get(&id)
    }
    pub fn get_mut(&mut self, id: u64) -> Option<&mut S> {
        self.sessions.get_mut(&id)
    }
    pub fn remove(&mut self, id: u64) -> Option<S> {
        self.sessions.remove(&id)
    }

    /// Insert, evicting the least recently used sessions to stay under the
    /// cap. The cap is soft: only a session idle past the grace is evicted.
    pub fn insert(&mut self, id: u64, s: S) {
        self.insert_at(id, s, Instant::now());
    }

    fn insert_at(&mut self, id: u64, s: S, now: Instant) {
        // A hop sits idle while the others compute its run's step, and one
        // prefill there has been measured at minutes: as long as a hop deadline.
        let grace = Duration::from_secs(self.limits.idle_secs.min(EVICTION_GRACE_SECS));
        self.sessions.remove(&id);
        while self.sessions.len() >= self.limits.max_sessions.max(1) {
            let lru = self
                .sessions
                .iter()
                .filter(|(_, s)| now.saturating_duration_since(s.ledger().last_access()) >= grace)
                .min_by_key(|(_, s)| s.ledger().last_access())
                .map(|(id, _)| *id);
            match lru {
                Some(id) => {
                    self.sessions.remove(&id);
                    debug!(
                        "KV: evicted session {id} at the {}-session cap",
                        self.limits.max_sessions
                    );
                }
                None => break,
            }
        }
        self.sessions.insert(id, s);
    }

    /// Evict sessions idle past the limit; returns how many went.
    pub fn gc(&mut self) -> usize {
        let before = self.sessions.len();
        let idle = Duration::from_secs(self.limits.idle_secs);
        self.sessions.retain(|_, s| s.ledger().idle() < idle);
        before - self.sessions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct S(KvLedger);
    impl KvSession for S {
        fn ledger(&self) -> &KvLedger {
            &self.0
        }
    }

    fn ledger_after(steps: &[(u32, u32, u8)]) -> KvLedger {
        let mut l = KvLedger::new(7, 8, 16);
        for &(pos, len, b) in steps {
            l.fold(pos, len, &[b; 32]);
        }
        l
    }

    fn expect(l: &KvLedger) -> KvExpect {
        KvExpect {
            len: l.next_pos(),
            digest: l.digest(),
        }
    }

    #[test]
    fn the_digest_chain_is_deterministic_and_binds_every_input() {
        let a = ledger_after(&[(0, 5, 1), (5, 1, 2)]);
        let b = ledger_after(&[(0, 5, 1), (5, 1, 2)]);
        assert_eq!(a.digest(), b.digest());
        assert_eq!(a.next_pos(), 6);
        assert_ne!(a.digest(), ledger_after(&[(0, 5, 1), (5, 1, 3)]).digest());
        assert_ne!(a.at(0), KvLedger::new(8, 8, 16).at(0), "session id");
        assert_ne!(a.at(0), KvLedger::new(7, 0, 16).at(0), "block range");
        assert_eq!(a.at(5), ledger_after(&[(0, 5, 1)]).at(5));
        assert_eq!(a.at(3), None, "no checkpoint inside a step");
    }

    #[test]
    fn rewinding_to_a_checkpoint_restores_its_len_and_digest() {
        let five = ledger_after(&[(0, 5, 1)]);
        let mut l = ledger_after(&[(0, 5, 1), (5, 1, 2), (6, 1, 3)]);
        let plan = plan_step(Some(&l), 5, 2, Some(&expect(&five))).unwrap();
        assert_eq!(plan, KvPlan::Rewind(5));
        l.rewind(5);
        assert_eq!((l.next_pos(), l.digest()), (5, five.digest()));
        assert_eq!(l.at(6), None);
        l.rewind(0);
        assert_eq!(l.next_pos(), 0);
        assert_eq!(l.digest(), KvLedger::new(7, 8, 16).digest());
    }

    #[test]
    fn a_wrong_expectation_is_a_mismatch() {
        let l = ledger_after(&[(0, 5, 1), (5, 1, 2)]);
        let mut e = expect(&l);
        e.digest[0] ^= 1;
        let r = plan_step(Some(&l), 6, 1, Some(&e)).unwrap_err();
        assert!(r.to_string().contains(KV_MISMATCH), "{r}");
        let between = KvExpect {
            len: 3,
            digest: l.digest(),
        };
        assert!(matches!(
            plan_step(Some(&l), 3, 1, Some(&between)),
            Err(KvRefusal::Mismatch { .. })
        ));
        // Past the end: no checkpoint there either.
        let ahead = KvExpect {
            len: 9,
            digest: l.digest(),
        };
        assert!(matches!(
            plan_step(Some(&l), 9, 1, Some(&ahead)),
            Err(KvRefusal::Mismatch { .. })
        ));
    }

    #[test]
    fn a_matching_expectation_still_needs_a_contiguous_step() {
        let l = ledger_after(&[(0, 5, 1)]);
        assert_eq!(
            plan_step(Some(&l), 5, 1, Some(&expect(&l))),
            Ok(KvPlan::Continue)
        );
        assert!(matches!(
            plan_step(Some(&l), 6, 1, Some(&expect(&l))),
            Err(KvRefusal::PastEnd { .. })
        ));
        let r = plan_step(Some(&l), 4, 1, None).unwrap_err();
        assert!(r.to_string().contains(STEP_ALREADY_IN_KV), "{r}");
    }

    /// The seed digest is public to the path: it cannot rewind a session.
    #[test]
    fn an_expectation_at_position_zero_is_refused() {
        let mut l = ledger_after(&[(0, 5, 1)]);
        let seed = KvExpect {
            len: 0,
            digest: l.at(0).unwrap(),
        };
        assert_eq!(
            plan_step(Some(&l), 0, 5, Some(&seed)),
            Err(KvRefusal::Mismatch { len: 0, held: 5 })
        );
        l.rewind(0);
        assert!(matches!(
            plan_step(Some(&l), 0, 5, Some(&seed)),
            Err(KvRefusal::Mismatch { .. })
        ));
    }

    #[test]
    fn an_unknown_session_is_a_miss_past_position_zero() {
        assert_eq!(plan_step(None, 0, 5, None), Ok(KvPlan::Create));
        let r = plan_step(None, 5, 1, None).unwrap_err();
        assert!(r.to_string().contains(KV_MISS), "{r}");
        let e = KvExpect {
            len: 0,
            digest: [0; 32],
        };
        assert_eq!(
            plan_step(None, 0, 5, Some(&e)),
            Err(KvRefusal::Miss { seq_pos: 0 })
        );
        assert!(matches!(
            plan_step(None, u32::MAX, 2, None),
            Err(KvRefusal::Overflow { .. })
        ));
    }

    #[test]
    fn the_table_evicts_the_least_recently_used_at_its_cap() {
        let mut t = KvTable::default();
        t.set_limits(KvLimits {
            idle_secs: 600,
            max_sessions: 2,
        });
        t.insert(1, S(KvLedger::new(1, 0, 1)));
        std::thread::sleep(Duration::from_millis(2));
        t.insert(2, S(KvLedger::new(2, 0, 1)));
        std::thread::sleep(Duration::from_millis(2));
        t.get_mut(1).unwrap().0.fold(0, 1, &[0; 32]);
        let later = Instant::now() + Duration::from_secs(EVICTION_GRACE_SECS);
        t.insert_at(3, S(KvLedger::new(3, 0, 1)), later);
        assert_eq!(t.len(), 2);
        assert!(t.get(2).is_none(), "2 was least recently used");
        assert!(t.get(1).is_some() && t.get(3).is_some());
        // Re-inserting a held id does not evict another.
        let one = t.remove(1).unwrap();
        t.insert_at(1, one, later);
        assert!(t.get(3).is_some());
    }

    /// A session whose run is still in flight is never evicted for room:
    /// the newcomer is admitted over the cap instead.
    #[test]
    fn the_cap_evicts_only_sessions_idle_past_the_grace() {
        let mut t = KvTable::default();
        t.set_limits(KvLimits {
            idle_secs: 600,
            max_sessions: 2,
        });
        t.insert(1, S(KvLedger::new(1, 0, 1)));
        t.insert(2, S(KvLedger::new(2, 0, 1)));
        let now = Instant::now();
        t.insert_at(3, S(KvLedger::new(3, 0, 1)), now);
        assert_eq!(t.len(), 3, "every session is live");
        let later = now + Duration::from_secs(EVICTION_GRACE_SECS + 1);
        t.get_mut(3).unwrap().0.last_access = later;
        t.insert_at(4, S(KvLedger::new(4, 0, 1)), later);
        assert_eq!(t.len(), 2, "1 and 2 were idle past the grace");
        assert!(t.get(3).is_some() && t.get(4).is_some());
    }

    #[test]
    fn gc_honours_the_idle_limit() {
        let mut t = KvTable::default();
        t.insert(1, S(KvLedger::new(1, 0, 1)));
        assert_eq!(t.gc(), 0);
        t.set_limits(KvLimits {
            idle_secs: 0,
            max_sessions: 64,
        });
        assert_eq!(t.gc(), 1);
        assert!(t.is_empty());
    }

    #[test]
    fn state_reports_the_idle_limit_as_expiry() {
        let l = ledger_after(&[(0, 5, 1)]);
        let s = l.state(&KvLimits {
            idle_secs: 30,
            max_sessions: 1,
        });
        assert_eq!((s.len, s.digest, s.expires_in_s), (5, l.digest(), 30));
    }
}
