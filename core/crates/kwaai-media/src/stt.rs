//! Streaming speech-to-text: Silero VAD segments, whisper transcribes.

use crate::vad::{VadParams, VadTracker, VadTransition};
use crate::{MediaError, Result, STT_SAMPLE_RATE};
use std::path::PathBuf;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
    WhisperVadContext, WhisperVadContextParams,
};

const SR: usize = STT_SAMPLE_RATE as usize;
/// Audio between VAD decisions.
const HOP: usize = SR / 10;
const VAD_WIN: usize = 512;
/// whisper.cpp resets Silero's state on every call, so each hop re-scans ~1 s.
const VAD_TAIL: usize = VAD_WIN * 32;
/// Audio kept from before the VAD fired, so the first syllable is not clipped.
const PREROLL: usize = SR * 3 / 10;

#[derive(Debug, Clone)]
pub struct SttConfig {
    pub model_path: PathBuf,
    pub vad_model_path: PathBuf,
    /// `None` lets whisper detect it; English-only models ignore it.
    pub language: Option<String>,
    /// Biases vocabulary, e.g. toward product names.
    pub initial_prompt: Option<String>,
    pub vad: VadParams,
    /// 0 disables partial transcripts.
    pub partial_interval_ms: u64,
    /// Whisper sees at most 30 s; longer speech is finalised in pieces.
    pub max_utterance_ms: u64,
    pub use_gpu: bool,
    pub threads: Option<i32>,
}

impl SttConfig {
    pub fn new(model_path: PathBuf, vad_model_path: PathBuf) -> Self {
        Self {
            model_path,
            vad_model_path,
            language: None,
            initial_prompt: None,
            vad: VadParams::default(),
            partial_interval_ms: 700,
            max_utterance_ms: 28_000,
            use_gpu: false,
            threads: None,
        }
    }
}

/// Times are milliseconds of audio since the session started.
#[derive(Debug, Clone, PartialEq)]
pub enum SttEvent {
    SpeechStart { t_ms: u64 },
    Partial { text: String, t_ms: u64 },
    SpeechEnd { t_ms: u64 },
    Final { text: String, t_ms: u64 },
}

pub struct SttEngine {
    ctx: WhisperContext,
    cfg: SttConfig,
}

impl SttEngine {
    pub fn load(cfg: SttConfig) -> Result<Self> {
        whisper_rs::install_logging_hooks();
        for p in [&cfg.model_path, &cfg.vad_model_path] {
            if !p.is_file() {
                return Err(MediaError::ModelMissing(p.display().to_string()));
            }
        }
        let mut cp = WhisperContextParameters::default();
        cp.use_gpu(cfg.use_gpu);
        let ctx = WhisperContext::new_with_params(&path_str(&cfg.model_path)?, cp)
            .map_err(|e| MediaError::Load(format!("whisper: {e}")))?;
        let mut cfg = cfg;
        // Left to auto-detect, an English-only model guesses a language from
        // noisy mic audio (seen: "zh" at p = 0.01) and decodes garbage.
        if cfg.language.is_none() && !ctx.is_multilingual() {
            cfg.language = Some("en".into());
        }
        Ok(Self { ctx, cfg })
    }

    pub fn session(&self) -> Result<SttSession> {
        self.session_with(|_| {})
    }

    /// A session with per-session settings (language, VAD, partials) adjusted.
    /// Model and device settings are the engine's and ignored here.
    pub fn session_with(&self, adjust: impl FnOnce(&mut SttConfig)) -> Result<SttSession> {
        let mut cfg = self.cfg.clone();
        adjust(&mut cfg);
        if let Some(lang) = cfg.language.as_deref() {
            check_language(lang)?;
        }
        let state = self
            .ctx
            .create_state()
            .map_err(|e| MediaError::Load(format!("whisper state: {e}")))?;
        let mut vp = WhisperVadContextParams::new();
        // Silero is tiny; the GPU round trip would cost more than it saves.
        vp.set_use_gpu(false);
        let vad = WhisperVadContext::new(&path_str(&self.cfg.vad_model_path)?, vp)
            .map_err(|e| MediaError::Load(format!("vad: {e}")))?;
        Ok(SttSession {
            state,
            vad,
            tracker: VadTracker::new(cfg.vad),
            cfg,
            buf: Vec::new(),
            base: 0,
            processed: 0,
            utt_start: None,
            last_partial_ms: 0,
            last_partial: String::new(),
        })
    }
}

