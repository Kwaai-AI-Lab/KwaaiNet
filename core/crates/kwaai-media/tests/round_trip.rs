//! TTS speaks, streaming STT hears it back. Needs real models:
//! `KWAAI_MEDIA_MODELS=<root> cargo test -p kwaai-media --features stt,tts -- --ignored`
#![cfg(all(feature = "stt", feature = "tts"))]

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
