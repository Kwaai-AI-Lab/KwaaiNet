//! Starts the right program, and creates and connects the domains.

mod grpc_server;
mod node;
mod node_native;
use kwaai_cli::announce;
use kwaai_cli::capacity_lease;
use kwaai_cli::cli;
use kwaai_cli::config;
use kwaai_cli::config_ext;
use kwaai_cli::daemon;
use kwaai_cli::dht_records;
use kwaai_cli::hf;
use kwaai_cli::identity;
use kwaai_cli::inference_mux;
#[cfg(feature = "llama-cpp")]
use kwaai_cli::llama_local;
use kwaai_cli::ollama;
use kwaai_cli::ollama_proxy;
use kwaai_cli::peer_cache;
use kwaai_cli::peers_view;
#[cfg(feature = "rag")]
use kwaai_cli::rag_cmd;
use kwaai_cli::reputation;
use kwaai_cli::routing;
use kwaai_cli::service;
use kwaai_cli::shard_cmd;
use kwaai_cli::storage_rpc;
use kwaai_cli::supervisor;
use kwaai_cli::throughput;
use kwaai_cli::updater;
use kwaai_cli::vpk;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use cli::{Cli, Command, StartOverrides};
use config::KwaaiNetConfig;
use kwaai_cli::commands::{self, NodeFuture};

