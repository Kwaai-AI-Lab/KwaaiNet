//! Text-to-speech with Kokoro-82M on candle.

use crate::{MediaError, Result};
use any_tts::{load_model, DeviceSelection, ModelType, SynthesisRequest, TtsModel};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct TtsConfig {
    /// Holds `config.json`, the weights and `voices/`.
    pub model_dir: PathBuf,
    pub voice: String,
    /// None lets Kokoro take the language from the voice name (`ff_` French).
    pub language: Option<String>,
    pub speed: Option<f32>,
    pub use_gpu: bool,
}

impl TtsConfig {
    pub fn new(model_dir: PathBuf, voice: impl Into<String>) -> Self {
        Self {
            model_dir,
            voice: voice.into(),
            language: None,
            speed: None,
            use_gpu: true,
        }
    }
}

pub struct TtsEngine {
    model: Box<dyn TtsModel>,
    cfg: TtsConfig,
}

impl TtsEngine {
    /// Loads and warms up: the first synthesis on Metal costs seconds otherwise.
    pub fn load(cfg: TtsConfig) -> Result<Self> {
        if !cfg.model_dir.join("config.json").is_file() {
            return Err(MediaError::ModelMissing(
                cfg.model_dir.join("config.json").display().to_string(),
            ));
        }
        let dir = cfg
            .model_dir
            .to_str()
            .ok_or_else(|| MediaError::Input("non-UTF-8 model path".into()))?;
        let mut tc = any_tts::TtsConfig::new(ModelType::Kokoro)
            .with_model_path(dir)
            .with_voices_dir(cfg.model_dir.join("voices"));
        tc = if cfg.use_gpu {
            tc.with_preferred_runtime()
        } else {
            tc.with_device(DeviceSelection::Cpu)
        };
        let model = load_model(tc).map_err(|e| MediaError::Load(format!("kokoro: {e}")))?;
        let engine = Self { model, cfg };
        // Only another voice may be downloaded; requests name theirs.
        if engine.voice_available(&engine.cfg.voice) {
            engine.synthesize("Ready.", &mut |_| {})?;
        }
        Ok(engine)
    }

    pub fn sample_rate(&self) -> u32 {
        self.model.sample_rate()
    }

    /// Whether `voice` has a voice file next to the model.
    pub fn voice_available(&self, voice: &str) -> bool {
        crate::models::kokoro_voice_present(&self.cfg.model_dir, voice)
    }

    /// Speaks one sentence; `on_chunk` gets s16 PCM at [`Self::sample_rate`].
    pub fn synthesize(&self, text: &str, on_chunk: &mut dyn FnMut(Vec<i16>)) -> Result<()> {
        self.synthesize_as(text, &self.cfg.voice, self.cfg.speed, on_chunk)
    }

    /// As [`Self::synthesize`], with the voice and speed chosen per request.
    pub fn synthesize_as(
        &self,
        text: &str,
        voice: &str,
        speed: Option<f32>,
        on_chunk: &mut dyn FnMut(Vec<i16>),
    ) -> Result<()> {
        let mut req = SynthesisRequest::new(text).with_voice(voice);
        if let Some(lang) = &self.cfg.language {
            req = req.with_language(lang.as_str());
        }
        if let Some(s) = speed.filter(|s| s.is_finite()) {
            req = req.with_speed(f64::from(s.clamp(0.5, 2.0)));
        }
        self.model
            .synthesize_stream(&req, &mut |chunk| {
                on_chunk(crate::pcm::f32_to_i16(&chunk.samples));
                Ok(())
            })
            .map_err(|e| MediaError::Inference(format!("kokoro: {e}")))
    }
}
