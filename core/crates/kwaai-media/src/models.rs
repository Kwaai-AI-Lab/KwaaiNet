//! Which model files the engines need and where they live on disk.
//!
//! The crate never downloads: callers fetch [`ModelSet::missing`] themselves.

use std::path::{Path, PathBuf};

pub const DEFAULT_STT_MODEL: &str = "base.en";
pub const DEFAULT_TTS_VOICE: &str = "af_heart";

const WHISPER_REPO: &str = "ggerganov/whisper.cpp";
const VAD_REPO: &str = "ggml-org/whisper-vad";
const VAD_FILE: &str = "ggml-silero-v5.1.2.bin";
const KOKORO_REPO: &str = "hexgrad/Kokoro-82M";
const KOKORO_WEIGHTS: &str = "kokoro-v1_0.pth";

/// One file to fetch from a Hugging Face repo into the model root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    pub repo: &'static str,
    /// Path inside the repo.
    pub file: String,
    /// Path under the model root.
    pub dest: PathBuf,
}

/// Model layout under one root, e.g. `$KWAAINET_HOME/models/media`.
#[derive(Debug, Clone)]
pub struct ModelSet {
    root: PathBuf,
}

impl ModelSet {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn whisper_path(&self, model: &str) -> crate::Result<PathBuf> {
        Ok(self.root.join("whisper").join(whisper_file(model)?))
    }

    pub fn vad_path(&self) -> PathBuf {
        self.root.join("whisper").join(VAD_FILE)
    }

    pub fn kokoro_dir(&self) -> PathBuf {
        self.root.join("kokoro")
    }

    pub fn stt_files(&self, model: &str) -> crate::Result<Vec<ModelFile>> {
        let file = whisper_file(model)?;
        Ok(vec![
            ModelFile {
                repo: WHISPER_REPO,
                dest: PathBuf::from("whisper").join(&file),
                file,
            },
            ModelFile {
                repo: VAD_REPO,
                file: VAD_FILE.into(),
                dest: PathBuf::from("whisper").join(VAD_FILE),
            },
        ])
    }

    pub fn tts_files(&self, voice: &str) -> crate::Result<Vec<ModelFile>> {
        check_name(voice)?;
        let voice_file = format!("voices/{voice}.pt");
        Ok(vec![
            ModelFile {
                repo: KOKORO_REPO,
                file: "config.json".into(),
                dest: PathBuf::from("kokoro/config.json"),
            },
            ModelFile {
                repo: KOKORO_REPO,
                file: KOKORO_WEIGHTS.into(),
                dest: PathBuf::from("kokoro").join(KOKORO_WEIGHTS),
            },
            ModelFile {
                repo: KOKORO_REPO,
                dest: PathBuf::from("kokoro").join(&voice_file),
                file: voice_file,
            },
        ])
    }

    /// The subset of `files` not yet on disk.
    pub fn missing(&self, files: Vec<ModelFile>) -> Vec<ModelFile> {
        files
            .into_iter()
            .filter(|f| !self.root.join(&f.dest).is_file())
            .collect()
    }
}

/// Whether `voice` has a voice file in the Kokoro directory `kokoro_dir`.
pub fn kokoro_voice_present(kokoro_dir: &Path, voice: &str) -> bool {
    check_name(voice).is_ok()
        && kokoro_dir
            .join("voices")
            .join(format!("{voice}.pt"))
            .is_file()
}

fn whisper_file(model: &str) -> crate::Result<String> {
    check_name(model)?;
    Ok(format!("ggml-{model}.bin"))
}

/// Model and voice names come from config: keep them to a single path component.
fn check_name(name: &str) -> crate::Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(crate::MediaError::Input(format!(
            "invalid model or voice name {name:?}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let m = ModelSet::new("/m");
        assert_eq!(
            m.whisper_path("base.en").unwrap(),
            PathBuf::from("/m/whisper/ggml-base.en.bin")
        );
        let f = m.tts_files("af_heart").unwrap();
        assert_eq!(f[2].file, "voices/af_heart.pt");
        assert_eq!(f[2].dest, PathBuf::from("kokoro/voices/af_heart.pt"));
    }

    #[test]
    fn names_cannot_escape_the_root() {
        let m = ModelSet::new("/m");
        for bad in ["../x", "a/b", "", ".hidden", "a\\b"] {
            assert!(m.whisper_path(bad).is_err(), "{bad:?}");
            assert!(m.tts_files(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn missing_filters_present_files() {
        let dir = std::env::temp_dir().join(format!("kwaai-media-{}", std::process::id()));
        let m = ModelSet::new(&dir);
        let files = m.stt_files("base.en").unwrap();
        std::fs::create_dir_all(dir.join("whisper")).unwrap();
        std::fs::write(dir.join("whisper").join(VAD_FILE), b"x").unwrap();
        let missing = m.missing(files);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].file, "ggml-base.en.bin");
    }
}
