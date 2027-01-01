//! Turns a typed command into calls and prints the result.

// These modules were private to the binary until it moved to `kwaainet`, so
// lints for exported APIs never ran on them. `new()` constructors that read
// the environment (`DaemonManager::new` creates the run directory) should not
// gain a `Default` that does the same behind a trait.
#![allow(clippy::new_without_default)]

pub mod announce;
pub mod api;
pub mod block_rpc;
pub mod calibration;
pub mod capacity_lease;
#[cfg(feature = "rag")]
pub mod chat_ui;
pub mod circuit_breaker;
pub mod cli;
pub mod commands;
pub use kwaai_config as config;
pub mod config_ext;
pub use kwaai_p2p::dht_records;
pub mod display;
#[cfg(feature = "rag")]
pub mod eval_dump;
pub mod health;
pub mod hf;
pub mod hive;
pub mod identity;
pub mod inference_mux;
pub mod llama_local;
pub mod map;
pub mod monitor;
pub mod node_control;
pub mod ollama;
pub mod ollama_proxy;
pub mod p2p_cmd;
pub use kwaai_p2p::{peer_cache, peers_view, placement};
pub mod progress;
#[cfg(feature = "rag")]
pub mod rag_api;
#[cfg(feature = "rag")]
pub mod rag_cmd;
pub mod rebalancer;
pub use kwaai_trust::reputation;
pub mod reputation_cmd;
pub mod routing;
pub mod run_cmd;
pub mod shard_api;
pub mod shard_cmd;
pub mod socket_peer_rpc;
#[cfg(feature = "storage")]
pub mod storage;
#[cfg(feature = "storage")]
pub mod storage_rpc;
#[cfg(feature = "synthetic")]
pub mod synthetic;
pub mod throughput;
pub mod uninstall;
pub mod vpk;
pub mod vpk_bench;
pub mod workers;

// The daemon's own modules, where the commands have always found them.
pub use kwaai_daemon::{daemon, service, supervisor, updater};
