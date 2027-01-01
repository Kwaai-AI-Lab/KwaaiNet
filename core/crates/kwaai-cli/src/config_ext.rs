//! What the node makes of its settings, kept beside the commands rather than
//! with `config.yaml`'s reader.
//!
//! These read other parts of the node — the shard and Ollama sentinels, the
//! Hugging Face cache, synthetic models, `kwaai-p2p` and `kwaai-inference`
//! types — which the config crate must not depend on. Each moves on with its
//! domain: `announce_state` and `effective_dht_prefix` to Shard (R12), the
//! knowledge-base functions to RAG (R18).

use crate::config::{Ipv6Mode, KwaaiNetConfig, RagConfig, ShardConfig};
use crate::daemon::ShardManager;
use anyhow::Result;

/// Where this node remembers the peers it has met.
pub fn peer_cache_path() -> std::path::PathBuf {
    crate::peer_cache::cache_path_in(&crate::config::kwaainet_dir())
}

/// The `kwaai-p2p` mode for a configured `ipv6` value, before the build is
/// taken into account.
pub fn p2p_ipv6_mode(mode: Ipv6Mode) -> kwaai_p2p::Ipv6Mode {
    match mode {
        Ipv6Mode::Auto => kwaai_p2p::Ipv6Mode::Auto,
        Ipv6Mode::On => kwaai_p2p::Ipv6Mode::On,
        Ipv6Mode::Off => kwaai_p2p::Ipv6Mode::Off,
    }
}

/// What the node's local listeners do about IPv6: the `kwaai-p2p` mode once
/// the build is taken into account, in the terms `kwaai_rpc::net` binds by.
pub fn listener_ipv6(mode: kwaai_p2p::Ipv6Mode) -> kwaai_rpc::net::Ipv6Mode {
    match mode.effective() {
        kwaai_p2p::Ipv6Mode::Auto => kwaai_rpc::net::Ipv6Mode::Auto,
        kwaai_p2p::Ipv6Mode::On => kwaai_rpc::net::Ipv6Mode::On,
        kwaai_p2p::Ipv6Mode::Off => kwaai_rpc::net::Ipv6Mode::Off,
    }
}

/// Returns true if something is already listening on `<port>`, on every
/// family `mode` would bind. Use this before binding to give a friendly error
/// instead of an OS crash.
pub fn port_in_use(port: u16, mode: kwaai_rpc::net::Ipv6Mode) -> bool {
    !kwaai_rpc::net::port_is_free(port, mode)
}

/// The IPv6 mode from the on-disk config, for the servers that are started
/// outside the node process and so have no config in hand.
///
/// `auto` when the config cannot be read: a v6 twin that will not bind is a
/// warning, never a reason to refuse to serve at all.
pub fn configured_ipv6_mode() -> kwaai_rpc::net::Ipv6Mode {
    listener_ipv6(
        KwaaiNetConfig::load_or_create()
            .map(|c| p2p_ipv6_mode(c.ipv6))
            .unwrap_or(kwaai_p2p::Ipv6Mode::Auto),
    )
}

/// Whether a host or URL points back at this machine.
///
/// Substring matching, which is what the callers that predate this function
/// did — they compare against a configured `inference_url`, not a parsed one.
/// A bare `::1` has to be an exact match rather than a substring, or every
/// address ending `::1<hex>` (`[2606:4700::1111]`) reads as loopback.
pub fn is_loopback_host(host_or_url: &str) -> bool {
    let s = host_or_url.trim();
    s.contains("localhost") || s.contains("127.0.0.1") || s.contains("[::1]") || s == "::1"
}

