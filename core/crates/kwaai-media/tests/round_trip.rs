//! TTS speaks, streaming STT hears it back. Needs real models:
//! `KWAAI_MEDIA_MODELS=<root> cargo test -p kwaai-media --features stt,tts -- --ignored`
#![cfg(all(stt_engine, tts_engine))]

use kwaai_media::models::{ModelSet, DEFAULT_STT_MODEL, DEFAULT_TTS_VOICE};
use kwaai_media::stt::{SttConfig, SttEngine, SttEvent};
use kwaai_media::tts::{TtsConfig, TtsEngine};
use kwaai_media::{pcm, STT_SAMPLE_RATE};

fn models() -> ModelSet {
    ModelSet::new(std::env::var("KWAAI_MEDIA_MODELS").expect("set KWAAI_MEDIA_MODELS"))
}

fn silence(ms: usize) -> Vec<i16> {
    vec![0; STT_SAMPLE_RATE as usize * ms / 1000]
}

#[test]
#[ignore = "needs model files"]
fn spoken_sentences_come_back_as_finals() {
    let m = models();
    let tts = TtsEngine::load(TtsConfig::new(m.kokoro_dir(), DEFAULT_TTS_VOICE)).unwrap();
    let mut audio = silence(800);
    for sentence in [
        "The quick brown fox jumps over the lazy dog.",
        "Speech recognition works.",
    ] {
        let mut pcm24 = Vec::new();
        tts.synthesize(sentence, &mut |c| pcm24.extend(c)).unwrap();
        audio.extend(pcm::resample_linear(
            &pcm24,
            tts.sample_rate(),
            STT_SAMPLE_RATE,
        ));
        audio.extend(silence(1200));
    }

    let stt = SttEngine::load(SttConfig::new(
        m.whisper_path(DEFAULT_STT_MODEL).unwrap(),
        m.vad_path(),
    ))
    .unwrap();
    let mut session = stt.session().unwrap();
    let mut events = Vec::new();
    for chunk in audio.chunks(1600) {
        events.extend(session.push(chunk).unwrap());
    }
    events.extend(session.finish().unwrap());

    let finals: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            SttEvent::Final { text, .. } => Some(text.to_lowercase()),
            _ => None,
        })
        .collect();
    assert_eq!(finals.len(), 2, "events: {events:?}");
    assert!(finals[0].contains("quick brown fox"), "{finals:?}");
    assert!(finals[1].contains("speech recognition"), "{finals:?}");
    let starts = events
        .iter()
        .filter(|e| matches!(e, SttEvent::SpeechStart { .. }))
        .count();
    assert_eq!(starts, 2, "events: {events:?}");
}

#[test]
#[ignore = "needs model files"]
fn silence_produces_no_events() {
    let m = models();
    let stt = SttEngine::load(SttConfig::new(
        m.whisper_path(DEFAULT_STT_MODEL).unwrap(),
        m.vad_path(),
    ))
    .unwrap();
    let mut s = stt.session().unwrap();
    let mut events = s.push(&silence(5000)).unwrap();
    events.extend(s.finish().unwrap());
    assert!(events.is_empty(), "{events:?}");
}

/// About `secs` of unbroken speech: sentences back to back, no silence.
fn speech(tts: &TtsEngine, secs: usize) -> Vec<i16> {
    let mut out = Vec::new();
    while out.len() < secs * STT_SAMPLE_RATE as usize {
        let mut pcm24 = Vec::new();
        tts.synthesize(
            "The quick brown fox jumps over the lazy dog, and keeps on running",
            &mut |c| pcm24.extend(c),
        )
        .unwrap();
        out.extend(pcm::resample_linear(
            &pcm24,
            tts.sample_rate(),
            STT_SAMPLE_RATE,
        ));
    }
    out
}

fn stt_with(m: &ModelSet, adjust: impl FnOnce(&mut SttConfig)) -> SttEngine {
    let mut c = SttConfig::new(m.whisper_path(DEFAULT_STT_MODEL).unwrap(), m.vad_path());
    adjust(&mut c);
    SttEngine::load(c).unwrap()
}

/// Speech that never pauses is cut into pieces at `max_utterance_ms`; the
/// audio before the current piece must be dropped, not kept for the session.
#[test]
#[ignore = "needs model files"]
fn continuous_speech_keeps_a_bounded_buffer() {
    let m = models();
    let tts = TtsEngine::load(TtsConfig::new(m.kokoro_dir(), DEFAULT_TTS_VOICE)).unwrap();
    let audio = speech(&tts, 40);
    let stt = stt_with(&m, |c| {
        c.max_utterance_ms = 4_000;
        c.partial_interval_ms = 0;
        // Sentence gaps must not end the utterance: this is about one that never ends.
        c.vad.hang_ms = 5_000;
    });
    let mut session = stt.session().unwrap();
    let (mut most, mut finals) = (0, 0);
    for chunk in audio.chunks(1600) {
        let events = session.push(chunk).unwrap();
        finals += events
            .iter()
            .filter(|e| matches!(e, SttEvent::Final { .. }))
            .count();
        most = most.max(session.buffered_samples());
    }
    assert!(finals >= 5, "speech was cut into pieces: {finals} finals");
    let bound = STT_SAMPLE_RATE as usize * 6; // the 4 s piece, plus the VAD's tail
    assert!(
        most < bound,
        "buffer reached {most} samples (~{} s) over {} s of speech",
        most / STT_SAMPLE_RATE as usize,
        audio.len() / STT_SAMPLE_RATE as usize
    );
}

/// A push holding a backlog catches up with one partial, not one per interval.
#[test]
#[ignore = "needs model files"]
fn a_backlog_push_runs_one_partial() {
    let m = models();
    let tts = TtsEngine::load(TtsConfig::new(m.kokoro_dir(), DEFAULT_TTS_VOICE)).unwrap();
    let mut audio = silence(500);
    audio.extend(speech(&tts, 8));
    let stt = stt_with(&m, |c| c.vad.hang_ms = 5_000);
    let mut session = stt.session().unwrap();
    let events = session.push(&audio).unwrap();
    let partials = events
        .iter()
        .filter(|e| matches!(e, SttEvent::Partial { .. }))
        .count();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SttEvent::SpeechStart { .. })),
        "{events:?}"
    );
    assert!(
        partials <= 1,
        "{partials} partials from one push: {events:?}"
    );
}
