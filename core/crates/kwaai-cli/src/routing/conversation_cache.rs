//! The originator's memory of each conversation's route and session, so a
//! chat turn sends only what its hops do not already hold (#339). Losable by
//! design: a miss, an expiry or a daemon restart means a full prefill.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kwaai_inference::kv::KvExpect;
use libp2p::PeerId;

use super::{HopKv, RouteMode, StepKv};
use crate::shard_cmd::BlockServerEntry;

/// Conversations remembered per daemon; the least recently used goes first.
pub const MAX_CONVERSATIONS: usize = 64;
/// Fewer reusable tokens than this are not worth the cached route's risk.
pub const MIN_REUSE_TOKENS: usize = 64;
/// An entry this close to its earliest hop expiry counts as expired.
const EXPIRY_MARGIN: Duration = Duration::from_secs(5);

/// Mirrors `kwaai.v1.ConversationCache.State`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheState {
    None,
    Hit,
    Partial,
    Miss,
    Expired,
}

/// What a turn did with the cache; one at the decision, one before `Done`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheReport {
    pub conversation_id: String,
    pub state: CacheState,
    pub cached_tokens: u32,
    pub reused_tokens: u32,
    pub prefill_tokens: u32,
    pub expires_at_unix_ms: Option<i64>,
    pub miss_reason: Option<String>,
}

/// One hop's confirmed session states, ascending by position.
#[derive(Debug, Clone)]
pub struct HopCache {
    pub peer_id: PeerId,
    pub start_block: usize,
    pub checkpoints: Vec<(u32, [u8; 32])>,
    pub expires_at: Option<Instant>,
}

impl HopCache {
    fn digest_at(&self, pos: u32) -> Option<[u8; 32]> {
        self.checkpoints
            .binary_search_by_key(&pos, |(p, _)| *p)
            .ok()
            .map(|i| self.checkpoints[i].1)
    }
}

/// A conversation's session as its last turn left it.
#[derive(Debug, Clone)]
pub struct ConvEntry {
    pub model: String,
    pub mode: RouteMode,
    pub session_id: u64,
    pub path: Vec<BlockServerEntry>,
    /// Tokens every hop holds: the prompt plus each sampled token fed back.
    pub fed: Vec<u32>,
    pub hops: Vec<HopCache>,
}

impl ConvEntry {
    /// The earliest hop expiry: past it, some hop has likely dropped the session.
    pub fn expires_at(&self) -> Option<Instant> {
        self.hops.iter().filter_map(|h| h.expires_at).min()
    }

    /// The longest prefix of `tokens` every hop can be rewound to, leaving at
    /// least one token to send; 0 when there is none.
    pub fn resume_point(&self, tokens: &[u32]) -> usize {
        let lcp = self
            .fed
            .iter()
            .zip(tokens)
            .take_while(|(a, b)| a == b)
            .count();
        let limit = lcp.min(tokens.len().saturating_sub(1)) as u32;
        let Some(first) = self.hops.first() else {
            return 0;
        };
        first
            .checkpoints
            .iter()
            .rev()
            .map(|(p, _)| *p)
            .filter(|p| *p <= limit)
            .find(|p| self.hops.iter().all(|h| h.digest_at(*p).is_some()))
            .unwrap_or(0) as usize
    }
}

/// How a turn starts, from [`decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub state: CacheState,
    /// Where to resume; set only for `Hit` and `Partial`.
    pub resume_at: Option<usize>,
    pub cached_tokens: usize,
    pub miss_reason: Option<String>,
}