/// The `state` field for a DHT announcement: `2` ONLINE, `1` JOINING.
///
/// Not-serving is `1`, not `0`: petals' enum is `OFFLINE = 0, JOINING = 1,
/// ONLINE = 2`, and a node reaching this code is up and announcing, so `0`
/// (which the map rendered as "offline", indistinguishable from the `-1`
/// departure tombstone) was a lie about a healthy node.
///
/// Every consumer that survives the native migration filters on `== 2`. The
/// one that read this as a threshold — a python petals server's
/// `block_selection`, counting everything `>= JOINING` — would weigh a node
/// that may never load a shard; it matters again only if a
/// `petals.cli.run_server` ever rejoins the swarm.
///
/// ONLINE means "this node will serve inference", not merely "this node is
/// up" — `shard run` filters on `state == 2`, so a node that claims it
/// without anything to serve gets dialled and fails the session with
/// "protocols not supported".
///
/// There are **two** ways to have something to serve, and gating on the
/// block shard alone hid the second one: an Apple-silicon node serves whole
/// models over `/kwaai/ollama-proxy/1.0.0` and deliberately loads no block
/// shard (Metal decode is unviable — see the stopgap in `shard_cmd`). Those
/// nodes announced JOINING for as long as they ran, which put them off the
/// map and, worse, out of `shard run`'s candidate set while they were
/// serving perfectly well.
///
/// `announce_online_without_shard` overrides the gate entirely for topology
/// tests, which serve no inference and would otherwise show every node as
/// offline on the map — hiding the connectivity they exist to exercise.
///
/// One function, so every announce path agrees on what ONLINE means.
pub fn announce_state() -> i32 {
    if ShardManager::shard_is_ready() || ShardManager::whole_model_is_ready() {
        return 2;
    }
    match KwaaiNetConfig::load_or_create() {
        Ok(cfg) if cfg.announce_online_without_shard => 2,
        _ => 1,
    }
}

/// Whether a block shard is mid-load: `shard serve` is alive but has not
/// written its ready sentinel. Both this and "up, serving nothing" announce
/// JOINING, and only the node can tell them apart — so it says which, and
/// the map stops implying progress that may never come. A Mac's shard
/// process serves a whole model and never writes the block sentinel.
pub fn announce_shard_loading() -> bool {
    !ShardManager::shard_is_ready()
        && !ShardManager::whole_model_is_ready()
        && ShardManager::new().is_running()
}

/// Longest KB name [`validate_kb_name`] accepts.
const KB_NAME_MAX_LEN: usize = 64;

/// Refuse a KB name that is not a plain directory name.
///
/// A new KB's data dir is `~/.kwaainet/rag/<name>`, so `../x` would land
/// outside it and `/tmp/x` would replace it outright (`Path::join` discards
/// the base for an absolute path). `all` is refused because `rag query --kb
/// all` means every KB.
pub fn validate_kb_name(name: &str) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= KB_NAME_MAX_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !plain {
        anyhow::bail!(
            "invalid KB name {name:?}: use 1-{KB_NAME_MAX_LEN} letters, digits, '_' or '-'"
        );
    }
    if name == "all" {
        anyhow::bail!("invalid KB name \"all\": it means every KB in `rag query --kb all`");
    }
    Ok(())
}

/// The node's reading of [`KwaaiNetConfig`]: block ranges, DHT keys, the
/// IPv6 mode the build honours, and the knowledge-base list.
pub trait NodeConfigExt {
    /// The IPv6 mode this build can honour.
    ///
    /// Always read it through here — a binary compiled without the `ipv6`
    /// feature reports `false` however the config key is written.
    fn ipv6(&self) -> kwaai_p2p::Ipv6Mode;

    /// Return the effective DHT prefix for this node's model.
    ///
    /// Uses the canonical prefix set by the map API when available.
    /// Falls back to deriving it from the model name using Petals conventions:
    /// `"org/Model-Name.1B"` → `"Model-Name-1B"` (basename only, dots to dashes).
    ///
    /// This is the single source of truth — both `node.rs` and `shard_cmd.rs`
    /// call this so they always agree on the DHT key.
    fn effective_dht_prefix(&self) -> String;

    /// Total transformer blocks in the full model.
    ///
    /// Reads `num_hidden_layers` from the model's `config.json` when the
    /// snapshot is available locally. Falls back to a name-based heuristic
    /// (32 / 40 / 80) when the model has not been downloaded yet.
    ///
    /// Read through [`kwaai_inference::hf_flat_config`]: a Gemma-4 nests
    /// `num_hidden_layers` under `text_config`, so a top-level read saw
    /// nothing and fell through to the heuristic — reporting **32** for a
    /// 35-layer model. The node then advertised a block range three short of
    /// the weights, and no amount of peer coverage could ever close it: blocks
    /// 32-34 had no owner. Every nested-config model reported its layer count
    /// wrong to the network.
    fn model_total_blocks(&self) -> i32;

    /// Effective last block (exclusive) this node serves, clamped to the
    /// total number of transformer blocks in the model.
    ///
    /// Prevents `end_block = start_block + blocks` from exceeding the model
    /// size when the operator sets a large `blocks` value.
    fn effective_end_block(&self) -> u32;