pub struct SttSession {
    state: WhisperState,
    vad: WhisperVadContext,
    tracker: VadTracker,
    cfg: SttConfig,
    buf: Vec<f32>,
    /// Samples already dropped from the front of `buf`.
    base: usize,
    /// Index in `buf` up to which VAD has run.
    processed: usize,
    utt_start: Option<usize>,
    last_partial_ms: u64,
    last_partial: String,
}

impl SttSession {
    /// Feeds 16 kHz mono samples; returns whatever events they produced.
    pub fn push(&mut self, samples: &[i16]) -> Result<Vec<SttEvent>> {
        crate::pcm::i16_to_f32(samples, &mut self.buf);
        let mut out = Vec::new();
        while self.buf.len() - self.processed >= HOP {
            self.processed += HOP;
            // A push holding a backlog runs one partial, at its end, not one
            // per interval inside it: catching up must cost less than real time.
            let last = self.buf.len() - self.processed < HOP;
            self.step(self.processed, last, &mut out)?;
        }
        self.trim();
        Ok(out)
    }

    /// Samples held for the VAD and the utterance in progress.
    #[doc(hidden)]
    pub fn buffered_samples(&self) -> usize {
        self.buf.len()
    }

    /// Ends the stream: an utterance still in progress is finalised.
    pub fn finish(&mut self) -> Result<Vec<SttEvent>> {
        let mut out = Vec::new();
        let end = self.buf.len();
        if self.tracker.force_end().is_some() {
            out.push(SttEvent::SpeechEnd { t_ms: self.ms(end) });
            self.finalise(end, &mut out)?;
        }
        Ok(out)
    }

    fn step(&mut self, end: usize, partial_ok: bool, out: &mut Vec<SttEvent>) -> Result<()> {
        let tail_end = end - end % VAD_WIN;
        let tail = &self.buf[tail_end.saturating_sub(VAD_TAIL)..tail_end];
        if tail.is_empty() {
            return Ok(());
        }
        self.vad
            .detect_speech(tail)
            .map_err(|e| MediaError::Inference(format!("vad: {e}")))?;
        let probs = self.vad.probabilities();
        let p = probs[probs.len().saturating_sub(HOP.div_ceil(VAD_WIN))..]
            .iter()
            .copied()
            .fold(0.0, f32::max);
        let now = self.ms(end);
        match self.tracker.update(p, now) {
            Some(VadTransition::Start) => {
                let start = end.saturating_sub(HOP + PREROLL);
                self.utt_start = Some(start);
                self.last_partial_ms = now;
                out.push(SttEvent::SpeechStart {
                    t_ms: self.ms(start),
                });
            }
            Some(VadTransition::End) => {
                out.push(SttEvent::SpeechEnd { t_ms: now });
                self.finalise(end, out)?;
            }
            None => self.while_speaking(end, now, partial_ok, out)?,
        }
        Ok(())
    }

    fn while_speaking(
        &mut self,
        end: usize,
        now: u64,
        partial_ok: bool,
        out: &mut Vec<SttEvent>,
    ) -> Result<()> {
        let Some(start) = self.utt_start else {
            return Ok(());
        };
        if self.ms(end) - self.ms(start) >= self.cfg.max_utterance_ms {
            self.finalise(end, out)?;
            self.utt_start = Some(end);
            return Ok(());
        }
        let every = self.cfg.partial_interval_ms;
        if partial_ok && every > 0 && now - self.last_partial_ms >= every {
            self.last_partial_ms = now;
            let text = self.transcribe(start, end)?;
            if !text.is_empty() && text != self.last_partial {
                self.last_partial.clone_from(&text);
                out.push(SttEvent::Partial { text, t_ms: now });
            }
        }
        Ok(())
    }

