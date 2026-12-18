//! Speech start/end hysteresis over per-hop speech probabilities.
//!
//! Model-free so it is unit-testable; [`crate::stt`] feeds it Silero scores.

#[derive(Debug, Clone, Copy)]
pub struct VadParams {
    /// Probability at or above which silence becomes speech.
    pub on: f32,
    /// Probability below which speech counts as silent.
    pub off: f32,
    /// Silence that must last this long before speech ends.
    pub hang_ms: u64,
}

impl Default for VadParams {
    fn default() -> Self {
        Self {
            on: 0.5,
            off: 0.35,
            hang_ms: 500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadTransition {
    Start,
    End,
}

#[derive(Debug)]
pub struct VadTracker {
    params: VadParams,
    speaking: bool,
    silent_since_ms: Option<u64>,
}

impl VadTracker {
    pub fn new(params: VadParams) -> Self {
        Self {
            params,
            speaking: false,
            silent_since_ms: None,
        }
    }

    pub fn speaking(&self) -> bool {
        self.speaking
    }

    /// Feeds the speech probability of the hop ending at `now_ms`.
    pub fn update(&mut self, prob: f32, now_ms: u64) -> Option<VadTransition> {
        if !self.speaking {
            if prob >= self.params.on {
                self.speaking = true;
                self.silent_since_ms = None;
                return Some(VadTransition::Start);
            }
            return None;
        }
        if prob >= self.params.off {
            self.silent_since_ms = None;
            return None;
        }
        let since = *self.silent_since_ms.get_or_insert(now_ms);
        if now_ms - since >= self.params.hang_ms {
            self.speaking = false;
            self.silent_since_ms = None;
            return Some(VadTransition::End);
        }
        None
    }

    /// Ends speech now, as when the caller closes the stream mid-utterance.
    pub fn force_end(&mut self) -> Option<VadTransition> {
        std::mem::replace(&mut self.speaking, false).then_some(VadTransition::End)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(probs: &[f32]) -> Vec<(u64, VadTransition)> {
        let mut t = VadTracker::new(VadParams::default());
        probs
            .iter()
            .enumerate()
            .filter_map(|(i, &p)| {
                let now = (i as u64 + 1) * 100;
                t.update(p, now).map(|tr| (now, tr))
            })
            .collect()
    }

    #[test]
    fn start_then_end_after_hang() {
        // 2 hops silence, 3 speech, then silence: end lands 500 ms after silence began.
        let ev = run(&[0.0, 0.1, 0.9, 0.8, 0.9, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1]);
        assert_eq!(
            ev,
            vec![(300, VadTransition::Start), (1100, VadTransition::End)]
        );
    }

    #[test]
    fn short_dip_does_not_end() {
        let ev = run(&[0.9, 0.1, 0.1, 0.9, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1]);
        assert_eq!(
            ev,
            vec![(100, VadTransition::Start), (1000, VadTransition::End)]
        );
    }

    #[test]
    fn hysteresis_band_keeps_speech() {
        // 0.4 is below `on` but above `off`: never starts, never ends speech.
        assert!(run(&[0.4; 10]).is_empty());
        let ev = run(&[0.9, 0.4, 0.4, 0.4, 0.4, 0.4, 0.4, 0.4]);
        assert_eq!(ev, vec![(100, VadTransition::Start)]);
    }

    #[test]
    fn force_end_only_when_speaking() {
        let mut t = VadTracker::new(VadParams::default());
        assert_eq!(t.force_end(), None);
        t.update(0.9, 100);
        assert_eq!(t.force_end(), Some(VadTransition::End));
        assert!(!t.speaking());
    }
}