    /// Get the RAG config for the given KB name, falling back to the legacy `rag` field.
    fn get_rag_kb(&self, name: &str) -> Option<&RagConfig>;

    /// Set (insert or replace) the RAG config for a named KB.
    fn set_rag_kb(&mut self, name: &str, cfg: RagConfig);

    /// Remove a KB by name. Returns the removed config if it existed.
    fn remove_rag_kb(&mut self, name: &str) -> Option<RagConfig>;

    /// List all KB names, including the legacy "default" entry if present.
    fn rag_kb_names(&self) -> Vec<String>;
}

impl NodeConfigExt for KwaaiNetConfig {
    fn ipv6(&self) -> kwaai_p2p::Ipv6Mode {
        p2p_ipv6_mode(self.ipv6).effective()
    }

    fn effective_dht_prefix(&self) -> String {
        if let Some(ref p) = self.model_dht_prefix {
            return p.clone();
        }
        let base = self.model.split('/').next_back().unwrap_or(&self.model);
        base.replace('.', "-")
    }

    fn model_total_blocks(&self) -> i32 {
        // The same shape `serve_config` serves, block or no block.
        #[cfg(feature = "synthetic")]
        if crate::synthetic::is_synthetic_model(&self.model) {
            return self
                .shard
                .synthetic
                .clone()
                .unwrap_or_default()
                .total_blocks as i32;
        }
        if let Ok(model_dir) = crate::hf::resolve_snapshot(&self.model) {
            let config_path = model_dir.join("config.json");
            if let Ok(s) = std::fs::read_to_string(&config_path) {
                if let Ok(v) = kwaai_inference::hf_flat_config(&s) {
                    if let Some(n) = v["num_hidden_layers"].as_i64() {
                        return n as i32;
                    }
                }
            }
        }
        // Fallback: name heuristic when model is not yet downloaded.
        let m = self.model.to_lowercase();
        if m.contains("70b") {
            80
        } else if m.contains("13b") {
            40
        } else {
            32
        }
    }

    fn effective_end_block(&self) -> u32 {
        let total = self.model_total_blocks() as u32;
        (self.start_block() + self.blocks).min(total)
    }

    fn get_rag_kb(&self, name: &str) -> Option<&RagConfig> {
        if let Some(kb) = self.rag_kbs.get(name) {
            return Some(kb);
        }
        // Legacy compat: single-KB config before named KBs were introduced.
        if name == "default" {
            return self.rag.as_ref();
        }
        None
    }

    fn set_rag_kb(&mut self, name: &str, cfg: RagConfig) {
        // Ensure legacy field is cleared — everything lives in rag_kbs now.
        if name == "default" {
            self.rag = None;
        }
        self.rag_kbs.insert(name.to_string(), cfg);
    }

    fn remove_rag_kb(&mut self, name: &str) -> Option<RagConfig> {
        let from_map = self.rag_kbs.remove(name);
        if name == "default" && from_map.is_none() {
            return self.rag.take();
        }
        from_map
    }

    fn rag_kb_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.rag_kbs.keys().cloned().collect();
        if self.rag.is_some() && !names.contains(&"default".to_string()) {
            names.insert(0, "default".to_string());
        }
        names.sort();
        names
    }
}

/// The served KV limits, in `kwaai-inference`'s own type.
pub trait ShardConfigExt {
    /// `shard.kv_idle_secs` and `shard.kv_max_sessions`, defaults where unset
    /// or 0. An idle limit below [`MIN_KV_IDLE_SECS`](crate::config::MIN_KV_IDLE_SECS),
    /// as a hand-edited file may hold, is raised to it.
    fn kv_limits(&self) -> kwaai_inference::kv::KvLimits;
}

