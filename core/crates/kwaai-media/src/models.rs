//! Which model files the engines need and where they live on disk.
//!
//! The crate never downloads: callers fetch [`ModelSet::missing`] themselves.
//! Each file names the repo commit it comes from and, where it is known, the
//! SHA-256 a download must match: a fetch never follows a moving branch.

use std::path::{Path, PathBuf};

pub const DEFAULT_STT_MODEL: &str = "base.en";
pub const DEFAULT_TTS_VOICE: &str = "af_heart";

const WHISPER_REPO: &str = "ggerganov/whisper.cpp";
const WHISPER_REV: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";
const VAD_REPO: &str = "ggml-org/whisper-vad";
const VAD_REV: &str = "9ffd54a1e1ee413ddf265af9913beaf518d1639b";
const VAD_FILE: &str = "ggml-silero-v5.1.2.bin";
const VAD_SHA256: &str = "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf";
const KOKORO_REPO: &str = "hexgrad/Kokoro-82M";
const KOKORO_REV: &str = "f3ff3571791e39611d31c381e3a41a3af07b4987";
const KOKORO_CONFIG_SHA256: &str =
    "5abb01e2403b072bf03d04fde160443e209d7a0dad49a423be15196b9b43c17f";
const KOKORO_WEIGHTS: &str = "kokoro-v1_0.pth";
const KOKORO_WEIGHTS_SHA256: &str =
    "496dba118d1a58f5f3db2efc88dbdc216e0483fc89fe6e47ee1f2c53f18ad1e4";