/// Whether a turn over `tokens` can resume `entry`'s session, and where.
pub fn decide(
    entry: Option<&ConvEntry>,
    model: &str,
    mode: RouteMode,
    tokens: &[u32],
    now: Instant,
) -> Decision {
    let miss = |state, cached, why: String| Decision {
        state,
        resume_at: None,
        cached_tokens: cached,
        miss_reason: Some(why),
    };
    let Some(e) = entry else {
        return Decision {
            state: CacheState::None,
            resume_at: None,
            cached_tokens: 0,
            miss_reason: None,
        };
    };
    let cached = e.fed.len();
    if e.model != model || e.mode != mode {
        return miss(
            CacheState::Miss,
            cached,
            "model or route mode changed".into(),
        );
    }
    // Dialing a path whose sessions are gone can cost a dial timeout per hop.
    match e.expires_at() {
        Some(t) if t > now + EXPIRY_MARGIN => {}
        _ => return miss(CacheState::Expired, cached, "hop cache expired".into()),
    }
    let at = e.resume_point(tokens);
    if at < MIN_REUSE_TOKENS || at * 2 < cached {
        return miss(
            CacheState::Miss,
            cached,
            format!("only {at} of {cached} cached tokens reusable"),
        );
    }
    Decision {
        state: if at == cached {
            CacheState::Hit
        } else {
            CacheState::Partial
        },
        resume_at: Some(at),
        cached_tokens: cached,
        miss_reason: None,
    }
}

/// What this turn has confirmed every hop holds, kept current step by step.
#[derive(Debug)]
pub struct TurnLedger {
    session_id: u64,
    path: Vec<BlockServerEntry>,
    fed: Vec<u32>,
    hops: Vec<HopCache>,
    /// What each hop must prove on the next step; only a resume sets it.
    expect: Vec<(PeerId, usize, KvExpect)>,
    /// Cleared once any hop fails to report its state.
    cacheable: bool,
}

impl TurnLedger {
    /// A new session on `path`, holding nothing yet.
    pub fn fresh(session_id: u64, path: &[BlockServerEntry]) -> Self {
        let hops = path
            .iter()
            .map(|e| HopCache {
                peer_id: e.peer_id,
                start_block: e.start_block,
                checkpoints: Vec::new(),
                expires_at: None,
            })
            .collect();
        Self {
            session_id,
            path: path.to_vec(),
            fed: Vec::new(),
            hops,
            expect: Vec::new(),
            cacheable: true,
        }
    }