impl ShardConfigExt for ShardConfig {
    fn kv_limits(&self) -> kwaai_inference::kv::KvLimits {
        let d = kwaai_inference::kv::KvLimits::default();
        kwaai_inference::kv::KvLimits {
            idle_secs: self
                .kv_idle_secs
                .filter(|&n| n > 0)
                .map_or(d.idle_secs, |n| n.max(crate::config::MIN_KV_IDLE_SECS)),
            max_sessions: self
                .kv_max_sessions
                .filter(|&n| n > 0)
                .map_or(d.max_sessions, |n| n as usize),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_ENABLE_QUIC, MIN_KV_IDLE_SECS};

    fn cfg(start: u32, blocks: u32, total_hint: &str) -> KwaaiNetConfig {
        KwaaiNetConfig {
            model: total_hint.to_string(), // name heuristic drives model_total_blocks()
            start_block: Some(start),
            blocks,
            ..KwaaiNetConfig::default()
        }
    }

    /// The config crate keeps its own copies of these, so it need not depend
    /// on the crates that define them. They must not drift.
    #[test]
    fn the_config_crate_mirrors_the_p2p_and_inference_constants() {
        assert_eq!(DEFAULT_ENABLE_QUIC, kwaai_p2p::config::DEFAULT_ENABLE_QUIC);
        assert_eq!(
            KwaaiNetConfig::default().quic(),
            kwaai_p2p::NetworkConfig::default().enable_quic
        );
        assert_eq!(MIN_KV_IDLE_SECS, kwaai_inference::kv::EVICTION_GRACE_SECS);
        for (ours, theirs) in [
            (Ipv6Mode::Auto, kwaai_p2p::Ipv6Mode::Auto),
            (Ipv6Mode::On, kwaai_p2p::Ipv6Mode::On),
            (Ipv6Mode::Off, kwaai_p2p::Ipv6Mode::Off),
        ] {
            assert_eq!(p2p_ipv6_mode(ours), theirs);
            assert_eq!(ours.to_string(), theirs.to_string());
            assert_eq!(
                serde_yaml::to_string(&ours).unwrap(),
                serde_yaml::to_string(&theirs).unwrap()
            );
        }
    }

    #[cfg(feature = "synthetic")]
    #[test]
    fn a_synthetic_model_counts_blocks_like_its_server() {
        use crate::synthetic::{serve_config, MODEL_PREFIX};
        // No `shard.synthetic` block: `--synthetic` serves the defaults, so the
        // name heuristic (70b → 80) must not apply.
        let mut c = cfg(0, 8, &format!("{MODEL_PREFIX}llama-70b"));
        let served = serve_config(true, &c).unwrap().unwrap();
        assert_eq!(c.model_total_blocks(), served.total_blocks as i32);
        c.shard.synthetic = Some(crate::synthetic::SyntheticConfig {
            total_blocks: 12,
            ..Default::default()
        });
        assert_eq!(c.model_total_blocks(), 12);
    }

    #[test]
    fn end_block_is_computed_from_the_effective_start() {
        let pinned = KwaaiNetConfig {
            start_block: Some(8),
            blocks: 8,
            ..Default::default()
        };
        assert_eq!(pinned.effective_end_block(), 16);
        let unpinned = KwaaiNetConfig {
            start_block: None,
            blocks: 8,
            ..Default::default()
        };
        assert_eq!(unpinned.effective_end_block(), 8, "unset starts at 0");
    }

    #[test]
    fn effective_end_block_no_clamp() {
        // 0 + 8 = 8 < 32 — no clamping needed
        let c = cfg(0, 8, "unsloth/Llama-3-8B");
        assert_eq!(c.effective_end_block(), 8);
    }

    #[test]
    fn effective_end_block_clamps_to_model_total() {
        // 8 + 32 = 40, but model has 32 blocks → clamped to 32
        let c = cfg(8, 32, "unsloth/Llama-3-8B");
        assert_eq!(c.effective_end_block(), 32);
    }

    #[test]
    fn effective_end_block_exact_fit() {
        // 0 + 32 = 32 == total — no clamping
        let c = cfg(0, 32, "unsloth/Llama-3-8B");
        assert_eq!(c.effective_end_block(), 32);
    }

    #[test]
    fn effective_end_block_70b_model() {
        // 70B has 80 blocks; 72 + 32 = 104 → clamped to 80
        let c = cfg(72, 32, "meta/Llama-2-70B");
        assert_eq!(c.effective_end_block(), 80);
    }

    /// The `ipv6` cargo feature has to be able to turn IPv6 *off*: a kwaainet
    /// built without it must not get it back through a dependency's default
    /// features. CI runs this with `--no-default-features`.
    #[test]
    fn the_ipv6_feature_reaches_kwaai_p2p() {
        assert_eq!(kwaai_p2p::IPV6_BUILD, cfg!(feature = "ipv6"));
        let want = if cfg!(feature = "ipv6") {
            kwaai_p2p::Ipv6Mode::Auto
        } else {
            kwaai_p2p::Ipv6Mode::Off
        };
        assert_eq!(KwaaiNetConfig::default().ipv6(), want);
    }

    #[test]
    fn shard_kv_limits_default_set_and_round_trip() {
        use kwaai_inference::kv::KvLimits;
        let mut cfg = KwaaiNetConfig::default();
        assert_eq!(cfg.shard.kv_limits(), KvLimits::default());
        assert_eq!(
            (
                KvLimits::default().idle_secs,
                KvLimits::default().max_sessions
            ),
            (600, 64)
        );
        cfg.set_key("shard.kv_idle_secs", "900").unwrap();
        cfg.set_key("shard.kv_max_sessions", "8").unwrap();
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("reload");
        assert_eq!(
            back.shard.kv_limits(),
            KvLimits {
                idle_secs: 900,
                max_sessions: 8
            }
        );
        let low: KwaaiNetConfig =
            serde_yaml::from_str("shard:\n  kv_idle_secs: 30\n").expect("parse");
        assert_eq!(low.shard.kv_limits().idle_secs, MIN_KV_IDLE_SECS);
    }

    #[test]
    fn plain_kb_names_are_accepted() {
        for name in ["default", "D6", "Manhattan_v3_df1R2", "my-kb", "a"] {
            assert!(validate_kb_name(name).is_ok(), "{name}");
        }
    }

    /// Each of these would put the KB's data dir somewhere other than
    /// `~/.kwaainet/rag/<name>`, or collide with `--kb all`.
    #[test]
    fn kb_names_that_are_not_a_plain_directory_are_refused() {
        let long = "x".repeat(65);
        for name in [
            "", "..", "../x", "../../x", "/tmp/x", "a/b", r"a\b", "C:x", "a.b", " a", "kb\0",
            "all", &long,
        ] {
            assert!(validate_kb_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn loopback_hosts_are_recognised_without_swallowing_global_v6() {
        for host in [
            "localhost",
            "http://localhost:11434",
            "127.0.0.1",
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
            "::1",
        ] {
            assert!(is_loopback_host(host), "{host} should read as loopback");
        }
        for host in [
            "p2p://auto",
            "http://198.18.0.20:8080",
            // The trap a bare `::1` substring test falls into.
            "http://[2606:4700::1111]:8080",
        ] {
            assert!(!is_loopback_host(host), "{host} should read as remote");
        }
    }
}

#[cfg(test)]
mod whole_model_readiness_tests {
    use super::*;

    /// Regression for #175: a node serving whole models over the Ollama proxy
    /// must announce ONLINE (2), not JOINING (1).
    ///
    /// `announce_state` gated only on `shard.ready`, which the block-sharding
    /// path writes and the macOS whole-model path deliberately does not — so a
    /// Mac that was serving perfectly well announced JOINING for as long as it
    /// ran. That put it off the map and, worse, out of `shard run`'s candidate
    /// set, which filters on `state == 2`.
    ///
    /// Serialised and env-scoped: these tests move a real sentinel under
    /// `KWAAINET_HOME`, so they must not run against a live node's run dir.
    #[test]
    fn whole_model_serving_announces_online() {
        let _env_lock = crate::config::HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("kwaai-wm-ready-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("KWAAINET_HOME", &tmp);

        // Neither mode ready: JOINING. This is the state the bug left a Mac in.
        ShardManager::clear_whole_model_ready();
        let _ = std::fs::remove_file(ShardManager::ready_file());
        assert!(!ShardManager::whole_model_is_ready());
        assert_eq!(
            crate::config_ext::announce_state(),
            1,
            "nothing to serve must stay JOINING"
        );

        // Whole-model serving, no block shard — the macOS stopgap.
        ShardManager::mark_whole_model_ready();
        assert!(ShardManager::whole_model_is_ready());
        assert_eq!(
            crate::config_ext::announce_state(),
            2,
            "a node serving whole models over the Ollama proxy is ONLINE"
        );

        // Losing Ollama must retract the claim rather than advertise a dead path.
        ShardManager::clear_whole_model_ready();
        assert_eq!(
            crate::config_ext::announce_state(),
            1,
            "clearing the sentinel must drop back to JOINING"
        );

        std::env::remove_var("KWAAINET_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// JOINING covers two different situations and the map has to tell them
    /// apart: a shard part-way through loading, and a node that will never load
    /// one. The live pid is this test process, which is certainly running.
    #[test]
    fn shard_loading_is_only_true_while_a_shard_process_loads() {
        let _env_lock = crate::config::HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("kwaai-loading-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("KWAAINET_HOME", &tmp);

        let shard = ShardManager::new();
        let _ = std::fs::remove_file(ShardManager::ready_file());
        shard.remove_pid();
        assert!(
            !crate::config_ext::announce_shard_loading(),
            "no shard process means nothing is loading"
        );

        shard.write_pid(std::process::id());
        assert!(
            crate::config_ext::announce_shard_loading(),
            "a live shard process with no ready sentinel is loading"
        );

        ShardManager::mark_whole_model_ready();
        assert!(
            !crate::config_ext::announce_shard_loading(),
            "a whole-model server is serving, not loading (#287)"
        );
        ShardManager::clear_whole_model_ready();

        std::fs::write(ShardManager::ready_file(), "").unwrap();
        assert!(
            !crate::config_ext::announce_shard_loading(),
            "a loaded shard is serving, not loading"
        );
        assert_eq!(crate::config_ext::announce_state(), 2);

        std::env::remove_var("KWAAINET_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Live check against this machine's actual Ollama, following the
    /// `live_*` convention: `#[ignore]` alone, because it is read-only against
    /// the network (localhost only) and writes its sentinel into an isolated
    /// `KWAAINET_HOME` rather than the running node's run dir.
    ///
    /// ```text
    /// cargo test -p kwaai-cli live_whole_model -- --ignored --nocapture
    /// ```
    ///
    /// This is the half the unit tests cannot cover: that the real
    /// `ollama::readiness` probe agrees with the sentinel, and that losing
    /// Ollama retracts the claim rather than leaving a dead path advertised.
    #[tokio::test]
    #[ignore = "probes the local Ollama on 11434"]
    // The guard is held across awaits deliberately: it serialises `KWAAINET_HOME`
    // for the whole test, and a single-threaded test runtime cannot deadlock on it.
    #[allow(clippy::await_holding_lock)]
    async fn live_whole_model_readiness_tracks_real_ollama() {
        let _env_lock = crate::config::HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("kwaai-wm-live-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("KWAAINET_HOME", &tmp);

        let port: u16 = std::env::var("KWAAI_OLLAMA_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(11434);

        match crate::ollama::readiness(port).await {
            Ok(models) => eprintln!("Ollama on {port} is serving {} model(s)", models.len()),
            Err(why) => {
                eprintln!("SKIPPED: Ollama on {port} is not ready ({why})");
                std::env::remove_var("KWAAINET_HOME");
                return;
            }
        }

        // Ollama up: the probe must mark us ready and the announcement must say ONLINE.
        ShardManager::clear_whole_model_ready();
        crate::ollama::refresh_whole_model_ready(port).await;
        assert!(
            ShardManager::whole_model_is_ready(),
            "a live Ollama must produce the whole-model sentinel"
        );
        assert_eq!(
            crate::config_ext::announce_state(),
            2,
            "with Ollama serving, this node announces ONLINE"
        );
        eprintln!("announce_state() = 2 (ONLINE) with Ollama up");

        // Ollama gone: the claim must be retracted, not left standing.
        crate::ollama::refresh_whole_model_ready(1).await;
        assert!(
            !ShardManager::whole_model_is_ready(),
            "an unreachable Ollama must clear the sentinel"
        );
        assert_eq!(
            crate::config_ext::announce_state(),
            1,
            "with Ollama gone, the node must stop claiming it can serve"
        );
        eprintln!("announce_state() = 1 (JOINING) with Ollama unreachable");

        std::env::remove_var("KWAAINET_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The two sentinels stay distinct: whole-model readiness must not make
    /// `shard_is_ready()` true, because its callers act on the block range that
    /// implies, and a whole-model node has none.
    #[test]
    fn whole_model_readiness_does_not_imply_a_block_shard() {
        let _env_lock = crate::config::HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("kwaai-wm-distinct-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("KWAAINET_HOME", &tmp);

        let _ = std::fs::remove_file(ShardManager::ready_file());
        ShardManager::mark_whole_model_ready();

        assert!(ShardManager::whole_model_is_ready());
        assert!(
            !ShardManager::shard_is_ready(),
            "the whole-model sentinel must not be mistaken for a loaded block shard"
        );
        assert_ne!(
            ShardManager::ready_file(),
            ShardManager::whole_model_ready_file(),
            "the two sentinels must be separate files"
        );

        ShardManager::clear_whole_model_ready();
        std::env::remove_var("KWAAINET_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