/// Add the binary's directory to the library search path so bundled CUDA
/// runtime libraries (.so/.dll) are found by what loads after start-up: child
/// processes and anything dlopen'd. On Linux it cannot help the libraries this
/// binary links, which the loader resolves before `main`; the CUDA build finds
/// those through its RPATH `$ORIGIN` (#240).
fn setup_cuda_library_path() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let Some(_dir) = exe.parent() else { return };

    #[cfg(target_os = "linux")]
    {
        let dir_str = _dir.to_string_lossy();
        let key = "LD_LIBRARY_PATH";
        match std::env::var(key) {
            Ok(existing) if existing.contains(&*dir_str) => {}
            Ok(existing) => {
                std::env::set_var(key, format!("{dir_str}:{existing}"));
            }
            Err(_) => {
                std::env::set_var(key, &*dir_str);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let dir_str = _dir.to_string_lossy();
        let key = "PATH";
        if let Ok(existing) = std::env::var(key) {
            if !existing.contains(&*dir_str) {
                std::env::set_var(key, format!("{dir_str};{existing}"));
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    setup_cuda_library_path();
    let cli = Cli::parse();

    // Initialise logging: RUST_LOG wins, then `log_level` from config.yaml,
    // then info. The config key used to be read only to print it back.
    let (default_filter, level_warning) =
        default_log_filter(config::KwaaiNetConfig::peek_log_level().as_deref());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&default_filter)),
        )
        .init();
    if let Some(msg) = level_warning {
        tracing::warn!("{msg}");
    }

    match cli.command {
        // -------------------------------------------------------------------
        // Internal: run the native node (used in daemon mode)
        // -------------------------------------------------------------------
        // It reads config.yaml without creating it: a bootstrap or a
        // container runs with no config file, and is not given one.
        Command::RunNode(args) => {
            let mut cfg = KwaaiNetConfig::load()?;
            args.overrides.apply_to(&mut cfg);
            node::run_node(&cfg, &args.overrides).await?;
        }
        // Everything else is a command.
        command => commands::run(command, run_node_here).await?,
    }
    Ok(())
}

/// Runs the node in this process: what `start` without `--daemon` does once
/// its command code has printed the plan.
fn run_node_here<'a>(cfg: &'a KwaaiNetConfig, overrides: &'a StartOverrides) -> NodeFuture<'a> {
    Box::pin(node::run_node(cfg, overrides))
}

/// The log filter when RUST_LOG is unset: the configured level for kwaainet's
/// own crates (`kwaainet`, `kwaai_*`), dependencies at info, and the noisy
/// index crates no louder than warn. An unknown level falls back to info and
/// returns a warning to log once the subscriber is up.
fn default_log_filter(level: Option<&str>) -> (String, Option<String>) {
    let (level, warning) = match level.map(str::trim).filter(|l| !l.is_empty()) {
        None => ("info", None),
        Some(l) => match config::parse_log_level(l) {
            Some(l) => (l, None),
            None => (
                "info",
                Some(format!(
                    "config log_level '{l}' is not one of {}; using info",
                    config::LOG_LEVELS.join(", ")
                )),
            ),
        },
    };
    // min(level, warn): at error/off the index crates go quiet too.
    let rank = |l: &str| config::LOG_LEVELS.iter().position(|x| *x == l).unwrap();
    let pin = config::LOG_LEVELS[rank(level).min(rank("warn"))];
    // `kwaai=` is a target prefix: it covers `kwaainet` and every `kwaai_*` crate.
    let filter = format!("info,hnsw_rs={pin},kwaai_storage={pin},tantivy={pin},kwaai={level}");
    (filter, warning)
}

#[cfg(test)]
mod log_filter_tests {
    use super::default_log_filter;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::EnvFilter;

    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Whether one event at (target, level) gets through the filter: the
    /// tests check what the subscriber does, not the string.
    fn hits(filter: &str, target: &str, level: tracing::Level) -> bool {
        let buf = Buf::default();
        let sink = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_env_filter(EnvFilter::new(filter))
            .finish();
        tracing::subscriber::with_default(sub, || emit(target, level));
        let written = !buf.0.lock().unwrap().is_empty();
        written
    }

    macro_rules! emit_all {
        ($target:expr, $level:expr, $($t:literal),*) => {
            match $target {
                $($t => match $level {
                    tracing::Level::ERROR => tracing::error!(target: $t, "hit"),
                    tracing::Level::WARN => tracing::warn!(target: $t, "hit"),
                    tracing::Level::INFO => tracing::info!(target: $t, "hit"),
                    tracing::Level::DEBUG => tracing::debug!(target: $t, "hit"),
                    tracing::Level::TRACE => tracing::trace!(target: $t, "hit"),
                },)*
                other => panic!("no probe for target {other}"),
            }
        };
    }

    // `target:` must be a literal, so dispatch on the target string.
    fn emit(target: &str, level: tracing::Level) {
        emit_all!(
            target,
            level,
            "kwaainet::node",
            "kwaai_p2p::swarm",
            "kwaai_storage::index",
            "hnsw_rs::hnsw",
            "libp2p_swarm",
            "quinn::connection"
        );
    }

    #[test]
    fn the_configured_level_drives_the_filter() {
        assert!(default_log_filter(Some("debug")).0.ends_with("kwaai=debug"));
        assert!(default_log_filter(Some("DEBUG")).0.ends_with("kwaai=debug"));
        assert!(default_log_filter(None).0.ends_with("kwaai=info"));
        assert!(default_log_filter(Some("  ")).0.ends_with("kwaai=info"));
    }

    #[test]
    fn unknown_levels_fall_back_to_info_with_a_warning() {
        for typo in ["warning", "verbose"] {
            let (filter, warning) = default_log_filter(Some(typo));
            assert!(warning.unwrap().contains(typo));
            // Not silently blind: kwaainet's own error and info still print.
            assert!(hits(&filter, "kwaainet::node", tracing::Level::ERROR));
            assert!(hits(&filter, "kwaainet::node", tracing::Level::INFO));
            assert!(!hits(&filter, "kwaainet::node", tracing::Level::DEBUG));
        }
        assert!(default_log_filter(Some("debug")).1.is_none());
    }

    #[test]
    fn off_is_really_off() {
        let (filter, _) = default_log_filter(Some("off"));
        for target in ["kwaainet::node", "kwaai_storage::index", "hnsw_rs::hnsw"] {
            assert!(!hits(&filter, target, tracing::Level::ERROR), "{target}");
        }
        let (filter, _) = default_log_filter(Some("error"));
        assert!(hits(&filter, "hnsw_rs::hnsw", tracing::Level::ERROR));
        assert!(!hits(&filter, "hnsw_rs::hnsw", tracing::Level::WARN));
    }

    #[test]
    fn the_level_applies_to_our_crates_and_not_to_dependencies() {
        let (filter, _) = default_log_filter(Some("trace"));
        assert!(hits(&filter, "kwaainet::node", tracing::Level::TRACE));
        assert!(hits(&filter, "kwaai_p2p::swarm", tracing::Level::TRACE));
        // The noisy index crates stay pinned at warn, even inside kwaai_*.
        assert!(!hits(&filter, "kwaai_storage::index", tracing::Level::INFO));
        assert!(hits(&filter, "kwaai_storage::index", tracing::Level::WARN));
        // Dependencies keep the previous default of info.
        for dep in ["libp2p_swarm", "quinn::connection"] {
            assert!(hits(&filter, dep, tracing::Level::INFO), "{dep}");
            assert!(!hits(&filter, dep, tracing::Level::DEBUG), "{dep}");
        }
    }
}
