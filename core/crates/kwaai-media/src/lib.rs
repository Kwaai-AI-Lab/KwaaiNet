//! Local media engines for KwaaiNet.
//!
//! Speech-to-text (whisper.cpp with Silero VAD) and text-to-speech (Kokoro on
//! candle). The crate never touches the network: callers hand it model paths
//! from [`models::ModelSet`] and feed it PCM.

pub mod models;
pub mod pcm;
pub mod text;
pub mod vad;

#[cfg(feature = "stt")]
pub mod stt;
#[cfg(feature = "tts")]
pub mod tts;

/// Sample rate the STT path consumes: 16 kHz mono s16.
pub const STT_SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("model file missing: {0}")]
    ModelMissing(String),
    #[error("model load failed: {0}")]
    Load(String),
    #[error("inference failed: {0}")]
    Inference(String),
    #[error("invalid input: {0}")]
    Input(String),
}

pub type Result<T> = std::result::Result<T, MediaError>;