    fn finalise(&mut self, end: usize, out: &mut Vec<SttEvent>) -> Result<()> {
        if let Some(start) = self.utt_start.take() {
            let text = self.transcribe(start, end)?;
            if !text.is_empty() {
                out.push(SttEvent::Final {
                    text,
                    t_ms: self.ms(end),
                });
            }
        }
        self.last_partial.clear();
        Ok(())
    }

    fn transcribe(&mut self, start: usize, end: usize) -> Result<String> {
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_language(self.cfg.language.as_deref());
        if let Some(prompt) = &self.cfg.initial_prompt {
            p.set_initial_prompt(prompt);
        }
        if let Some(n) = self.cfg.threads {
            p.set_n_threads(n);
        }
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_special(false);
        p.set_print_timestamps(false);
        p.set_no_context(true);
        p.set_single_segment(true);
        p.set_suppress_blank(true);
        self.state
            .full(p, &self.buf[start..end])
            .map_err(|e| MediaError::Inference(format!("whisper: {e}")))?;
        let raw: String = self.state.as_iter().map(|s| s.to_string()).collect();
        Ok(strip_annotations(&raw))
    }

    /// Drops audio neither the VAD nor the utterance in progress can reach
    /// back to. During continuous speech that is everything before the
    /// current piece, which `max_utterance_ms` keeps bounded.
    fn trim(&mut self) {
        let keep_from = trim_point(self.processed, self.utt_start);
        if keep_from > 0 {
            self.buf.drain(..keep_from);
            self.base += keep_from;
            self.processed -= keep_from;
            if let Some(start) = &mut self.utt_start {
                *start -= keep_from;
            }
        }
    }

    fn ms(&self, idx: usize) -> u64 {
        ((self.base + idx) * 1000 / SR) as u64
    }
}

/// How much of the buffer's front [`SttSession::trim`] may drop.
fn trim_point(processed: usize, utt_start: Option<usize>) -> usize {
    let vad_floor = processed.saturating_sub(VAD_TAIL.max(PREROLL + HOP));
    utt_start.map_or(vad_floor, |start| vad_floor.min(start))
}

/// A language whisper knows, or empty / "auto" to detect it. Checked here
/// because whisper-rs panics on a NUL in it rather than returning an error.
fn check_language(lang: &str) -> Result<()> {
    if lang.is_empty() || lang == "auto" {
        return Ok(());
    }
    if lang.contains('\0') || whisper_rs::get_lang_id(lang).is_none() {
        return Err(MediaError::Input(format!("unknown language {lang:?}")));
    }
    Ok(())
}

/// Removes whisper's non-speech tags such as `[BLANK_AUDIO]` and `(music)`.
fn strip_annotations(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for c in s.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn path_str(p: &std::path::Path) -> Result<String> {
    p.to_str()
        .map(str::to_owned)
        .ok_or_else(|| MediaError::Input(format!("non-UTF-8 path {}", p.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming_keeps_the_utterance_and_the_vad_tail() {
        let tail = VAD_TAIL.max(PREROLL + HOP);
        assert_eq!(trim_point(tail / 2, None), 0);
        assert_eq!(trim_point(10 * SR, None), 10 * SR - tail);
        // Speech in progress: nothing of the utterance goes...
        assert_eq!(trim_point(10 * SR, Some(2 * SR)), 2 * SR);
        // ...but everything before it does, which is what bounds the buffer
        // when `max_utterance_ms` moves the start along during long speech.
        assert_eq!(trim_point(40 * SR, Some(28 * SR)), 28 * SR);
        assert_eq!(trim_point(40 * SR, Some(40 * SR - 10)), 40 * SR - tail);
    }

    #[test]
    fn languages_are_checked_not_panicked_on() {
        for ok in ["", "auto", "en", "de", "japanese"] {
            assert!(check_language(ok).is_ok(), "{ok:?}");
        }
        for bad in ["e\0n", "klingon", "\0"] {
            assert!(
                matches!(check_language(bad), Err(MediaError::Input(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn annotations_stripped() {
        assert_eq!(strip_annotations(" [BLANK_AUDIO] "), "");
        assert_eq!(strip_annotations("Hello (music) there."), "Hello there.");
    }
}