    /// `entry` rewound to `at`; `None` unless every hop has a checkpoint there.
    /// The first step then carries each hop's own state at `at`.
    pub fn resumed(entry: ConvEntry, at: usize) -> Option<Self> {
        let len = at as u32;
        let expect = entry
            .hops
            .iter()
            .map(|h| {
                Some((
                    h.peer_id,
                    h.start_block,
                    KvExpect {
                        len,
                        digest: h.digest_at(len)?,
                    },
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let mut hops = entry.hops;
        for h in &mut hops {
            h.checkpoints.retain(|(p, _)| *p <= len);
        }
        let mut fed = entry.fed;
        fed.truncate(at);
        Some(Self {
            session_id: entry.session_id,
            path: entry.path,
            fed,
            hops,
            expect,
            cacheable: true,
        })
    }

    /// The bookkeeping for the next step: expectations go on the first only.
    pub fn step_kv(&mut self) -> StepKv {
        StepKv {
            expect: std::mem::take(&mut self.expect),
            reported: Vec::new(),
        }
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn path(&self) -> &[BlockServerEntry] {
        &self.path
    }

    #[cfg(test)]
    pub fn fed_len(&self) -> usize {
        self.fed.len()
    }

    /// Record that `sent` reached every hop at `seq_pos`, with what each
    /// reported. A hop without a matching state makes the turn uncacheable.
    pub fn record(&mut self, seq_pos: usize, sent: &[u32], reports: &[HopKv], now: Instant) {
        if seq_pos != self.fed.len() {
            self.cacheable = false;
        }
        self.fed.extend_from_slice(sent);
        let end = self.fed.len() as u32;
        for h in &mut self.hops {
            let kv = reports
                .iter()
                .find(|r| r.peer_id == h.peer_id && r.start_block == h.start_block)
                .and_then(|r| r.kv);
            match kv {
                Some(kv) if kv.len == end => {
                    h.checkpoints.push((kv.len, kv.digest));
                    h.expires_at = Some(now + Duration::from_secs(kv.expires_in_s.into()));
                }
                _ => self.cacheable = false,
            }
        }
    }

    /// The entry the next turn resumes from; `None` if it cannot.
    pub fn into_entry(self, model: &str, mode: RouteMode) -> Option<ConvEntry> {
        (self.cacheable && !self.fed.is_empty()).then(|| ConvEntry {
            model: model.to_string(),
            mode,
            session_id: self.session_id,
            path: self.path,
            fed: self.fed,
            hops: self.hops,
        })
    }
}

/// An [`Instant`] as wall-clock milliseconds since the epoch.
pub fn unix_ms(at: Instant, now: Instant) -> i64 {
    let wall = SystemTime::now();
    let wall = if at >= now {
        wall + (at - now)
    } else {
        wall - (now - at)
    };
    wall.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Entries by conversation id, each stamped with the tick it was stored at.
type Lru = (u64, HashMap<String, (u64, ConvEntry)>);

/// Every conversation this daemon remembers, LRU-capped.
pub struct ConversationCache {
    cap: usize,
    inner: Mutex<Lru>,
}

impl Default for ConversationCache {
    fn default() -> Self {
        Self::with_capacity(MAX_CONVERSATIONS)
    }
}

impl ConversationCache {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            cap,
            inner: Mutex::new((0, HashMap::new())),
        }
    }

    /// Remove and return `id`'s entry: a turn owns its session while it
    /// runs, so a concurrent turn on the same conversation starts fresh.
    pub fn take(&self, id: &str) -> Option<ConvEntry> {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.1.remove(id).map(|(_, e)| e)
    }

    pub fn put(&self, id: &str, entry: ConvEntry) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.0 += 1;
        let tick = g.0;
        g.1.insert(id.to_string(), (tick, entry));
        while g.1.len() > self.cap {
            let Some(oldest) =
                g.1.iter()
                    .min_by_key(|(_, (t, _))| *t)
                    .map(|(k, _)| k.clone())
            else {
                break;
            };
            g.1.remove(&oldest);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().unwrap().1.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kwaai_inference::kv::KvState;

    fn server(peer: PeerId, start: usize, end: usize) -> BlockServerEntry {
        BlockServerEntry {
            peer_id: peer,
            start_block: start,
            end_block: end,
            public_name: format!("hop{start}"),
            throughput: 0.0,
            trust_score: None,
            lease_v1: false,
            dial_addrs: vec![],
        }
    }

    fn digest(peer: &PeerId, pos: u32) -> [u8; 32] {
        let mut d = [0u8; 32];
        d[..4].copy_from_slice(&pos.to_le_bytes());
        d[4] = peer.to_bytes()[6];
        d
    }

    fn reports(path: &[BlockServerEntry], len: u32) -> Vec<HopKv> {
        path.iter()
            .map(|e| HopKv {
                peer_id: e.peer_id,
                start_block: e.start_block,
                kv: Some(KvState {
                    len,
                    digest: digest(&e.peer_id, len),
                    expires_in_s: 600,
                }),
            })
            .collect()
    }

    fn path() -> Vec<BlockServerEntry> {
        vec![
            server(PeerId::random(), 0, 16),
            server(PeerId::random(), 16, 32),
        ]
    }

    /// A turn that prefilled `prompt` in `chunk`-sized steps, then decoded `gen`.
    fn turn(path: &[BlockServerEntry], prompt: &[u32], chunk: usize, gen: &[u32]) -> ConvEntry {
        let now = Instant::now();
        let mut l = TurnLedger::fresh(9, path);
        for c in prompt.chunks(chunk) {
            let pos = l.fed_len();
            l.record(pos, c, &reports(path, (pos + c.len()) as u32), now);
        }
        for t in gen {
            let pos = l.fed_len();
            l.record(pos, &[*t], &reports(path, pos as u32 + 1), now);
        }
        l.into_entry("m", RouteMode::Star).unwrap()
    }

    #[test]
    fn the_resume_point_rounds_down_to_a_checkpoint_every_hop_holds() {
        let p = path();
        let prompt: Vec<u32> = (0..300).collect();
        let e = turn(&p, &prompt, 128, &[]); // checkpoints 128, 256, 300
        let mut next = prompt.clone();
        next.extend([7, 8]);
        assert_eq!(e.resume_point(&next), 300);
        // Diverging at 280 rounds down to 256.
        let mut edited = prompt.clone();
        edited[280] = 9999;
        assert_eq!(e.resume_point(&edited), 256);
        // A checkpoint one hop lacks is no checkpoint.
        let mut e2 = e.clone();
        e2.hops[1].checkpoints.retain(|(p, _)| *p != 256);
        assert_eq!(e2.resume_point(&edited), 128);
    }

    /// At least one token must go out to get logits back.
    #[test]
    fn the_resume_point_leaves_a_token_to_send() {
        let p = path();
        let prompt: Vec<u32> = (0..300).collect();
        let e = turn(&p, &prompt, 100, &[]); // checkpoints 100, 200, 300
        assert_eq!(e.resume_point(&prompt), 200, "the same tokens again");
        assert_eq!(e.resume_point(&prompt[..250]), 200);
        assert_eq!(e.resume_point(&[]), 0);
    }

    #[test]
    fn decide_names_each_state() {
        let p = path();
        let prompt: Vec<u32> = (0..200).collect();
        let e = turn(&p, &prompt, 100, &[500, 501]); // fed 202
        let now = Instant::now();
        let mut next: Vec<u32> = e.fed.clone();
        next.extend([1, 2, 3]);

        let d = decide(None, "m", RouteMode::Star, &next, now);
        assert_eq!(
            (d.state, d.resume_at, d.miss_reason),
            (CacheState::None, None, None)
        );

        let d = decide(Some(&e), "m", RouteMode::Star, &next, now);
        assert_eq!(
            (d.state, d.resume_at, d.cached_tokens),
            (CacheState::Hit, Some(202), 202)
        );

        // A regenerated answer diverges at 201: rewind to the checkpoint at 201.
        let mut regen = e.fed.clone();
        regen[201] = 9;
        let d = decide(Some(&e), "m", RouteMode::Star, &regen, now);
        assert_eq!((d.state, d.resume_at), (CacheState::Partial, Some(201)));

        let d = decide(Some(&e), "other", RouteMode::Star, &next, now);
        assert_eq!(d.state, CacheState::Miss);
        let d = decide(Some(&e), "m", RouteMode::Chain, &next, now);
        assert_eq!(d.state, CacheState::Miss);

        // Under MIN_REUSE_TOKENS, or under half of what is cached.
        let d = decide(Some(&e), "m", RouteMode::Star, &[0, 1, 2], now);
        assert_eq!(d.state, CacheState::Miss);
        let mut short = prompt[..100].to_vec();
        short.push(4242);
        let d = decide(Some(&e), "m", RouteMode::Star, &short, now);
        assert_eq!(
            (d.state, d.resume_at),
            (CacheState::Miss, None),
            "100 < 202/2"
        );

        let later = now + Duration::from_secs(598);
        let d = decide(Some(&e), "m", RouteMode::Star, &next, later);
        assert_eq!(d.state, CacheState::Expired);
    }

    #[test]
    fn a_hop_without_kv_makes_the_turn_uncacheable() {
        let p = path();
        let mut l = TurnLedger::fresh(1, &p);
        let mut r = reports(&p, 3);
        r[1].kv = None;
        l.record(0, &[1, 2, 3], &r, Instant::now());
        assert!(l.into_entry("m", RouteMode::Star).is_none());
        // A length the hop did not hold is the same.
        let mut l = TurnLedger::fresh(1, &p);
        l.record(0, &[1, 2, 3], &reports(&p, 4), Instant::now());
        assert!(l.into_entry("m", RouteMode::Star).is_none());
    }

    #[test]
    fn a_resumed_ledger_forgets_what_lies_past_the_rewind() {
        let p = path();
        let e = turn(&p, &(0..200).collect::<Vec<_>>(), 100, &[500, 501]);
        assert!(
            TurnLedger::resumed(e.clone(), 150).is_none(),
            "no checkpoint at 150"
        );
        let mut l = TurnLedger::resumed(e, 201).unwrap();
        assert_eq!(l.fed_len(), 201);
        assert!(l
            .hops
            .iter()
            .all(|h| h.checkpoints.last().unwrap().0 == 201));
        // Each hop is held to its own digest, on the first step only.
        let kv = l.step_kv();
        assert_eq!(kv.expect.len(), 2);
        for e in &p {
            let ex = kv.expect_for(&e.peer_id, e.start_block).unwrap();
            assert_eq!((ex.len, ex.digest), (201, digest(&e.peer_id, 201)));
        }
        assert!(kv.expect_for(&p[0].peer_id, 16).is_none(), "wrong range");
        assert!(l.step_kv().expect.is_empty());
        assert!(TurnLedger::fresh(1, &p).step_kv().expect.is_empty());
    }

    #[test]
    fn the_cache_evicts_the_least_recently_stored() {
        let p = path();
        let e = turn(&p, &[1, 2, 3], 3, &[]);
        let c = ConversationCache::with_capacity(2);
        c.put("a", e.clone());
        c.put("b", e.clone());
        c.put("a", e.clone()); // refreshes a
        c.put("c", e.clone());
        assert_eq!(c.len(), 2);
        assert!(c.take("b").is_none());
        assert!(c.take("a").is_some());
        assert!(c.take("a").is_none(), "take removes");
        assert!(c.take("c").is_some());
    }

    /// A server session honouring the #339 contract: a checkpoint per step,
    /// rewind on `expect_kv`, refusal on anything it does not hold.
    struct FakeHop {
        entry: BlockServerEntry,
        checkpoints: Vec<(u32, [u8; 32])>,
    }

    impl FakeHop {
        fn next_pos(&self) -> u32 {
            self.checkpoints.last().map_or(0, |c| c.0)
        }

        fn step(
            &mut self,
            pos: u32,
            tokens: &[u32],
            expect: Option<KvExpect>,
        ) -> Result<HopKv, String> {
            use kwaai_inference::kv::{KV_MISMATCH, KV_MISS};
            use std::hash::{Hash, Hasher};
            if let Some(e) = expect {
                if self.checkpoints.is_empty() {
                    return Err(KV_MISS.into());
                }
                let at = self
                    .checkpoints
                    .iter()
                    .position(|c| *c == (e.len, e.digest));
                let at = at.ok_or_else(|| KV_MISMATCH.to_string())?;
                self.checkpoints.truncate(at + 1);
            }
            if pos != self.next_pos() {
                return Err(KV_MISS.into());
            }
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (self.checkpoints.last().map(|c| c.1), pos, tokens).hash(&mut h);
            let mut digest = [0u8; 32];
            digest[..8].copy_from_slice(&h.finish().to_le_bytes());
            let len = pos + tokens.len() as u32;
            self.checkpoints.push((len, digest));
            Ok(HopKv {
                peer_id: self.entry.peer_id,
                start_block: self.entry.start_block,
                kv: Some(KvState {
                    len,
                    digest,
                    expires_in_s: 600,
                }),
            })
        }
    }

    /// One turn over `hops` the way `run_streaming_inner` drives it; returns
    /// the tokens sent, or the first refusal.
    fn drive(
        hops: &mut [FakeHop],
        cur: &mut crate::shard_cmd::PrefillCursor,
        ledger: &mut TurnLedger,
        sampled: &[u32],
    ) -> Result<usize, String> {
        let mut sent = 0;
        let mut sampled = sampled.iter();
        loop {
            let step = cur.step();
            let mut kv = ledger.step_kv();
            for h in hops.iter_mut() {
                let ex = kv.expect_for(&h.entry.peer_id, h.entry.start_block);
                let r = h.step(cur.seq_pos as u32, &step, ex)?;
                kv.reported.push(r);
            }
            ledger.record(cur.seq_pos, &step, &kv.reported, Instant::now());
            sent += step.len();
            if cur.advance(step.len()) {
                match sampled.next() {
                    // The last sample ends the turn without being fed.
                    Some(t) if !sampled.as_slice().is_empty() => cur.push(*t),
                    _ => return Ok(sent),
                }
            }
        }
    }

    #[test]
    fn later_turns_send_only_what_the_hops_lack() {
        use crate::shard_cmd::PrefillCursor;
        let p = path();
        let mut hops: Vec<FakeHop> = p
            .iter()
            .map(|e| FakeHop {
                entry: e.clone(),
                checkpoints: vec![],
            })
            .collect();
        let cache = ConversationCache::default();
        let prompt: Vec<u32> = (0..200).collect();
        let turn = |tokens: &[u32]| {
            let e = cache.take("c");
            let d = decide(e.as_ref(), "m", RouteMode::Star, tokens, Instant::now());
            (d, e)
        };

        // Turn 1: nothing cached, the whole prompt goes out in chunks.
        let (d, _) = turn(&prompt);
        assert_eq!(d.state, CacheState::None);
        let mut cur = PrefillCursor::new(prompt.clone(), 7, 64);
        let mut ledger = TurnLedger::fresh(7, &p);
        assert_eq!(
            drive(&mut hops, &mut cur, &mut ledger, &[900, 901, 902]).unwrap(),
            202
        );
        cache.put("c", ledger.into_entry("m", RouteMode::Star).unwrap());

        // Turn 2: the transcript plus a new message; only the new part goes out.
        let mut t2 = prompt.clone();
        t2.extend([900, 901, 902, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        let (d, e) = turn(&t2);
        assert_eq!((d.state, d.resume_at), (CacheState::Hit, Some(202)));
        let mut ledger = TurnLedger::resumed(e.unwrap(), 202).unwrap();
        let mut cur = PrefillCursor::resume(t2.clone(), ledger.session_id, 202, 64);
        assert_eq!(
            drive(&mut hops, &mut cur, &mut ledger, &[700, 701]).unwrap(),
            12
        );
        assert!(hops.iter().all(|h| h.next_pos() == 214));
        cache.put("c", ledger.into_entry("m", RouteMode::Star).unwrap());

        // Regenerate turn 2's answer: a token must go out, so every hop
        // rewinds from 214 to the last checkpoint before 213.
        let (d, e) = turn(&t2);
        assert_eq!((d.state, d.resume_at), (CacheState::Partial, Some(202)));
        let mut ledger = TurnLedger::resumed(e.unwrap(), 202).unwrap();
        let mut cur = PrefillCursor::resume(t2.clone(), ledger.session_id, 202, 64);
        assert_eq!(drive(&mut hops, &mut cur, &mut ledger, &[800]).unwrap(), 11);
        assert!(hops.iter().all(|h| h.next_pos() == 213));
        cache.put("c", ledger.into_entry("m", RouteMode::Star).unwrap());

        // A hop that restarted refuses, and the refusal reads as a cache fallback.
        hops[1].checkpoints.clear();
        let (d, e) = turn(&t2);
        assert_eq!(d.state, CacheState::Partial);
        let at = d.resume_at.unwrap();
        let mut ledger = TurnLedger::resumed(e.unwrap(), at).unwrap();
        let mut cur = PrefillCursor::resume(t2.clone(), ledger.session_id, at, 64);
        let err = drive(&mut hops, &mut cur, &mut ledger, &[1]).unwrap_err();
        assert_eq!(super::super::hop::kv_refusal(&err), Some("KV_MISS"));
    }

    #[test]
    fn unix_ms_moves_with_the_instant() {
        let now = Instant::now();
        let a = unix_ms(now, now);
        let b = unix_ms(now + Duration::from_secs(10), now);
        assert!((b - a - 10_000).abs() < 50, "{a} {b}");
    }
}