/// One file to fetch from a Hugging Face repo into the model root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    pub repo: &'static str,
    /// The repo commit to fetch from.
    pub revision: &'static str,
    /// Path inside the repo.
    pub file: String,
    /// Path under the model root.
    pub dest: PathBuf,
    /// Hex SHA-256 the download must match. `None` for a model or voice name
    /// this build has no pin for: it can be used if placed by hand, not fetched.
    pub sha256: Option<&'static str>,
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
                revision: WHISPER_REV,
                dest: PathBuf::from("whisper").join(&file),
                file,
                sha256: pinned(WHISPER_SHA256, model),
            },
            ModelFile {
                repo: VAD_REPO,
                revision: VAD_REV,
                file: VAD_FILE.into(),
                dest: PathBuf::from("whisper").join(VAD_FILE),
                sha256: Some(VAD_SHA256),
            },
        ])
    }

    pub fn tts_files(&self, voice: &str) -> crate::Result<Vec<ModelFile>> {
        check_name(voice)?;
        let voice_file = format!("voices/{voice}.pt");
        Ok(vec![
            ModelFile {
                repo: KOKORO_REPO,
                revision: KOKORO_REV,
                file: "config.json".into(),
                dest: PathBuf::from("kokoro/config.json"),
                sha256: Some(KOKORO_CONFIG_SHA256),
            },
            ModelFile {
                repo: KOKORO_REPO,
                revision: KOKORO_REV,
                file: KOKORO_WEIGHTS.into(),
                dest: PathBuf::from("kokoro").join(KOKORO_WEIGHTS),
                sha256: Some(KOKORO_WEIGHTS_SHA256),
            },
            ModelFile {
                repo: KOKORO_REPO,
                revision: KOKORO_REV,
                dest: PathBuf::from("kokoro").join(&voice_file),
                file: voice_file,
                sha256: pinned(VOICE_SHA256, voice),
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

fn pinned(table: &[(&str, &'static str)], name: &str) -> Option<&'static str> {
    table.iter().find(|(n, _)| *n == name).map(|(_, h)| *h)
}

// Generated from the Hugging Face tree API at the revisions above: the LFS
// oid of each file, which is its SHA-256.
/// `ggml-<name>.bin` in [`WHISPER_REPO`] at [`WHISPER_REV`], by model name.
#[rustfmt::skip]
const WHISPER_SHA256: &[(&str, &str)] = &[
    ("base-q5_1", "422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898"),
    ("base-q8_0", "c577b9a86e7e048a0b7eada054f4dd79a56bbfa911fbdacf900ac5b567cbb7d9"),
    ("base", "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe"),
    ("base.en-q5_1", "4baf70dd0d7c4247ba2b81fafd9c01005ac77c2f9ef064e00dcf195d0e2fdd2f"),
    ("base.en-q8_0", "a4d4a0768075e13cfd7e19df3ae2dbc4a68d37d36a7dad45e8410c9a34f8c87e"),
    ("base.en", "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002"),
    ("large-v1", "7d99f41a10525d0206bddadd86760181fa920438b6b33237e3118ff6c83bb53d"),
    ("large-v2-q5_0", "3a214837221e4530dbc1fe8d734f302af393eb30bd0ed046042ebf4baf70f6f2"),
    ("large-v2-q8_0", "fef54e6d898246a65c8285bfa83bd1807e27fadf54d5d4e81754c47634737e8c"),
    ("large-v2", "9a423fe4d40c82774b6af34115b8b935f34152246eb19e80e376071d3f999487"),
    ("large-v3-q5_0", "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1"),
    ("large-v3-turbo-q5_0", "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"),
    ("large-v3-turbo-q8_0", "317eb69c11673c9de1e1f0d459b253999804ec71ac4c23c17ecf5fbe24e259a1"),
    ("large-v3-turbo", "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69"),
    ("large-v3", "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2"),
    ("medium-q5_0", "19fea4b380c3a618ec4723c3eef2eb785ffba0d0538cf43f8f235e7b3b34220f"),
    ("medium-q8_0", "42a1ffcbe4167d224232443396968db4d02d4e8e87e213d3ee2e03095dea6502"),
    ("medium", "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208"),
    ("medium.en-q5_0", "76733e26ad8fe1c7a5bf7531a9d41917b2adc0f20f2e4f5531688a8c6cd88eb0"),
    ("medium.en-q8_0", "43fa2cd084de5a04399a896a9a7a786064e221365c01700cea4666005218f11c"),
    ("medium.en", "cc37e93478338ec7700281a7ac30a10128929eb8f427dda2e865faa8f6da4356"),
    ("small-q5_1", "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb"),
    ("small-q8_0", "49c8fb02b65e6049d5fa6c04f81f53b867b5ec9540406812c643f177317f779f"),
    ("small", "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b"),
    ("small.en-q5_1", "bfdff4894dcb76bbf647d56263ea2a96645423f1669176f4844a1bf8e478ad30"),
    ("small.en-q8_0", "67a179f608ea6114bd3fdb9060e762b588a3fb3bd00c4387971be4d177958067"),
    ("small.en", "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d"),
    ("tiny-q5_1", "818710568da3ca15689e31a743197b520007872ff9576237bda97bd1b469c3d7"),
    ("tiny-q8_0", "c2085835d3f50733e2ff6e4b41ae8a2b8d8110461e18821b09a15c40c42d1cca"),
    ("tiny", "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21"),
    ("tiny.en-q5_1", "c77c5766f1cef09b6b7d47f21b546cbddd4157886b3b5d6d4f709e91e66c7c2b"),
    ("tiny.en-q8_0", "5bc2b3860aa151a4c6e7bb095e1fcce7cf12c7b020ca08dcec0c6d018bb7dd94"),
    ("tiny.en", "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f"),
];
/// `voices/<name>.pt` in [`KOKORO_REPO`] at [`KOKORO_REV`], by voice name.
#[rustfmt::skip]
const VOICE_SHA256: &[(&str, &str)] = &[
    ("af_alloy", "6d877149dd8b348fbad12e5845b7e43d975390e9f3b68a811d1d86168bef5aa3"),
    ("af_aoede", "c03bd1a4c3716c2d8eaa3d50022f62d5c31cfbd6e15933a00b17fefe13841cc4"),
    ("af_bella", "8cb64e02fcc8de0327a8e13817e49c76c945ecf0052ceac97d3081480e8e48d6"),
    ("af_heart", "0ab5709b8ffab19bfd849cd11d98f75b60af7733253ad0d67b12382a102cb4ff"),
    ("af_jessica", "cdfdccb8cc975aa34ee6b89642963b0064237675de0e41a30ae64cc958dd4e87"),
    ("af_kore", "8bfbc512321c3db49dff984ac675fa5ac7eaed5a96cc31104d3a9080e179d69d"),
    ("af_nicole", "c5561808bcf5250fe8c5f5de32caf2d94f27e57e95befdb098c5c85991d4c5da"),
    ("af_nova", "e0233676ddc21908c37a1f102f6b88a59e4e5c1bd764983616eb9eda629dbcd2"),
    ("af_river", "e149459bd9c084416b74756b9bd3418256a8b839088abb07d463730c369dab8f"),
    ("af_sarah", "49bd364ea3be9eb3e9685e8f9a15448c4883112a7c0ff7ab139fa4088b08cef9"),
    ("af_sky", "c799548aed06e0cb0d655a85a01b48e7f10484d71663f9a3045a5b9362e8512c"),
    ("am_adam", "ced7e284aba12472891be1da3ab34db84cc05cc02b5889535796dbf2d8b0cb34"),
    ("am_echo", "8bcfdc852bc985fb45c396c561e571ffb9183930071f962f1b50df5c97b161e8"),
    ("am_eric", "ada66f0eefff34ec921b1d7474d7ac8bec00cd863c170f1c534916e9b8212aae"),
    ("am_fenrir", "98e507eca1db08230ae3b6232d59c10aec9630022d19accac4f5d12fcec3c37a"),
    ("am_liam", "c82550757ddb31308b97f30040dda8c2d609a9e2de6135848d0a948368138518"),
    ("am_michael", "9a443b79a4b22489a5b0ab7c651a0bcd1a30bef675c28333f06971abbd47bd37"),
    ("am_onyx", "e8452be16cd0f6da7b4579eaf7b1e4506e92524882053d86d72b96b9a7fed584"),
    ("am_puck", "dd1d8973f4ce4b7d8ae407c77a435f485dabc052081b80ea75c4f30b84f36223"),
    ("am_santa", "7f2f7582fa2b1f160e90aafe6d0b442a685e773608b6667e545d743b073e97a7"),
    ("bf_alice", "d292651b6af6c0d81705c2580dcb4463fccc0ff7b8d618a471dbb4e45655b3f3"),
    ("bf_emma", "d0a423deabf4a52b4f49318c51742c54e21bb89bbbe9a12141e7758ddb5da701"),
    ("bf_isabella", "cdd4c37003805104d1d08fb1e05855c8fb2c68de24ca6e71f264a30aaa59eefd"),
    ("bf_lily", "6e09c2e481e2d53004d7e5ae7d3a325369e130a6f45c35a6002de75084be9285"),
    ("bm_daniel", "fc3fce4e9c12ed4dbc8fa9680cfe51ee190a96444ce7c3ad647549a30823fc5d"),
    ("bm_fable", "d44935f3135257a9064df99f007fc1342ff1aa767552b4a4fa4c3b2e6e59079c"),
    ("bm_george", "f1bc812213dc59774769e5c80004b13eeb79bd78130b11b2d7f934542dab811b"),
    ("bm_lewis", "b5204750dcba01029d2ac9cec17aec3b20a6d64073c579d694a23cb40effbd0e"),
    ("ef_dora", "d9d69b0f8a2b87a345f269d89639f89dfbd1a6c9da0c498ae36dd34afcf35530"),
    ("em_alex", "5eac53f767c3f31a081918ba531969aea850bed18fe56419b804d642c6973431"),
    ("em_santa", "aa8620cb96cec705823efca0d956a63e158e09ad41aca934d354b7f0778f63cb"),
    ("ff_siwis", "8073bf2d2c4b9543a90f2f0fd2144de4ed157e2d4b79ddeb0d5123066171fbc9"),
    ("hf_alpha", "06906fe05746d13a79c5c01e21fd7233b05027221a933c9ada650f5aafc8f044"),
    ("hf_beta", "63c0a1a6272e98d43f4511bba40e30dd9c8ceaf5f39af869509b9f51a71c503e"),
    ("hm_omega", "b55f02a8e8483fffe0afa566e7d22ed8013acf47ad4f6bbee2795a840155703e"),
    ("hm_psi", "2f0f055cea4f1083f4ef127ece48d71606347f6557dbb961c0ca5740a2da485b"),
    ("if_sara", "6c0b253b955fe32f1a1a86006aebe83d050ea95afd0e7be15182f087deedbf55"),
    ("im_nicola", "234ed06648649f9bd874b37508ea17560b9c993ef85b4ddb3e3a71e062bd2c12"),
    ("jf_alpha", "1bf4c9dc69e45ee46183b071f4db766349aac5592acbcfeaf051018048a5d787"),
    ("jf_gongitsune", "1b171917f18f351e65f2bf9657700cd6bfec4e65589c297525b9cf3c20105770"),
    ("jf_nezumi", "d83f007a7f01783b77014561a7d493d327a0210e143440e91c9b697590d27661"),
    ("jf_tebukuro", "0d6917904438aec85f73a6fa1f7ac2be6481aae47c697834936930a91796c576"),
    ("jm_kumo", "98340afd68b1cee84fe0cd95528cfa6d4b39e416aa75a9df64049d52c8b55896"),
    ("pf_dora", "07e4ff987c5d5a8c3995efd15cc4f0db7c4c15e881b198d8ab7f67ecf51f5eb7"),
    ("pm_alex", "cf0ba8c573c2480fc54123683a35cf1e2ae130428e441eb91f9149bdb188a526"),
    ("pm_santa", "d42103169c5c872abbafb9129133af7e942bb9d272c3cc3b95c203e7d7198c29"),
    ("zf_xiaobei", "9b76be63dab4f4f96962030acc0126a9aee9728608fbbe115e2b58a2bd504df6"),
    ("zf_xiaoni", "95b49f169bf1640f4f43c25e13daa39f7b98d15d00823e83ef5c14b3ced59e49"),
    ("zf_xiaoxiao", "cfaf6f2ded1ee56f1ff94fcd2b0e6cdf32e5b794bdc05b44e7439d44aef5887c"),
    ("zf_xiaoyi", "b5235dbaeef85a4c613bf78af9a88ff63c25bac5f26ba77e36186d8b7ebf05e2"),
    ("zm_yunjian", "76cbf8bad35901d011d9628a2fdceb7b4f1f127e7a3269cb393b3941eb7fc417"),
    ("zm_yunxi", "dbe6e1ce7c3dbaf2f5667432947b638b1c6831ccbe154c4610dbcc44f431e27b"),
    ("zm_yunxia", "bb2b03b08e84d64e1214440ce3b624987fac177f2eeb5bab8571799a3d980acd"),
    ("zm_yunyang", "5238ac22e0c7f8b6cdd2eddd6e444b8a700b73c4674d9a047d59a94ff96379a2"),
];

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
    fn defaults_are_pinned() {
        let m = ModelSet::new("/m");
        let mut files = m.stt_files(DEFAULT_STT_MODEL).unwrap();
        files.extend(m.tts_files(DEFAULT_TTS_VOICE).unwrap());
        for f in &files {
            assert_eq!(f.revision.len(), 40, "{f:?}");
            let h = f.sha256.unwrap_or_else(|| panic!("no pin for {f:?}"));
            assert!(
                h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()),
                "{f:?}"
            );
        }
        assert_eq!(
            files[0].sha256,
            Some("a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002")
        );
    }

    #[test]
    fn unknown_names_have_no_pin() {
        let m = ModelSet::new("/m");
        assert_eq!(m.stt_files("my-finetune").unwrap()[0].sha256, None);
        assert_eq!(m.tts_files("xx_nobody").unwrap()[2].sha256, None);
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
