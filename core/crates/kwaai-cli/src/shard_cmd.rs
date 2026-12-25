//! Distributed block sharding commands.
//!
//! Implements `kwaainet shard <subcommand>`:
//!
//! - **serve**  — Load model shard and register inference RPC handler with p2pd.
//! - **run**    — Discover block circuit from DHT and run distributed inference.
//! - **status** — Show local shard configuration from config.yaml.
//! - **chain**  — Query DHT and display block coverage table.
//!
//! # Architecture
//!
//! ```text
//! kwaainet shard serve  →  TransformerShard  →  P2PClient::add_unary_handler
//! kwaainet shard run    →  discover_chain (DHT)  →  call_block_forward (RPC)
//! ```

use anyhow::{bail, Context, Result};
use kwaai_hivemind_dht::protocol::{FindRequest, FindResponse, NodeInfo, RequestAuthInfo};
use kwaai_inference::{DeviceType, TransformerShard};
use kwaai_p2p::NetworkConfig;
use kwaai_p2p_daemon::{P2PClient, DEFAULT_SOCKET_NAME};
use libp2p::PeerId;
use prost::Message as _;
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::RwLock;

use crate::announce::decode_server_info_ext;
use crate::block_rpc::{
    f16_bytes_to_tensor, make_block_rpc_handler, token_ids_to_bytes, InferenceRequest, LoadedShard,
    PayloadType, ShardCell,
};
use crate::cli::{
    CircuitAction, CircuitCloseArgs, CircuitCreateArgs, ShardAction, ShardArgs, ShardChainArgs,
    ShardDownloadArgs, ShardRunArgs, ShardServeArgs,
};
use crate::config::{KwaaiNetConfig, LocalRoute, DEFAULT_MAX_TOKENS};
use crate::display::*;
use crate::hf;
use crate::reputation::ReputationStore;
use crate::routing::conversation_cache::{
    decide, unix_ms, CacheReport, CacheState, ConversationCache, TurnLedger,
};
pub use crate::routing::{ChainPositionError, HopTiming};
use crate::routing::{KvRefused, RouteMode, Router};

// ── Entrypoint ────────────────────────────────────────────────────────────────

/// Outcome of a `cmd_shard_serve` invocation.
enum ShardServeExit {
    /// User pressed Ctrl-C — stop serving entirely.
    UserStop,
    /// Rebalancer signalled that blocks should move — re-run serve with `--auto`.
    Rebalance,
}

/// The node closed the connection our handlers were registered on, so it no
/// longer routes anything to this process — yet it would go on announcing our
/// blocks, and the process would look healthy, until someone restarted it.
/// Exiting non-zero hands that to the supervisor, which restarts the shard
/// with its handlers registered again (#296).
fn handlers_lost() -> anyhow::Error {
    anyhow::anyhow!(
        "the node closed this shard's handler connection, so it no longer receives \
         requests — exiting so the supervisor restarts it"
    )
}

pub async fn run(args: ShardArgs) -> Result<()> {
    match args.action {
        ShardAction::Serve(mut a) => {
            // When --auto-rebalance is active we loop: after each rebalance
            // signal we re-run cmd_shard_serve so pick_gap_blocks() re-queries
            // the DHT and loads a fresh shard at the new block range.
            loop {
                match cmd_shard_serve(a.clone()).await? {
                    ShardServeExit::UserStop => break,
                    ShardServeExit::Rebalance => {
                        print_info("Rebalancing — re-discovering gap and reloading shard…");
                        // Force the gap re-query. Re-entering with the original
                        // args would not do it: #124 writes the assigned range
                        // back to config, so the next pass sees a recorded
                        // range, skips auto-assign and reloads the *same*
                        // blocks — a rebalance that reloads the model and moves
                        // nothing, repeating every interval. `--auto` is the
                        // documented override for exactly this.
                        a.auto = true;
                    }
                }
            }
            Ok(())
        }
        ShardAction::Run(a) => cmd_shard_run(a).await,
        ShardAction::Status => cmd_shard_status().await,
        ShardAction::Chain(a) => cmd_shard_chain(a).await,
        ShardAction::Api(a) => crate::shard_api::run(a).await,
        ShardAction::Download(a) => cmd_shard_download(a).await,
        ShardAction::Gap => cmd_shard_gap().await,
        ShardAction::Circuit(action) => match action {
            CircuitAction::Create(a) => cmd_circuit_create(a).await,
            CircuitAction::List => cmd_circuit_list().await,
            CircuitAction::Close(a) => cmd_circuit_close(a).await,
        },
    }
}

// ── download ──────────────────────────────────────────────────────────────────

pub async fn cmd_shard_download(args: ShardDownloadArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let model_id = args.model.as_deref().unwrap_or(&cfg.model).to_string();

    print_box_header("Downloading HuggingFace Model");
    println!("  Model: {}", model_id);
    println!();

    let snapshot_dir = match (args.start_block, args.blocks) {
        (Some(start), Some(blocks)) => {
            let total = cfg.model_total_blocks() as usize;
            let end = (start + blocks).min(total);
            let is_first = start == 0;
            let is_last = end >= total;
            println!(
                "  Blocks: [{}, {}) of {} (selective download)",
                start, end, total
            );
            println!();
            hf::download_for_blocks(
                &model_id,
                start,
                end,
                is_first,
                is_last,
                args.hf_token.as_deref(),
            )
            .await?
        }
        _ => hf::download(&model_id, args.hf_token.as_deref()).await?,
    };

    println!();
    print_success(&format!("Saved to: {}", snapshot_dir.display()));
    print_info(&format!(
        "Start serving: kwaainet shard serve --model-path \"{}\"",
        snapshot_dir.display()
    ));
    print_separator();
    Ok(())
}

// ── gap (dry-run gap detection) ───────────────────────────────────────────────

/// Dry-run gap detection: show what block range this node would auto-assign
/// without loading a model or registering an RPC handler.  Exit immediately.
/// Use this to validate gap detection locally in seconds.
async fn cmd_shard_gap() -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let daemon_addr = daemon_socket();
    let mut client = P2PClient::connect(&daemon_addr)
        .await
        .context("Cannot connect to node — start it first with `kwaainet start --daemon`")?;
    let peer_id_hex = client
        .identify()
        .await
        .context("Failed to get local peer ID")?;
    let our_peer_id =
        PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;

    let total = cfg.model_total_blocks() as usize;
    let target_blocks = cfg.blocks as usize;
    let prefix = cfg.effective_dht_prefix();
    let bootstrap_peers: Vec<String> = if cfg.initial_peers.is_empty() {
        NetworkConfig::with_petals_bootstrap().bootstrap_peers
    } else {
        cfg.initial_peers.clone()
    };

    print_box_header("🔍 Gap Detection Dry-Run");
    println!("  Peer ID:      {}", our_peer_id.to_base58());
    println!("  DHT prefix:   {}", prefix);
    println!("  Total blocks: {}", total);
    println!("  Target blocks:{}", target_blocks);
    println!();

    // Run discovery (includes retry on empty chain).
    print_info("Querying DHT…");
    let chain = discover_chain(&mut client, &our_peer_id, &prefix, total, &bootstrap_peers).await;
    let chain = if chain.is_empty() {
        print_info("DHT returned no peers — waiting 5 s and retrying…");
        tokio::time::sleep(Duration::from_secs(5)).await;
        discover_chain(&mut client, &our_peer_id, &prefix, total, &bootstrap_peers).await
    } else {
        chain
    };

    let others: Vec<_> = chain.iter().filter(|e| e.peer_id != our_peer_id).collect();
    println!("  Other nodes visible: {}", others.len());
    for e in &others {
        println!(
            "    {} → [{}, {})",
            e.peer_id.to_base58(),
            e.start_block,
            e.end_block
        );
    }
    println!();

    let (start, end) =
        crate::rebalancer::pick_gap_from_chain(&chain, &our_peer_id, total, target_blocks);

    let is_gap = chain
        .iter()
        .filter(|e| e.peer_id != our_peer_id)
        .any(|_| true)
        && {
            let mut cov = vec![0usize; total];
            for e in chain.iter().filter(|e| e.peer_id != our_peer_id) {
                for c in &mut cov[e.start_block.min(total)..e.end_block.min(total)] {
                    *c += 1;
                }
            }
            cov.iter().copied().min().unwrap_or(0) == 0
        };

    if others.is_empty() {
        print_success(&format!(
            "Would serve [{start}, {end}) — first node on network"
        ));
    } else if is_gap {
        print_success(&format!(
            "Would serve [{start}, {end}) — fills a genuine gap"
        ));
    } else {
        print_success(&format!(
            "Would serve [{start}, {end}) — joins as redundant (network fully covered)"
        ));
    }
    print_separator();
    Ok(())
}

// ── serve ─────────────────────────────────────────────────────────────────────

/// Serve the whole model through the local Ollama instead of serving blocks.
///
/// The macOS path — see the rationale at the call site in `cmd_shard_serve`.
///
/// Registers only the proxy protocols, so this node is reachable for
/// whole-model inference at `p2p://<peer-id>` but never advertises a block
/// range. Refuses outright when Ollama cannot serve, rather than idling: a node
/// that looks available and answers slowly (or not at all) is worse than one
/// that is plainly absent, which is the same reasoning as not advertising slow
/// blocks in the first place.
async fn serve_whole_model_via_ollama(cfg: &KwaaiNetConfig) -> Result<ShardServeExit> {
    print_box_header("🍎 KwaaiNet Whole-Model Server (macOS)");
    println!("  Backend: Ollama on localhost:{}", cfg.ollama_port);
    println!("  Mode:    whole model, no block range");
    println!();

    let models = match crate::ollama::readiness(cfg.ollama_port).await {
        Ok(models) => models,
        Err(why) => {
            print_error(&format!("Cannot serve: {why}"));
            // An MLX build already said why it is not serving blocks.
            if !mlx_here() {
                print_info("To serve blocks anyway: kwaainet shard serve --force-blocks");
            }
            print_separator();
            bail!("Ollama is not ready — refusing to advertise a path we cannot serve");
        }
    };
    print_success(&format!("Ollama ready — serving: {}", models.join(", ")));

    let daemon_addr = daemon_socket();
    let client = match P2PClient::connect(&daemon_addr).await {
        Ok(c) => c,
        Err(_) => {
            print_error("Cannot connect to the KwaaiNet node — is it running?");
            print_info("Start it:     kwaainet start --daemon");
            print_separator();
            bail!("KwaaiNet node is not running");
        }
    };

    // One lease table per process, matching the block path — it gates concurrent
    // dispatch to this node's Ollama regardless of which transport asked.
    let lease_max_concurrent = std::env::var("OLLAMA_NUM_PARALLEL")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(crate::capacity_lease::DEFAULT_MAX_CONCURRENT);
    let lease_table =
        crate::capacity_lease::LeaseTable::new(cfg.model.clone(), lease_max_concurrent);
    let _sweep = lease_table.spawn_periodic_sweep(std::time::Duration::from_secs(5));

    // `run-node` registers this same protocol at startup (`node.rs`,
    // `node_native.rs`), so on a Mac the node is *already* serving whole-model
    // inference before `shard serve` is ever run. Registering again is a
    // conflict, not a failure — report it plainly rather than erroring, and
    // rather than swallowing it with `let _` as the block path does.
    let proxy_handler = crate::ollama_proxy::make_ollama_proxy_handler(lease_table.clone());
    match client
        .add_unary_handler(
            crate::ollama_proxy::OLLAMA_PROXY_PROTO,
            proxy_handler,
            false,
        )
        .await
    {
        Ok(_) => print_success("Serving whole-model inference over /kwaai/ollama-proxy/1.0.0"),
        Err(e) if e.to_string().contains("already set") => {
            print_success("The node is already serving whole-model inference");
            print_info("/kwaai/ollama-proxy/1.0.0 was registered by `kwaainet run-node`.");
            print_info("On macOS `shard serve` is not required — the node serves without it.");
        }
        Err(e) => return Err(e).context("Failed to register the Ollama proxy handler"),
    }
    print_info("This node does not advertise a block range — by design on macOS.");
    print_separator();

    tokio::select! {
        _ = crate::supervisor::stop_requested() => {}
        _ = client.persistent_closed() => return Err(handlers_lost()),
    }
    println!();
    print_info("Stopping whole-model server…");
    Ok(ShardServeExit::UserStop)
}

/// `shard.backend: auto` on macOS: MLX blocks on an MLX build whose weights are
/// already local. Never downloads; without them the Mac serves the whole model.
fn auto_serves_mlx(mlx_build: bool, weights_local: bool) -> bool {
    mlx_build && weights_local
}

/// An MLX build on macOS 14+. On 11–13 an MLX build behaves like an Intel one.
fn mlx_here() -> bool {
    #[cfg(mlx)]
    return kwaai_inference::mlx_shard::os_supported().is_ok();
    #[cfg(not(mlx))]
    false
}

/// Whether MLX can run here; failing (e.g. an unwritable home), `auto` keeps Ollama.
fn mlx_starts() -> bool {
    #[cfg(mlx)]
    return kwaai_inference::mlx_shard::mlx_available();
    #[cfg(not(mlx))]
    false
}

/// Whether the operator asked for a block range. Config `blocks` always has a
/// default, so only the flags and an operator-pinned `start_block` count.
fn range_is_pinned(start_block: Option<u32>, blocks: Option<u32>, cfg: &KwaaiNetConfig) -> bool {
    start_block.is_some() || blocks.is_some() || cfg.start_block_user_pinned()
}

async fn cmd_shard_serve(args: ShardServeArgs) -> Result<ShardServeExit> {
    crate::supervisor::watch_parent_from_start();
    let cfg = KwaaiNetConfig::load_or_create()?;

    if crate::daemon::ShardManager::new().is_running() {
        print_warning("A shard server is already running (started via `kwaainet start --shard`).");
        print_info("If intentional, proceed — DHT announcements will overlap.");
    }
    // Tracked from the first moment, not from model load minutes later:
    // `status` and the orphan sweep know a child only by this file.
    if crate::supervisor::is_supervised() {
        crate::daemon::ShardManager::new().write_pid(std::process::id());
    }

    // A flag applies to this run; the daemon's child gets `shard.backend`.
    let mut backend = args.backend(&cfg);
    #[cfg(feature = "synthetic")]
    let synthetic = crate::synthetic::serve_config(args.synthetic, &cfg)?;
    #[cfg(not(feature = "synthetic"))]
    let synthetic: Option<std::convert::Infallible> = None;
    if cfg!(target_os = "macos")
        && backend == crate::config::ShardBackend::Auto
        && synthetic.is_none()
    {
        let weights_local = args.model_path.is_some() || hf::resolve_snapshot(&cfg.model).is_ok();
        if auto_serves_mlx(mlx_here(), weights_local) && mlx_starts() {
            print_info("Serving blocks with MLX (shard.backend: auto on Apple Silicon)");
            backend = crate::config::ShardBackend::Mlx;
        } else {
            if mlx_here() && !weights_local {
                print_info(&format!(
                    "No local weights for {}, so serving the whole model through Ollama. \
                     To serve blocks with MLX: kwaainet shard download",
                    cfg.model
                ));
            } else if mlx_here() {
                print_warning("MLX could not start, so serving the whole model through Ollama.");
            }
            if range_is_pinned(args.start_block, args.blocks, &cfg) {
                print_warning("A block range is set, but this node serves the whole model — it is ignored (#117).");
                print_info("To serve that range: --mlx (Apple Silicon) or --force-blocks");
            }
            return serve_whole_model_via_ollama(&cfg).await;
        }
    }
    let mlx = backend == crate::config::ShardBackend::Mlx;
    if mlx && !cfg!(mlx) {
        bail!("--mlx needs Apple Silicon and a binary built with `--features mlx` (releases are)");
    }

    let target_blocks = snap_to_valid_blocks(args.blocks.unwrap_or(cfg.blocks) as usize);

    // ── Gap detection — also yields a P2PClient we reuse for handler registration
    // to avoid a drop/reconnect race that causes "early eof" from p2pd.
    // Auto-assign only when nothing has pinned a range — neither `--start-block`
    // on the command line nor `start_block` in config. Consulting only the CLI
    // flag was #116: a node with `start_block` configured was reassigned anyway
    // and had its config overwritten, so config-based pinning did not work at
    // all. `--auto` still forces a fresh gap query.
    let pinned = args.start_block.is_some() || cfg.start_block_pinned();
    let (start_block, end_block, initial_client) = if !args.no_auto && (args.auto || !pinned) {
        let daemon_addr = daemon_socket();
        let mut qc = P2PClient::connect(&daemon_addr)
            .await
            .context("Cannot connect to node — start it first with `kwaainet start --daemon`")?;
        let peer_id_hex = qc.identify().await.context("Failed to get local peer ID")?;
        let our_peer_id =
            PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;
        let total = cfg.model_total_blocks() as usize;
        let prefix_owned = cfg.effective_dht_prefix();
        let prefix = prefix_owned.as_str();
        let bootstrap_peers: Vec<String> = if cfg.initial_peers.is_empty() {
            NetworkConfig::with_petals_bootstrap().bootstrap_peers
        } else {
            cfg.initial_peers.clone()
        };

        // Stagger: spread DHT queries across 0–8 s using the last byte of our
        // peer ID.  Prevents nodes started simultaneously from all querying
        // before any announcement has propagated and all landing on block 0.
        let stagger_ms = (our_peer_id.to_bytes().last().copied().unwrap_or(0) as u64 % 8) * 1000;
        if stagger_ms > 0 {
            print_info(&format!(
                "Staggering DHT query by {}s (peer-ID jitter)…",
                stagger_ms / 1000
            ));
            tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
        }

        print_info(&format!(
            "Querying DHT for gap in {} ({} blocks)…",
            prefix, total
        ));
        let (s, e) = pick_gap_blocks(
            &mut qc,
            &our_peer_id,
            prefix,
            total,
            target_blocks,
            &bootstrap_peers,
        )
        .await?;
        print_success(&format!("Auto-assigned blocks [{}, {})", s, e));

        // Persist the *whole* assigned range, not just its start. Writing
        // `start_block` alone left `blocks` at whatever it happened to be, so a
        // node assigned [8, 16) with `blocks: 32` already in config ended up
        // storing [8, 32) — a range nothing chose, disagreeing with both the
        // assignment and what the running process announces.
        let assigned_blocks = (e - s) as u32;
        if Some(s as u32) != cfg.start_block || assigned_blocks != cfg.blocks {
            // First-ever auto-assignment for this node — explain what just got
            // written to config.yaml before it happens, since nothing else
            // ever tells the operator this range now persists across restarts.
            let first_assignment = cfg.start_block.is_none();
            let mut updated = cfg.reloaded();
            // Records a pin, so the next start keeps this range instead of
            // re-querying the DHT and possibly moving again.
            updated.start_block = Some(s as u32);
            updated.blocks = assigned_blocks;
            // Auto-assigned, not operator-chosen: keeps the range stable across
            // restarts without telling the rebalancer this node is placed.
            updated.start_block_auto = true;
            updated.save().context("Failed to save config.yaml")?;
            print_info(&format!(
                "Updated config.yaml — pinned [{s}, {e}), signalling daemon to re-announce…"
            ));
            if first_assignment {
                print_info(
                    "This range will be reused on future starts, but it can still move \
                     automatically if the network's coverage needs change. To fix it in \
                     place instead, run: kwaainet config set start_block <n>",
                );
            }
            crate::daemon::DaemonManager::new().signal_reannounce();
        }

        // Reuse qc for handler registration — avoids a drop/reconnect race
        // that causes "early eof" from p2pd on rapid reconnect.
        (s, e, Some(qc))
    } else {
        // Explicit range: --start-block N was given, or --no-auto was passed.
        // Falls back to config.start_block when neither --start-block nor --no-auto gave a value.
        let s = args.start_block.unwrap_or_else(|| cfg.start_block()) as usize;
        let total = cfg.model_total_blocks() as usize;
        let e = (s + target_blocks).min(total);
        let mut updated = cfg.reloaded();
        updated.start_block = Some(s as u32);
        updated.blocks = (e - s) as u32;
        // --start-block / --no-auto is a deliberate placement; the rebalancer
        // must not move this node.
        updated.start_block_auto = false;
        if updated.start_block != cfg.start_block || updated.blocks != cfg.blocks {
            updated.save().context("Failed to save config.yaml")?;
            print_info("Updated config.yaml — signalling daemon to re-announce…");
            crate::daemon::DaemonManager::new().signal_reannounce();
        }
        (s, e, None::<P2PClient>)
    };

    // Detect device early (before any model I/O).
    let device_type = if args.no_gpu {
        DeviceType::Cpu
    } else if args.use_gpu {
        DeviceType::require_gpu().context("--use-gpu was specified but no GPU is available")?
    } else if cfg.use_gpu {
        DeviceType::detect_best_logged()
    } else {
        DeviceType::Cpu
    };
    let device = device_type
        .to_candle_device()
        .context("Failed to create compute device")?;

    // ── Phase 1 complete — connect to p2pd and register placeholder handler ──
    // The node will appear on the map immediately while the model loads in the
    // background.  Inference requests arriving before loading completes receive
    // a structured "warming up" error response.
    let daemon_addr = daemon_socket();
    let mut client = match initial_client {
        Some(c) => c,
        None => match P2PClient::connect(&daemon_addr).await {
            Ok(c) => c,
            Err(_) => {
                print_error("Cannot connect to the KwaaiNet node — is it running?");
                print_info("Start it:     kwaainet start --daemon");
                print_info("Check status: kwaainet status");
                print_info("View logs:    kwaainet logs --follow");
                print_separator();
                bail!("KwaaiNet node is not running");
            }
        },
    };

    // Shared cell: None until the background load task writes Some(shard).
    let shard_cell: ShardCell = Arc::new(RwLock::new(None));

    let handler = make_block_rpc_handler(shard_cell.clone(), device.clone());
    client
        .add_unary_handler(crate::block_rpc::INFERENCE_PROTO, handler, false)
        .await
        .context("Failed to register inference handler with p2pd")?;
    // Not fatal: without it, chain originators fall back to star.
    if cfg.shard.forward_chain.serve {
        if let Err(e) = crate::routing::forward_chain::serve::register_chain_handler(
            &client,
            &daemon_addr,
            shard_cell.clone(),
            device.clone(),
        )
        .await
        {
            print_warning(&format!("Forward chain not served: {e:#}"));
        }
    }

    // Capacity Lease admission gate for this shard-server process — see the
    // matching construction in node.rs's run_node() for the full rationale
    // (one table per process, shared by every transport dispatching to this
    // node's local Ollama instance).
    let lease_max_concurrent = std::env::var("OLLAMA_NUM_PARALLEL")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(crate::capacity_lease::DEFAULT_MAX_CONCURRENT);
    let lease_table =
        crate::capacity_lease::LeaseTable::new(cfg.model.clone(), lease_max_concurrent);
    let _lease_sweep_handle = lease_table.spawn_periodic_sweep(std::time::Duration::from_secs(5));

    // Ollama proxy — lets remote nodes route LLM requests to our local Ollama.
    let proxy_handler = crate::ollama_proxy::make_ollama_proxy_handler(lease_table.clone());
    let _ = client
        .add_unary_handler(
            crate::ollama_proxy::OLLAMA_PROXY_PROTO,
            proxy_handler,
            false,
        )
        .await;

    // Shard proxy — lets remote nodes route requests to our local shard API (no Ollama needed).
    let shard_proxy_handler = crate::ollama_proxy::make_shard_proxy_handler();
    let _ = client
        .add_unary_handler(
            crate::ollama_proxy::SHARD_PROXY_PROTO,
            shard_proxy_handler,
            false,
        )
        .await;

    // Capacity-lease unary handler — lets p2p:// (non-persistent-stream)
    // callers negotiate a slot once per resolve_inference_urls() call.
    let lease_handler = crate::capacity_lease::make_capacity_lease_handler(lease_table.clone());
    let _ = client
        .add_unary_handler(
            crate::capacity_lease::CAPACITY_LEASE_PROTO,
            lease_handler,
            false,
        )
        .await;

    // Inference mux — concurrent multiplexed inference via persistent stream.
    // Retry with backoff: p2pd may still be reconnecting to the relay on startup.
    let _mux_handle = {
        let mut handle = None;
        for attempt in 0..5u32 {
            match crate::inference_mux::start_inference_mux_server(&mut client, lease_table.clone())
                .await
            {
                Ok(h) => {
                    handle = Some(h);
                    break;
                }
                Err(e) => {
                    let delay = std::time::Duration::from_millis(500 * (1u64 << attempt));
                    if attempt < 4 {
                        tracing::warn!(
                            "inference-mux server failed to start: {e} — retrying in {delay:?}"
                        );
                        tokio::time::sleep(delay).await;
                    } else {
                        tracing::warn!(
                            "inference-mux server failed to start after 5 attempts: {e}"
                        );
                    }
                }
            }
        }
        handle
    };

    print_box_header("🧩 KwaaiNet Shard Server");
    println!("  Blocks:      [{}, {})", start_block, end_block);
    if mlx {
        println!("  Device:      MLX (Apple Silicon)");
    } else {
        println!("  Device:      {}", device_type);
    }
    println!("  Model:       {}", cfg.model);
    println!();
    print_success(&format!(
        "Node registered on protocol {} — appearing on map.",
        crate::block_rpc::INFERENCE_PROTO
    ));
    print_info("Loading model in background. Requests return 'warming up' until ready.");
    print_separator();

    // Local TCP bypass server for `shard local`, which runs without a daemon
    // and reuses this loaded model. `shard run` reaches us through the daemon.
    let _ = std::fs::create_dir_all(crate::config::run_dir());
    match start_local_inference_server(shard_cell.clone(), device.clone()).await {
        Ok(port) => {
            if let Err(e) = std::fs::write(local_server_port_file(), port.to_string()) {
                tracing::warn!("Could not write shard_local.port: {e}");
            } else {
                print_info(&format!("Local bypass server on 127.0.0.1:{}", port));
            }
        }
        Err(e) => tracing::warn!("Could not start local bypass server: {e}"),
    }

    let kv_limits = cfg.shard.kv_limits();
    if let Some(sc) = synthetic {
        start_synthetic_shard(
            &mut client,
            &shard_cell,
            start_block,
            end_block,
            sc,
            kv_limits,
        )
        .await?;
    } else {
        // ── Phase 2+3: download (if needed) + load in background task ─────────────
        let cell_bg = shard_cell.clone();
        let model_id_bg = cfg.model.clone();
        let model_path_bg = args.model_path.clone();
        let hf_token_bg = args.hf_token.clone();
        let device_bg = device.clone();
        let mlx_bg = mlx;
        let total_blocks_bg = cfg.model_total_blocks() as usize;

        tokio::spawn(async move {
            let result: anyhow::Result<()> = async {
                // Resolve model directory: CLI override > cached snapshot > download.
                let model_dir: PathBuf = if let Some(p) = model_path_bg {
                    p
                } else {
                    let is_first = start_block == 0;
                    let is_last = end_block >= total_blocks_bg;
                    let cached = hf::resolve_snapshot(&model_id_bg).ok().filter(|d| {
                        hf::blocks_are_cached(d, start_block, end_block, is_first, is_last)
                    });
                    match cached {
                        Some(d) => d,
                        None => {
                            print_info(&format!(
                                "Downloading model files for blocks [{}, {})…",
                                start_block, end_block
                            ));
                            hf::download_for_blocks(
                                &model_id_bg,
                                start_block,
                                end_block,
                                is_first,
                                is_last,
                                hf_token_bg.as_deref(),
                            )
                            .await
                            .context("selective download for blocks")?
                        }
                    }
                };

                let config_path = model_dir.join("config.json");
                let safetensors: Vec<PathBuf> = collect_safetensors(&model_dir)?;
                if safetensors.is_empty() {
                    anyhow::bail!(
                        "No .safetensors files found in {}. \
                     Pass --model-path to a HuggingFace snapshot directory.",
                        model_dir.display()
                    );
                }
                let paths: Vec<&Path> = safetensors.iter().map(|p| p.as_path()).collect();

                print_info(&format!(
                    "Loading shard ({} file(s), blocks [{}, {}))…",
                    safetensors.len(),
                    start_block,
                    end_block
                ));
                let shard = Arc::new(
                    load_serving_shard(
                        &paths,
                        &config_path,
                        &device_bg,
                        start_block,
                        end_block,
                        mlx_bg,
                    )
                    .context("Failed to load transformer shard")?,
                );

                print_success(&format!(
                    "Shard ready  ({} blocks, is_first={}, is_last={})",
                    end_block - start_block,
                    shard.is_first(),
                    shard.is_last()
                ));

                publish_shard(&cell_bg, shard, kv_limits).await;
                Ok(())
            }
            .await;

            if let Err(e) = result {
                print_error(&format!("Background model load failed: {e:#}"));
                print_info("Node will continue serving — requests will return 'warming up'.");
                print_info("Fix the error above and restart `kwaainet shard serve`.");
            }
        });
    }

    // ── Rebalancer task ───────────────────────────────────────────────────────
    // Spawn a background task that periodically checks DHT coverage and signals
    // the main wait loop to exit with Rebalance when a block move is warranted.
    // When --auto-rebalance is not requested we use a never-resolving future so
    // tokio::select! compiles with the same shape in both branches.

    let cfg_rb = KwaaiNetConfig::load_or_create()?;

    // Rebalance only when asked *and* when this node has not pinned a range.
    //
    // Two bugs lived in the single line this replaces, `= args.auto_rebalance`:
    //
    // 1. `auto_rebalance` in config was never read, so `config set
    //    auto_rebalance false` did nothing — only the CLI flag counted. Same
    //    shape as #116, where the configured `start_block` was ignored.
    // 2. Pinning did not survive. A rebalance signal re-runs `cmd_shard_serve`
    //    from the top (see the loop in `run`), which re-enters the auto-assign
    //    path and rewrites `start_block`/`blocks`. So a node with a configured
    //    range had its config rewritten on every rebalance cycle — the #116 fix
    //    stopped this at startup but not periodically.
    //
    // Pinning a range is a statement that this node serves *that* range, so the
    // rebalancer must leave it alone. An operator who wants automatic movement
    // should leave `start_block` unset.
    let rebalance_requested = args.auto_rebalance || cfg_rb.auto_rebalance;
    let do_rebalance = should_rebalance(args.auto_rebalance, &cfg_rb);
    if rebalance_requested && !do_rebalance {
        print_info(&format!(
            "Rebalancing disabled — this node pins blocks [{}, {}). Unset start_block to allow moves.",
            start_block, end_block
        ));
    }
    let interval_secs = cfg_rb.rebalance_interval_secs;
    let min_redundancy = cfg_rb.rebalance_min_redundancy;
    let total_blocks_rb = cfg_rb.model_total_blocks() as usize;
    let target_blocks_rb = args.blocks.unwrap_or(cfg_rb.blocks) as usize;
    let dht_prefix_rb = cfg_rb.effective_dht_prefix();
    let bootstrap_peers_rb: Vec<String> = if cfg_rb.initial_peers.is_empty() {
        NetworkConfig::with_petals_bootstrap().bootstrap_peers
    } else {
        cfg_rb.initial_peers.clone()
    };
    let daemon_addr_rb = daemon_socket();

    // oneshot used by the rebalancer to signal the main loop.
    let rebalance_fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        if do_rebalance {
            let (rebalance_tx, rebalance_rx) = tokio::sync::oneshot::channel::<()>();

            tokio::spawn(async move {
                // Jitter: 0–60 s derived from our peer ID's last byte so nodes with
                // the same rebalance_interval_secs don't all fire at the same instant.
                let jitter_secs: u64 = if let Ok(mut c) = P2PClient::connect(&daemon_addr_rb).await
                {
                    if let Ok(h) = c.identify().await {
                        hex::decode(&h)
                            .ok()
                            .and_then(|b| b.last().copied())
                            .unwrap_or(0) as u64
                            % 60
                    } else {
                        0
                    }
                } else {
                    0
                };
                tokio::time::sleep(Duration::from_secs(jitter_secs)).await;

                let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(10)));
                // Skip the first (immediate) tick — we just loaded the shard.
                ticker.tick().await;
                loop {
                    ticker.tick().await;

                    // Connect to p2pd to identify ourselves and query DHT.
                    let mut c = match P2PClient::connect(&daemon_addr_rb).await {
                        Ok(c) => c,
                        Err(_) => {
                            tracing::warn!("Rebalancer: cannot connect to p2pd, skipping check");
                            continue;
                        }
                    };
                    let hex = match c.identify().await {
                        Ok(h) => h,
                        Err(_) => {
                            tracing::warn!("Rebalancer: identify failed, skipping check");
                            continue;
                        }
                    };
                    let pid = match hex::decode(&hex)
                        .ok()
                        .and_then(|b| PeerId::from_bytes(&b).ok())
                    {
                        Some(p) => p,
                        None => {
                            tracing::warn!("Rebalancer: could not parse peer ID, skipping");
                            continue;
                        }
                    };

                    let chain = discover_chain(
                        &mut c,
                        &pid,
                        &dht_prefix_rb,
                        total_blocks_rb,
                        &bootstrap_peers_rb,
                    )
                    .await;

                    if crate::rebalancer::check_rebalance(
                        &chain,
                        &pid,
                        start_block,
                        end_block,
                        total_blocks_rb,
                        target_blocks_rb,
                        min_redundancy,
                    )
                    .is_some()
                    {
                        print_info(&format!(
                            "Rebalance: blocks [{start_block},{end_block}) have \
                             ≥{min_redundancy} other node(s); gap detected — moving."
                        ));
                        let _ = rebalance_tx.send(());
                        break;
                    }
                    print_info("Rebalance check: coverage OK, no move needed.");
                }
            });

            Box::pin(async move {
                let _ = rebalance_rx.await;
            })
        } else {
            Box::pin(futures::future::pending::<()>())
        };

    // ── Wait: stop request (Ctrl-C, SIGTERM, parent gone), rebalance, or the
    //    node dropping our handlers ──────────────────────────────────────────
    let exit = tokio::select! {
        _ = crate::supervisor::stop_requested() => {
            ShardServeExit::UserStop
        }
        _ = rebalance_fut => {
            ShardServeExit::Rebalance
        }
        _ = client.persistent_closed() => {
            let _ = std::fs::remove_file(local_server_port_file());
            let _ = std::fs::remove_file(crate::daemon::ShardManager::ready_file());
            return Err(handlers_lost());
        }
    };

    let _ = std::fs::remove_file(local_server_port_file());
    let _ = std::fs::remove_file(crate::daemon::ShardManager::ready_file());
    println!();
    match exit {
        ShardServeExit::UserStop => print_info("Shard server stopped."),
        ShardServeExit::Rebalance => print_info("Shard server stopping for rebalance."),
    }
    Ok(exit)
}

// ── run --local (in-process, no networking) ───────────────────────────────────

/// Who spoke a [`Turn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "system" => Ok(Role::System),
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            other => Err(format!(
                "unknown role {other:?} (expected system, user or assistant)"
            )),
        }
    }
}

/// One turn of a conversation passed to [`format_chat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub role: Role,
    pub content: String,
}

impl Turn {
    pub fn user(content: impl Into<String>) -> Self {
        Turn {
            role: Role::User,
            content: content.into(),
        }
    }
}

/// Parse `(role, content)` pairs into a conversation [`format_chat`] can
/// render: an optional system turn, then user and assistant turns
/// alternating from user to user — the strictest template's rule (Mistral).
/// With `continue_final` it must end on the assistant reply to continue.
pub fn parse_conversation<'a>(
    turns: impl IntoIterator<Item = (&'a str, &'a str)>,
    continue_final: bool,
) -> Result<Vec<Turn>, String> {
    let turns = turns
        .into_iter()
        .enumerate()
        .map(|(i, (role, content))| {
            let role: Role = role.parse().map_err(|e| format!("turn {i}: {e}"))?;
            if role == Role::System && i > 0 {
                return Err(format!("turn {i}: a system turn may only come first"));
            }
            Ok(Turn {
                role,
                content: content.to_string(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let first = usize::from(turns.first().is_some_and(|t| t.role == Role::System));
    for (i, t) in turns.iter().enumerate().skip(first) {
        let want = if (i - first) % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        if t.role != want {
            return Err(format!(
                "turn {i}: expected {}; user and assistant turns must alternate",
                want.as_str()
            ));
        }
    }
    let last = if continue_final {
        Role::Assistant
    } else {
        Role::User
    };
    match turns.last() {
        None => Err("the conversation has no turns".into()),
        Some(t) if t.role != last => Err(format!("the last turn must be the {}'s", last.as_str())),
        Some(t) if continue_final && t.content.trim().is_empty() => {
            Err("there is no assistant reply to continue".into())
        }
        Some(_) => Ok(turns),
    }
}

/// Render a conversation in the model's chat template, detected from the
/// special tokens its tokenizer defines, ending where the assistant answers.
/// A trailing assistant turn is left open, so generation continues it.
///
/// `has_token` reports whether the tokenizer has a given special token. The
/// BOS token is not added here; callers prepend it after encoding.
///
/// - Llama 3: `<|start_header_id|>{role}<|end_header_id|>\n\n{content}<|eot_id|>`
/// - ChatML (Qwen and others): `<|im_start|>{role}\n{content}<|im_end|>\n`
/// - Mistral (`[INST]` and `[/INST]` tokens; Nemo, Small 3 and later):
///   `[INST]{user}[/INST]{assistant}</s>`, with no spaces. The system turn
///   goes in `[SYSTEM_PROMPT]` where the tokenizer has it, else ahead of the
///   last user turn, as their templates place it. A lone user prompt that
///   already starts with `[INST]` is sent unchanged, so callers that wrap it
///   by hand are not wrapped twice.
/// - Anything else: the contents, separated by blank lines — best effort, as
///   a base model has no turns to mark. An open reply follows with no separator.
pub(crate) fn format_chat(has_token: impl Fn(&str) -> bool, turns: &[Turn]) -> String {
    let (closed, open) = match turns.split_last() {
        Some((t, rest)) if t.role == Role::Assistant => (rest, t.content.as_str()),
        _ => (turns, ""),
    };
    let mut s = String::new();
    if has_token("<|start_header_id|>") {
        for t in closed {
            let role = t.role.as_str();
            s += &format!(
                "<|start_header_id|>{role}<|end_header_id|>\n\n{}<|eot_id|>",
                t.content
            );
        }
        s += "<|start_header_id|>assistant<|end_header_id|>\n\n";
        s += open;
    } else if has_token("<|im_start|>") {
        for t in closed {
            s += &format!("<|im_start|>{}\n{}<|im_end|>\n", t.role.as_str(), t.content);
        }
        s += "<|im_start|>assistant\n";
        s += open;
    } else if has_token("[INST]") && has_token("[/INST]") {
        if let [t] = turns {
            if t.role == Role::User && t.content.trim_start().starts_with("[INST]") {
                return t.content.clone();
            }
        }
        let sys_tokens = has_token("[SYSTEM_PROMPT]");
        let system = turns.iter().find(|t| t.role == Role::System);
        let last_user = turns.iter().rposition(|t| t.role == Role::User);
        for (i, t) in turns.iter().enumerate() {
            match t.role {
                Role::System if sys_tokens => {
                    s += &format!("[SYSTEM_PROMPT]{}[/SYSTEM_PROMPT]", t.content)
                }
                Role::System => {}
                Role::User => match system {
                    Some(sys) if !sys_tokens && Some(i) == last_user => {
                        s += &format!("[INST]{}\n\n{}[/INST]", sys.content, t.content)
                    }
                    _ => s += &format!("[INST]{}[/INST]", t.content),
                },
                Role::Assistant if i + 1 == turns.len() => s += &t.content,
                Role::Assistant => s += &format!("{}</s>", t.content),
            }
        }
    } else {
        let contents: Vec<&str> = closed.iter().map(|t| t.content.as_str()).collect();
        s = contents.join("\n\n") + open;
    }
    s
}

/// [`format_chat`] for a single user message.
pub(crate) fn format_user_turn(has_token: impl Fn(&str) -> bool, prompt: &str) -> String {
    format_chat(has_token, &[Turn::user(prompt)])
}

/// Load the model in-process and run inference without any P2P or TCP overhead.
/// Used by `shard run --local` for single-machine testing.
async fn cmd_shard_run_local(args: ShardRunArgs) -> Result<()> {
    use kwaai_inference::tokenizer::Tokenizer as _;

    let cfg = KwaaiNetConfig::load_or_create()?;
    let model_ref = args.model.as_deref().unwrap_or(&cfg.model);

    print_box_header("🔗 KwaaiNet Local Inference");
    println!("  Model:  {}", model_ref);
    println!("  Prompt: {:?}", args.prompt);
    println!("  Device: {}", if args.no_gpu { "CPU" } else { "auto" });
    println!();

    // Resolve model path
    let model_dir = if let Some(p) = &args.model_path {
        p.clone()
    } else {
        hf::resolve_snapshot(model_ref)?
    };

    // Load tokenizer
    let tokenizer_path = model_dir.join("tokenizer.json");
    let tokenizer = kwaai_inference::tokenizer::BpeTokenizer::from_file(&tokenizer_path)
        .context("Failed to load tokenizer")?;

    // Apply chat template
    let formatted_prompt = format_user_turn(|t| tokenizer.token_to_id(t).is_some(), &args.prompt);

    let mut token_ids: Vec<u32> = tokenizer
        .encode(&formatted_prompt)
        .context("Failed to encode prompt")?;
    if let Some(bos) = tokenizer.bos_token_id() {
        token_ids.insert(0, bos);
    }
    let eos_id = tokenizer.eos_token_id().unwrap_or(2);

    // If `shard serve` is already running on this machine, reuse its loaded model
    // via the local TCP bypass server instead of loading the model a second time.
    let local_port: Option<u16> = std::fs::read_to_string(local_server_port_file())
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|&port| {
            // Quick liveness check: verify the port is still accepting connections.
            // A stale port file is common after an unclean shutdown.
            std::net::TcpStream::connect(format!("127.0.0.1:{}", port)).is_ok()
        });
    if let Some(port) = local_port {
        print_info("Shard serve detected — reusing loaded model (skipping model load)");
        println!();
        let n_input = token_ids.len();
        return run_via_local_bypass(
            port,
            &tokenizer,
            token_ids,
            eos_id,
            args.session_id.unwrap_or_else(rand_session_id),
            args.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            args.temperature,
            args.top_k,
            args.top_p,
            n_input,
            args.stats,
        )
        .await;
    }

    let device_type = if args.no_gpu {
        kwaai_inference::DeviceType::Cpu
    } else {
        kwaai_inference::DeviceType::detect_best_logged()
    };
    let device = device_type
        .to_candle_device()
        .context("Failed to create compute device")?;

    // Load shard covering all blocks
    let config_path = model_dir.join("config.json");
    let total_blocks = args
        .total_blocks
        .unwrap_or_else(|| cfg.model_total_blocks() as usize);

    // Discover safetensors shards
    let paths: Vec<std::path::PathBuf> = {
        let mut p: Vec<_> = std::fs::read_dir(&model_dir)
            .context("read model dir")?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("safetensors"))
            .collect();
        p.sort();
        p
    };
    if paths.is_empty() {
        bail!("No .safetensors files found in {}", model_dir.display());
    }

    let load_spinner = crate::progress::Spinner::start(format!(
        "Loading model — {} block(s)  {} shard file(s)",
        total_blocks,
        paths.len()
    ));

    let paths_owned = paths.clone();
    let config_path_owned = config_path.clone();
    let device_clone = device.clone();
    let shard = Arc::new(
        tokio::task::spawn_blocking(move || {
            let refs: Vec<&std::path::Path> = paths_owned.iter().map(|p| p.as_path()).collect();
            TransformerShard::load(&refs, &config_path_owned, &device_clone, 0, total_blocks)
        })
        .await
        .context("model load task panicked")?
        .context("Failed to load model")?,
    );

    load_spinner
        .finish(format!("✓ Model loaded  {} blocks", total_blocks))
        .await;
    println!("  Input tokens: {}", token_ids.len());
    println!();

    let session_id: u64 = args.session_id.unwrap_or_else(rand_session_id);
    let max_tokens = args.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let temperature = args.temperature;
    let top_k = args.top_k;
    let top_p = args.top_p;
    let n_input = token_ids.len();

    let mut generated_ids: Vec<u32> = Vec::new();
    let mut seq_pos: usize = 0;
    let mut current_ids = token_ids.clone();

    let mut prefill_spinner: Option<crate::progress::Spinner> = Some(
        crate::progress::Spinner::start(format!("Prefilling {} input tokens", n_input)),
    );
    let mut gen_bar = crate::progress::GenBar::new(max_tokens);
    let mut token_times_ms: Vec<f64> = Vec::new();

    use std::io::Write as _;

    loop {
        let token_start = std::time::Instant::now();

        // Run full forward pass in-process (already spawn_blocking inside local path)
        let logits = tokio::task::spawn_blocking({
            let shard = shard.clone();
            let ids = current_ids.clone();
            let sp = seq_pos;
            move || shard.forward_full(session_id, &ids, sp)
        })
        .await
        .context("join forward_full")?
        .context("forward_full")?;

        // Stop prefill spinner on first token
        if generated_ids.is_empty() {
            let prefill_ms = token_start.elapsed().as_secs_f64() * 1000.0;
            if let Some(sp) = prefill_spinner.take() {
                sp.finish(format!(
                    "✓ Prefill  {:.0} ms  ({} input tokens)",
                    prefill_ms, n_input
                ))
                .await;
            }
            println!();
            println!("  Assistant:");
            print!("  ");
            std::io::stdout().flush().ok();
        }

        // logits shape: [1, seq_len, vocab] or [vocab]
        let last_logits = {
            let dims = logits.dims();
            if dims.len() == 3 && dims[1] > 1 {
                use candle_core::IndexOp as _;
                logits.i((0, dims[1] - 1, ..))?
            } else {
                logits.flatten_all()?
            }
        };

        // Move logits to CPU for sampling
        let last_logits = last_logits.to_device(&candle_core::Device::Cpu)?;
        let next_id = sample_token(&last_logits, temperature, top_k, top_p)? as u32;

        if let Ok(piece) = tokenizer.decode(&[next_id]) {
            print!("{}", piece);
            std::io::stdout().flush().ok();
        }

        let token_ms = token_start.elapsed().as_secs_f64() * 1000.0;
        token_times_ms.push(token_ms);
        generated_ids.push(next_id);
        seq_pos += current_ids.len();

        if generated_ids.len() > 1 {
            gen_bar.tick(generated_ids.len(), token_ms);
        }

        if next_id == eos_id || generated_ids.len() >= max_tokens {
            break;
        }

        current_ids = vec![next_id];
    }

    let n = generated_ids.len();
    let total_secs = token_times_ms.iter().sum::<f64>() / 1000.0;
    let tps = gen_bar.tps();

    println!();
    println!();
    print_success(&format!(
        "Generated {} tok  •  {:.1} tok/s  •  {:.1}s",
        n, tps, total_secs
    ));
    print_separator();
    Ok(())
}

// ── run via remote Ollama (mux:// or http://) ────────────────────────────────

/// Bypass block sharding: proxy the prompt to a remote Ollama via mux:// or
/// a plain HTTP URL. Returns the generated text with timing if --stats is set.
async fn cmd_shard_run_via_ollama(args: &ShardRunArgs, raw_url: &str) -> Result<()> {
    // Resolve mux://PEER_ID → local HTTP proxy port.
    let (ollama_base, _proxy_handle) = if let Some(peer_str) = raw_url.strip_prefix("mux://") {
        let peer_id: PeerId = peer_str
            .parse()
            .with_context(|| format!("invalid PeerId in mux:// URL: {raw_url}"))?;
        let (port, handle) = crate::inference_mux::start_local_mux_proxy(
            peer_id,
            crate::circuit_breaker::CircuitBreaker::new(),
        )
        .await
        .context("start mux proxy")?;
        // Give the proxy a moment to accept connections before the first request.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        (format!("http://127.0.0.1:{port}"), Some(handle))
    } else {
        (raw_url.to_string(), None)
    };

    let model = args
        .model
        .clone()
        .unwrap_or_else(|| "llama3.1:8b".to_string());

    print_box_header("KwaaiNet Remote Inference");
    println!("  Remote:  {raw_url}");
    println!("  Model:   {model}");
    println!("  Prompt:  {:?}", args.prompt);
    print_separator();

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    let mut body = serde_json::json!({
        "model": model,
        "prompt": args.prompt,
        "stream": false,
    });
    // Only include options that differ from Ollama defaults to keep the request clean.
    let mut opts = serde_json::Map::new();
    if (args.temperature - 1.0).abs() > 1e-4 {
        opts.insert("temperature".into(), args.temperature.into());
    }
    if (args.top_p - 1.0).abs() > 1e-4 {
        opts.insert("top_p".into(), args.top_p.into());
    }
    if args.top_k > 0 {
        opts.insert("top_k".into(), (args.top_k as i64).into());
    }
    opts.insert(
        "num_predict".into(),
        (args.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS) as i64).into(),
    );
    body["options"] = serde_json::Value::Object(opts);

    let wall_start = std::time::Instant::now();
    let resp = http
        .post(format!("{ollama_base}/api/generate"))
        .json(&body)
        .send()
        .await
        .context("POST /api/generate to remote Ollama")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("Ollama returned {status}: {text}");
    }

    let json: serde_json::Value = resp.json().await.context("parse Ollama response")?;
    let wall_elapsed = wall_start.elapsed();

    let text = json["response"].as_str().unwrap_or("(empty response)");
    println!("{text}");
    println!();

    if args.stats {
        let eval_count = json["eval_count"].as_u64().unwrap_or(0);
        let load_duration_ns = json["load_duration"].as_u64().unwrap_or(0);
        let prompt_duration_ns = json["prompt_eval_duration"].as_u64().unwrap_or(0);
        let eval_duration_ns = json["eval_duration"].as_u64().unwrap_or(1);
        let tok_per_sec = eval_count as f64 / (eval_duration_ns as f64 / 1e9);
        print_separator();
        println!("  Tokens generated: {eval_count}");
        println!("  Speed:            {tok_per_sec:.1} tok/s (remote GPU)");
        println!("  Model load:       {:.1}s", load_duration_ns as f64 / 1e9);
        println!(
            "  Prompt eval:      {:.1}s",
            prompt_duration_ns as f64 / 1e9
        );
        println!("  Generation:       {:.1}s", eval_duration_ns as f64 / 1e9);
        println!(
            "  Wall time:        {:.1}s (incl. relay)",
            wall_elapsed.as_secs_f64()
        );
    }

    print_separator();
    Ok(())
}

// ── run ───────────────────────────────────────────────────────────────────────

pub async fn cmd_shard_run(mut args: ShardRunArgs) -> Result<()> {
    // An explicit --max-tokens wins; otherwise the node's shard.max_tokens.
    if args.max_tokens.is_none() {
        args.max_tokens = Some(KwaaiNetConfig::load_or_create()?.shard.max_tokens());
    }
    // --local: bypass all networking, load model in-process and infer directly.
    if args.local {
        return cmd_shard_run_local(args).await;
    }

    // --inference-url: bypass block sharding, proxy to a remote Ollama instead.
    if let Some(ref url) = args.inference_url {
        return cmd_shard_run_via_ollama(&args, url).await;
    }

    let cfg = KwaaiNetConfig::load_or_create()?;

    let model_ref = args.model.as_deref().unwrap_or(&cfg.model);
    #[cfg(feature = "synthetic")]
    let synthetic = args.synthetic;
    #[cfg(feature = "synthetic")]
    if synthetic != crate::synthetic::is_synthetic_model(model_ref) {
        bail!(
            "--synthetic and a model starting with {} go together (model: {model_ref})",
            crate::synthetic::MODEL_PREFIX
        );
    }
    // If a model was passed on the CLI that differs from config, build a temporary
    // config with that model name so effective_dht_prefix() derives the right key.
    let dht_prefix = if args.model.is_some() && args.model.as_deref() != Some(&cfg.model) {
        let base = model_ref.split('/').next_back().unwrap_or(model_ref);
        base.replace('.', "-")
    } else {
        cfg.effective_dht_prefix()
    };
    let total_blocks = args
        .total_blocks
        .unwrap_or_else(|| cfg.model_total_blocks() as usize);

    print_box_header("🔗 KwaaiNet Distributed Inference");
    println!("  Model:        {}", model_ref);
    println!("  DHT prefix:   {}", dht_prefix);
    println!("  Total blocks: {}", total_blocks);
    println!("  Prompt:       {:?}", args.prompt);
    println!();

    // Connect to p2pd
    let daemon_addr = daemon_socket();
    let mut client = match P2PClient::connect(&daemon_addr).await {
        Ok(c) => c,
        Err(_) => {
            print_error("Cannot connect to the KwaaiNet node — is it running?");
            print_info("Start it:     kwaainet start --daemon");
            print_info("Check status: kwaainet status");
            print_info("View logs:    kwaainet logs --follow");
            print_separator();
            bail!("KwaaiNet node is not running");
        }
    };

    let peer_id_hex = client.identify().await.context("identify peer")?;
    let our_peer_id =
        PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;

    let bootstrap_peers: Vec<String> = if cfg.initial_peers.is_empty() {
        NetworkConfig::with_petals_bootstrap().bootstrap_peers
    } else {
        cfg.initial_peers.clone()
    };

    // ── Resolve chain: from circuit or fresh DHT discovery ─────────────────
    let (chain, using_circuit) = if let Some(ref circuit_id) = args.circuit {
        // Load pre-formed circuit — skip DHT discovery
        let mut circuit = load_circuit_by_id(circuit_id)?;
        circuit.last_used_epoch = now_epoch();

        // Persist updated last_used timestamp
        let mut all = load_circuits();
        if let Some(c) = all.iter_mut().find(|c| c.id == circuit.id) {
            c.last_used_epoch = circuit.last_used_epoch;
        }
        let _ = save_circuits(&all);

        let mut entries: Vec<BlockServerEntry> =
            circuit.chain.iter().filter_map(|e| e.to_entry()).collect();
        refresh_circuit_addrs(
            &mut entries,
            &mut client,
            &our_peer_id,
            &dht_prefix,
            total_blocks,
            &bootstrap_peers,
        )
        .await;
        println!("  Circuit:      {}", circuit.id);
        println!("  Nodes:        {} (from circuit)", entries.len());
        (entries, true)
    } else {
        // Fresh DHT discovery
        print!("  Discovering block circuit from DHT…");

        let chain = discover_chain(
            &mut client,
            &our_peer_id,
            &dht_prefix,
            total_blocks,
            &bootstrap_peers,
        )
        .await;

        // Apply optional name filter (e.g. --name-filter v0.2.3)
        let chain = if let Some(ref f) = args.name_filter {
            let filtered: Vec<_> = chain
                .into_iter()
                .filter(|e| e.public_name.contains(f.as_str()))
                .collect();
            if filtered.is_empty() {
                println!("no nodes matched filter {:?}", f);
                print_warning(&format!(
                    "No block servers with name containing {:?} found.",
                    f
                ));
                print_separator();
                return Ok(());
            }
            filtered
        } else {
            chain
        };

        if chain.is_empty() {
            println!("no nodes found");
            println!();
            print_warning("No block servers found in DHT for this model.");
            print_info("Start serving with: kwaainet shard serve --model <path>");
            print_separator();
            return Ok(());
        }
        (chain, false)
    };
    let _ = using_circuit; // used for display above
    println!("{} node(s)", chain.len());

    // Load reputation store and enrich chain entries with local trust scores.
    let rep_store = if cfg.reputation.enabled {
        let store = ReputationStore::load();
        let mut enriched = chain;
        for entry in &mut enriched {
            let peer_b58 = entry.peer_id.to_base58();
            let score = store.score(&peer_b58);
            entry.trust_score = Some(score.score);
        }
        // Re-assign so borrow checker is happy.
        let rep = Arc::new(std::sync::Mutex::new(store));
        (enriched, Some(rep))
    } else {
        (chain, None)
    };
    let (chain, reputation) = rep_store;

    // Validate coverage
    let covered = coverage_check(&chain, total_blocks);
    if !covered {
        print_warning("Block circuit has gaps — inference may be incomplete.");
    }

    println!();
    for (i, entry) in chain.iter().enumerate() {
        let tier_label = if let Some(ref rep) = reputation {
            if let Ok(store) = rep.lock() {
                format!(
                    "  {}",
                    store.score(&entry.peer_id.to_base58()).tier.as_str()
                )
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        println!(
            "  [{:>2}] blocks {:>3}–{:>3}  {}  ({}){}",
            i + 1,
            entry.start_block,
            entry.end_block - 1,
            truncate_str(&entry.peer_id.to_base58(), 17),
            truncate_str(&entry.public_name, 30),
            tier_label,
        );
    }
    println!();

    use kwaai_inference::tokenizer::Tokenizer as _;
    // Synthetic runs have no tokenizer: prompt bytes are the token ids, and
    // nothing ends generation but --max-tokens.
    #[cfg(feature = "synthetic")]
    let synthetic_hidden =
        synthetic.then(|| cfg.shard.synthetic.clone().unwrap_or_default().hidden_dim as usize);
    #[cfg(not(feature = "synthetic"))]
    let synthetic_hidden: Option<usize> = None;
    let (tokenizer, prefill_chunk) = match synthetic_hidden {
        Some(hidden) => (None, prefill_chunk_tokens(hidden)),
        None => {
            let model_dir = match &args.model_path {
                Some(p) => p.clone(),
                None => hf::resolve_snapshot(model_ref)?,
            };
            (
                Some(load_run_tokenizer(&model_dir)?),
                prefill_chunk_tokens_for_model(&model_dir),
            )
        }
    };
    let (token_ids, eos_id) = match &tokenizer {
        Some(t) => encode_prompt(t, &args.prompt)?,
        None => (args.prompt.bytes().map(u32::from).collect(), u32::MAX),
    };
    if token_ids.is_empty() {
        bail!("empty prompt");
    }
    let session_id: u64 = args.session_id.unwrap_or_else(rand_session_id);
    let mut router = Router::open(RouteMode::resolve(args.route, &cfg), &our_peer_id).await;
    let max_tokens = args.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    let sampling = crate::block_rpc::SamplingParams {
        temperature: args.temperature,
        top_k: args.top_k as u32,
        top_p: args.top_p,
    };

    println!("  Input tokens: {}", token_ids.len());
    println!("  Session ID:   {}", session_id);
    println!("  Max tokens:   {}", max_tokens);
    print_separator();

    let mut unreached = std::collections::HashSet::new();

    // ── Inference loop ────────────────────────────────────────────────────────
    let mut generated_ids: Vec<u32> = Vec::new();
    let mut cur = PrefillCursor::new(token_ids.clone(), session_id, prefill_chunk);
    let mut failed_peers: std::collections::HashSet<PeerId> = std::collections::HashSet::new();

    // Pin the peer path for this session — same peers handle the same blocks
    // on every token so their KV-caches stay coherent.
    let mut pinned_path = pin_and_dial(
        &mut client,
        &chain,
        total_blocks,
        &failed_peers,
        &mut unreached,
        &our_peer_id,
        cfg.shard.local_route(),
        None,
    )
    .await?;

    println!("  Pinned path:");
    for (i, entry) in pinned_path.iter().enumerate() {
        println!(
            "    [{:>2}] blocks {:>3}–{:>3}  {}",
            i + 1,
            entry.start_block,
            entry.end_block - 1,
            entry.public_name,
        );
    }
    println!();

    let show_stats = args.stats;
    #[cfg(feature = "synthetic")]
    let mut synthetic_kv_resets = 0usize;
    #[cfg(feature = "synthetic")]
    let mut synthetic_steps = 0usize;
    // A session's prompt is whatever its seq_pos 0 step sent.
    #[cfg(feature = "synthetic")]
    let mut synthetic_prompt_len = 0u32;
    let mut token_times_ms: Vec<f64> = Vec::new();
    // Decode steps that re-prefilled after a failed hop: kept out of decode stats.
    let mut reprefill_ms: Vec<f64> = Vec::new();
    let mut session_replaced = false;
    // Per-token hop breakdowns: outer index = token, inner = hops for that token.
    let mut all_hop_timings: Vec<Vec<HopTiming>> = Vec::new();
    let generation_start = std::time::Instant::now();

    let n_input = token_ids.len();
    let mut prefill_spinner: Option<crate::progress::Spinner> = Some(
        crate::progress::Spinner::start(format!("Prefilling {n_input} input token(s)")),
    );
    let mut gen_bar = crate::progress::GenBar::new(max_tokens);

    // The sink accumulates the same per-hop timings the `--stats` table has
    // always used; nothing else consumes progress on the CLI path. It is
    // drained once per token, so a chunked prefill counts as one.
    let hop_sink = HopTimingSink::new();
    let sink_ref: Option<&dyn ProgressSink> = show_stats.then_some(&hop_sink as &dyn ProgressSink);
    let mut token_start = std::time::Instant::now();
    let mut reprefilled = false;

    loop {
        // While prefilling, a step is one chunk of the prompt (#301); a token
        // is sampled only once the whole prompt is in every hop's KV.
        let step = cur.step();
        let (shape, data) = token_ids_to_bytes(&step);
        let request = InferenceRequest {
            session_id: cur.session_id,
            seq_pos: cur.seq_pos as u32,
            payload_type: PayloadType::TokenIds,
            shape,
            data,
            // Sent on every chunk, including prefill chunks whose token is
            // discarded: a 4-byte reply beats [1, n, vocab] logits.
            sample: Some(sampling),
            expect_kv: None,
        };

        // Forward through the pinned path.
        let token_ctx = TokenContext::new(
            generated_ids.len(),
            cur.prefilling(),
            generation_start,
            cur.session_id,
            cur.seq_pos as u32,
        );
        let logits_bytes = match router
            .forward(
                &mut client,
                &pinned_path,
                total_blocks,
                cur.session_id,
                cur.seq_pos as u32,
                request,
                Some(&our_peer_id),
                &mut failed_peers,
                &unreached,
                sink_ref,
                reputation.clone(),
                token_ctx,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // Move to a clean line before printing the warning so it doesn't
                // appear inline with the last-printed token.
                if !generated_ids.is_empty() {
                    println!();
                }
                print_warning(&format!(
                    "{e:#} — rebuilding path and re-prefilling {} token(s) in a new session",
                    token_ids.len() + generated_ids.len()
                ));
                pinned_path = pin_and_dial(
                    &mut client,
                    &chain,
                    total_blocks,
                    &failed_peers,
                    &mut unreached,
                    &our_peer_id,
                    cfg.shard.local_route(),
                    None,
                )
                .await?;
                // Discard the partial hops from the attempt that failed, so the
                // stats table reports only the path that actually produced the
                // token — matching the pre-sink `token_hops.clear()`.
                let _ = hop_sink.take();
                cur.restart(&generated_ids)
                    .map_err(|r| anyhow::anyhow!("{e:#}; {r}"))?;
                reprefilled = !generated_ids.is_empty();
                if args.session_id.is_some() && !session_replaced {
                    print_warning(&format!("--session-id replaced by {}", cur.session_id));
                    session_replaced = true;
                } else {
                    print_info(&format!("Session ID:   {}", cur.session_id));
                }
                // Re-indent so the resumed token stream starts cleanly.
                if !generated_ids.is_empty() {
                    use std::io::Write as _;
                    print!("  ");
                    std::io::stdout().flush().ok();
                }
                continue;
            }
        };
        // Every step is verified, prefill chunks included.
        #[cfg(feature = "synthetic")]
        let verified = if synthetic {
            let seq_pos = cur.seq_pos as u32;
            let path: Vec<(Vec<u8>, u32, u32)> = pinned_path
                .iter()
                .map(|e| {
                    (
                        e.peer_id.to_bytes(),
                        e.start_block as u32,
                        e.end_block as u32,
                    )
                })
                .collect();
            if seq_pos == 0 {
                synthetic_prompt_len = step.len() as u32;
            }
            let v = crate::synthetic::verify_final(
                &logits_bytes.shape,
                &logits_bytes.data,
                &crate::synthetic::Expected {
                    session_id: cur.session_id,
                    seq_pos,
                    token_ids: &step,
                    prompt_len: synthetic_prompt_len,
                    total_blocks: total_blocks as u32,
                    path: &path,
                },
            )
            .with_context(|| format!("synthetic verification failed at seq_pos {seq_pos}"))?;
            synthetic_steps += 1;
            synthetic_kv_resets += v.kv_resets;
            Some(v.next_token)
        } else {
            None
        };
        #[cfg(not(feature = "synthetic"))]
        let verified: Option<u32> = None;
        if !cur.advance(step.len()) {
            continue; // more of the prompt to prefill
        }

        if show_stats && !reprefilled {
            let token_hops = hop_sink.take();
            if !token_hops.is_empty() {
                all_hop_timings.push(token_hops);
            }
        }

        // Stop prefill spinner and print "Assistant:" header after the first forward pass.
        if generated_ids.is_empty() {
            let prefill_ms = token_start.elapsed().as_secs_f64() * 1000.0;
            if let Some(sp) = prefill_spinner.take() {
                sp.finish(format!(
                    "✓ Prefill  {prefill_ms:.0} ms  ({n_input} input token(s))"
                ))
                .await;
            }
            println!();
            println!("  Assistant:");
            print!("  ");
            use std::io::Write as _;
            std::io::stdout().flush().ok();
        }

        let next_id = match verified {
            Some(t) => t,
            // The last node sampled it, or (an older node) returned logits we sample here.
            None => crate::block_rpc::next_token(&logits_bytes, sampling)?,
        };

        // Decode and print incrementally
        let piece = match &tokenizer {
            Some(t) => t.decode(&[next_id]).ok(),
            None => Some(format!("#{next_id} ")),
        };
        if let Some(piece) = piece {
            print!("{}", piece);
            use std::io::Write as _;
            std::io::stdout().flush().ok();
        }

        let token_ms = token_start.elapsed().as_secs_f64() * 1000.0;
        if reprefilled {
            reprefill_ms.push(token_ms);
        } else {
            token_times_ms.push(token_ms);
        }

        generated_ids.push(next_id);

        if generated_ids.len() > 1 {
            gen_bar.tick(generated_ids.len(), token_ms);
        }

        // Stopping conditions
        if next_id == eos_id || generated_ids.len() >= max_tokens {
            break;
        }

        // Next decode step: send just the new token
        cur.push(next_id);
        token_start = std::time::Instant::now();
        reprefilled = false;
    }

    let total_secs = generation_start.elapsed().as_secs_f64();
    let n = generated_ids.len();
    let tps = gen_bar.tps();

    println!();
    println!();
    print_success(&format!(
        "Generated {} tok  •  {:.1} tok/s  •  {:.1}s",
        n, tps, total_secs
    ));

    if show_stats && !token_times_ms.is_empty() {
        let prefill_ms = token_times_ms[0];
        let decode_times: &[f64] = if token_times_ms.len() > 1 {
            &token_times_ms[1..]
        } else {
            &[]
        };
        let decode_avg_ms = if decode_times.is_empty() {
            0.0
        } else {
            decode_times.iter().sum::<f64>() / decode_times.len() as f64
        };
        let decode_min = decode_times.iter().copied().fold(f64::INFINITY, f64::min);
        let decode_max = decode_times
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let tps = if total_secs > 0.0 {
            n as f64 / total_secs
        } else {
            0.0
        };

        println!();
        println!("  ── Timing ────────────────────────────────────────────────");
        println!(
            "  Prefill:       {:>8.0}ms  ({} input tokens)",
            prefill_ms,
            token_ids.len()
        );
        if !decode_times.is_empty() {
            println!(
                "  Decode avg:    {:>8.0}ms/tok  (min {:.0}, max {:.0})",
                decode_avg_ms, decode_min, decode_max
            );
        }
        if !reprefill_ms.is_empty() {
            println!(
                "  Re-prefills:   {:>8}  ({:.0}ms, not in decode avg)",
                reprefill_ms.len(),
                reprefill_ms.iter().sum::<f64>()
            );
        }
        println!("  Total:         {:>8.1}s", total_secs);
        println!("  Throughput:    {:>8.1} tok/s", tps);
        println!("  Hops:          {:>8}", pinned_path.len());
        println!("  Route:         {}", router.summary());
        #[cfg(feature = "synthetic")]
        if synthetic {
            println!(
                "  Synthetic:     {:>8} steps verified, {} KV reset(s)",
                synthetic_steps, synthetic_kv_resets
            );
        }

        // Per-hop breakdown: average elapsed across all decode tokens (skip prefill at index 0).
        if !all_hop_timings.is_empty() {
            let decode_hops: Vec<&Vec<HopTiming>> = all_hop_timings.iter().skip(1).collect();
            if !decode_hops.is_empty() {
                println!();
                println!("  ── Per-hop (decode avg) ──────────────────────────────────");
                // Use first token's hops as the slot template (path is pinned, so slots are stable).
                let n_hops = decode_hops[0].len();
                for slot in 0..n_hops {
                    let times: Vec<f64> = decode_hops
                        .iter()
                        .filter_map(|tok| tok.get(slot).map(|h| h.3))
                        .collect();
                    if times.is_empty() {
                        continue;
                    }
                    let avg = times.iter().sum::<f64>() / times.len() as f64;
                    let min = times.iter().copied().fold(f64::INFINITY, f64::min);
                    let max = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    let (name, start, end, _) = &decode_hops[0][slot];
                    let blocks = end - start;
                    println!(
                        "  [{slot}] {name:<35} blocks {start:>3}–{end:>3} ({blocks:>2} blks)  \
                         avg {avg:>6.0}ms  min {min:.0}  max {max:.0}",
                    );
                }
            }
        }
    }

    print_separator();

    Ok(())
}

fn load_run_tokenizer(model_dir: &Path) -> Result<kwaai_inference::tokenizer::BpeTokenizer> {
    kwaai_inference::tokenizer::BpeTokenizer::from_file(&model_dir.join("tokenizer.json"))
        .context("Failed to load tokenizer")
}

/// Apply the chat template the vocab implies, tokenize, and prepend BOS.
/// Returns the ids and the EOS id.
fn encode_prompt(
    tokenizer: &kwaai_inference::tokenizer::BpeTokenizer,
    prompt: &str,
) -> Result<(Vec<u32>, u32)> {
    use kwaai_inference::tokenizer::Tokenizer as _;

    let formatted_prompt = format_user_turn(|t| tokenizer.token_to_id(t).is_some(), prompt);

    let mut token_ids: Vec<u32> = tokenizer
        .encode(&formatted_prompt)
        .context("Failed to encode prompt")?;

    // Prepend BOS token if available
    if let Some(bos) = tokenizer.bos_token_id() {
        token_ids.insert(0, bos);
    }
    Ok((token_ids, tokenizer.eos_token_id().unwrap_or(2)))
}

// ── streaming API ─────────────────────────────────────────────────────────────
//
// `run_streaming` is the non-printing twin of [`cmd_shard_run`]. It drives the
// same end-to-end distributed-inference path (connect p2pd → DHT discovery →
// chain pinning → tokenize → per-token forward loop) but yields events on a
// stream instead of writing to stdout. The in-process gRPC server uses this
// to power the GUI's `Session::ShardRun` operation without re-implementing the
// dispatch logic.
//
// The CLI `cmd_shard_run` deliberately remains a separate path so its existing
// stdout decoration (box headers, spinners, per-hop stats, etc.) is unchanged
// and verifiable byte-for-byte. The shared substrate is the existing pub
// helpers — `discover_chain`, `build_pinned_path_ranked`, `forward_through_chain`,
// `sample_token`, `f16_bytes_to_tensor`, `token_ids_to_bytes`,
// `BpeTokenizer::from_file` — so the only duplication is the ~50-line outer
// loop driver, which differs between the two consumers anyway.

/// Options for [`run_streaming`].
pub struct ShardRunOptions {
    /// Conversation to render and answer, ending on a user turn — or on the
    /// assistant reply to continue — see [`parse_conversation`].
    pub turns: Vec<Turn>,
    /// HF model id override. `None` means use `config.model`.
    pub model: Option<String>,
    /// Generation cap. `None` means the same default as `cmd_shard_run`
    /// uses today (200).
    pub max_tokens: Option<usize>,
    /// Pre-formed circuit id to use instead of fresh DHT discovery.
    pub circuit_id: Option<String>,
    /// Emit [`ShardRunEvent::Progress`] describing peer/block routing as it
    /// happens. Off by default: a chain of N hops over T tokens produces
    /// O(N*T) events, which is real formatting work — and they share the
    /// run's channel with tokens, so producing them unasked adds
    /// backpressure to the path the caller is actually waiting on.
    pub events: bool,
    /// Resume this conversation's session from `conversations` when it can.
    pub conversation_id: Option<String>,
    pub conversations: Option<Arc<ConversationCache>>,
}

/// Events emitted by [`run_streaming`]. Every successful generation ends with
/// `Done`; every failure ends with `Error`. No other terminal markers.
pub enum ShardRunEvent {
    /// A decoded text piece for the next generated token. Multiple `Token`s
    /// arrive before the terminator.
    Token(String),
    /// Structured progress describing what the run is doing — chain
    /// discovery, the pinned route, per-block peer dispatch. Only produced
    /// when [`ShardRunOptions::events`] is set; a consumer that does not
    /// care can ignore this arm without any change in behaviour.
    Progress(Box<InferenceProgress>),
    /// What the turn did with the conversation cache; only with a
    /// `conversation_id`, once at the decision and once before `Done`.
    Cache(CacheReport),
    /// Generation finished cleanly; says whether EOS or `max_tokens` ended it.
    Done(FinishReason),
    /// Unrecoverable error mid-generation. No further events follow.
    Error(anyhow::Error),
}

/// Why a generation ended, in OpenAI's `finish_reason` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    /// The model emitted its end token.
    Stop,
    /// `max_tokens` cut the reply off; the client may continue it.
    Length,
}

impl FinishReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
        }
    }
}

// ── Progress telemetry ────────────────────────────────────────────────────────

/// What stage of a distributed run an [`InferenceProgress`] describes.
///
/// Mirrors `kwaai.v1.InferencePhase`; see that enum for which fields each
/// phase populates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressPhase {
    Resolved,
    DiscoveryStart,
    DiscoveryResult,
    CircuitLoaded,
    ChainPinned,
    PeerDialStart,
    PeerDial,
    HopStart,
    HopOk,
    HopFailed,
    PathRebuild,
    TokenSampled,
    Complete,
}

/// Why a hop failed, which decides whether the peer stays eligible for the
/// rest of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HopFailureKind {
    /// Peer has no inference handler registered. Blacklisted for the run.
    NoHandler,
    /// Stream reset / early eof / connection closed, or a resent step the
    /// peer already ran. Not blacklisted — the peer stays eligible for the rebuilt path.
    Transient,
    /// Exceeded the per-hop deadline. Blacklisted for the run.
    Timeout,
    /// Anything else. Blacklisted for the run.
    Other,
    /// The hop no longer holds the session state expected of it. Not
    /// blacklisted: a fresh prefill cures it.
    KvStale,
}

/// One hop of a pinned route, for [`ProgressPhase::ChainPinned`].
#[derive(Debug, Clone)]
pub struct ProgressHop {
    pub peer_id: String,
    pub peer_name: String,
    pub block_start: usize,
    pub block_end: usize,
    pub is_self: bool,
    pub trust_score: Option<f64>,
    pub throughput: f64,
}

/// A single point-in-time record of what a distributed run is doing.
///
/// Mirrors `kwaai.v1.InferenceEvent` but stays free of generated proto types,
/// so `shard_cmd` remains usable from the CLI without the rpc crate;
/// `grpc_server` owns the mapping to the wire type.
#[derive(Debug, Clone)]
pub struct InferenceProgress {
    pub elapsed_ms: u64,
    pub phase: ProgressPhase,
    pub message: String,
    pub peer_id: Option<String>,
    pub peer_name: Option<String>,
    pub is_self: bool,
    pub block_start: Option<usize>,
    pub block_end: Option<usize>,
    pub total_blocks: Option<usize>,
    pub covered_blocks: Option<usize>,
    pub duration_ms: Option<f64>,
    pub token_index: Option<usize>,
    pub is_prefill: bool,
    pub candidate_index: Option<usize>,
    pub attempt: Option<usize>,
    pub ok: bool,
    /// The run's session id, as a string — see the proto field for why.
    pub session_id: Option<String>,
    /// Global sequence position of this call's first token. Not the token
    /// index: prefill advances it by the whole prompt length.
    pub seq_pos: Option<u32>,
    pub failure: Option<HopFailureKind>,
    pub model: Option<String>,
    pub dht_prefix: Option<String>,
    pub peer_count: Option<usize>,
    pub circuit_id: Option<String>,
    pub hops: Vec<ProgressHop>,
    /// COMPLETE only: progress events lost to a full channel before it.
    pub dropped_events: Option<u64>,
}

impl InferenceProgress {
    /// Empty event of `phase`, stamped relative to the run's start.
    ///
    /// The remaining fields are filled in by the builder methods below —
    /// with ~20 of them, naming only the ones a phase actually uses keeps
    /// the call sites readable.
    pub fn new(started: std::time::Instant, phase: ProgressPhase) -> Self {
        Self {
            elapsed_ms: started.elapsed().as_millis() as u64,
            phase,
            message: String::new(),
            session_id: None,
            seq_pos: None,
            peer_id: None,
            peer_name: None,
            is_self: false,
            block_start: None,
            block_end: None,
            total_blocks: None,
            covered_blocks: None,
            duration_ms: None,
            token_index: None,
            is_prefill: false,
            candidate_index: None,
            attempt: None,
            ok: false,
            failure: None,
            model: None,
            dht_prefix: None,
            peer_count: None,
            circuit_id: None,
            hops: Vec::new(),
            dropped_events: None,
        }
    }

    pub fn msg(mut self, m: impl Into<String>) -> Self {
        self.message = m.into();
        self
    }

    /// Identify the peer this event concerns, from a discovered chain entry.
    pub fn peer(mut self, entry: &BlockServerEntry, is_self: bool) -> Self {
        self.peer_id = Some(entry.peer_id.to_base58());
        self.peer_name = Some(entry.public_name.clone());
        self.is_self = is_self;
        self
    }

    pub fn blocks(mut self, start: usize, end: usize) -> Self {
        self.block_start = Some(start);
        self.block_end = Some(end);
        self
    }

    pub fn total_blocks(mut self, n: usize) -> Self {
        self.total_blocks = Some(n);
        self
    }

    pub fn covered(mut self, n: usize) -> Self {
        self.covered_blocks = Some(n);
        self
    }

    pub fn ms(mut self, d: f64) -> Self {
        self.duration_ms = Some(d);
        self
    }

    pub fn token(mut self, ctx: TokenContext) -> Self {
        self.token_index = Some(ctx.index);
        self.is_prefill = ctx.is_prefill;
        // Carried on the same builder call as the token identity, so every
        // existing hop emit site gains the correlation ids without each
        // having to remember to attach them.
        self.session_id = Some(ctx.session_id.to_string());
        self.seq_pos = Some(ctx.seq_pos);
        self
    }

    pub fn token_index(mut self, idx: usize, is_prefill: bool) -> Self {
        self.token_index = Some(idx);
        self.is_prefill = is_prefill;
        self
    }

    pub fn candidate(mut self, idx: usize) -> Self {
        self.candidate_index = Some(idx);
        self
    }

    pub fn attempt(mut self, n: usize) -> Self {
        self.attempt = Some(n);
        self
    }

    pub fn ok(mut self, ok: bool) -> Self {
        self.ok = ok;
        self
    }

    pub fn failure(mut self, kind: HopFailureKind) -> Self {
        self.failure = Some(kind);
        self
    }

    pub fn model(mut self, model: impl Into<String>, dht_prefix: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self.dht_prefix = Some(dht_prefix.into());
        self
    }

    pub fn dht_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.dht_prefix = Some(prefix.into());
        self
    }

    pub fn peer_count(mut self, n: usize) -> Self {
        self.peer_count = Some(n);
        self
    }

    pub fn circuit(mut self, id: impl Into<String>) -> Self {
        self.circuit_id = Some(id.into());
        self
    }

    pub fn hops(mut self, hops: Vec<ProgressHop>) -> Self {
        self.hops = hops;
        self
    }
}

/// Which generated token a forward pass belongs to. Telemetry only.
///
/// Threaded rather than derived from `seq_pos`, because that is a *sequence*
/// position, not a token ordinal — the two diverge after prefill, which
/// covers the whole prompt as token 0, in one pass per chunk (#301). Each
/// chunk's passes carry its own `seq_pos`.
#[derive(Debug, Clone, Copy)]
pub struct TokenContext {
    pub index: usize,
    pub is_prefill: bool,
    /// Run start, so every event carries a consistent `elapsed_ms`.
    pub started: std::time::Instant,
    /// The run's session id — the same value sent in every
    /// `InferenceRequest` and used by each server as its KV-cache key, so
    /// a hop reported here can be found in that server's own log. A prompt
    /// restarted after a failed prefill moves to a new one.
    pub session_id: u64,
    /// Global sequence position of this call's first token, as sent on the
    /// wire. Distinct from `index` for the reason given above.
    pub seq_pos: u32,
}

impl TokenContext {
    pub fn new(
        index: usize,
        is_prefill: bool,
        started: std::time::Instant,
        session_id: u64,
        seq_pos: u32,
    ) -> Self {
        Self {
            index,
            is_prefill,
            started,
            session_id,
            seq_pos,
        }
    }
}

/// Where [`forward_through_chain`] reports what it is doing.
///
/// Two consumers want different shapes: the CLI wants a `Vec<HopTiming>` it
/// can aggregate into a stats table afterwards, the daemon wants each event
/// pushed to a gRPC client as it happens. One sink with two implementations
/// keeps a single instrumentation point, so a new hop-level fact does not
/// have to be threaded twice and drift.
///
/// `emit` is sync and takes `&self` deliberately. `forward_through_chain`
/// holds `&mut P2PClient` and a borrow of the candidate across the hop loop;
/// an async or `&mut` sink would force reborrows through every timeout and
/// select boundary. Interior mutability sidesteps that entirely — and both
/// implementations are non-blocking, so the hot loop never awaits the sink.
pub trait ProgressSink: Send + Sync {
    fn emit(&self, ev: InferenceProgress);
}

/// Construct and emit an event only when a sink is attached.
///
/// Takes a closure so the event — which allocates strings — is never built
/// when `sink` is `None`. That is what makes `events: false` genuinely free
/// rather than merely unused.
#[inline]
pub fn emit_progress(sink: Option<&dyn ProgressSink>, ev: impl FnOnce() -> InferenceProgress) {
    if let Some(s) = sink {
        s.emit(ev());
    }
}

/// CLI sink: keeps successful hops as [`HopTiming`] for the `--stats` table
/// and drops everything else, so `cmd_shard_run`'s output is unchanged.
///
/// Uses a `Mutex` rather than a `RefCell` because [`ProgressSink`] is
/// `Send + Sync`: a `!Sync` sink would make `forward_through_chain`'s future
/// `!Send` and fail at the `tokio::spawn` in [`run_streaming`], with an
/// error pointing nowhere near the cause.
#[derive(Default)]
pub struct HopTimingSink {
    timings: std::sync::Mutex<Vec<HopTiming>>,
}

impl HopTimingSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drain the accumulated timings, leaving the sink empty and reusable.
    pub fn take(&self) -> Vec<HopTiming> {
        match self.timings.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(_) => Vec::new(),
        }
    }
}

impl ProgressSink for HopTimingSink {
    fn emit(&self, ev: InferenceProgress) {
        if ev.phase != ProgressPhase::HopOk {
            return;
        }
        // Rebuild exactly the tuple the pre-sink code pushed.
        if let (Some(name), Some(start), Some(end), Some(ms)) =
            (ev.peer_name, ev.block_start, ev.block_end, ev.duration_ms)
        {
            if let Ok(mut g) = self.timings.lock() {
                g.push((name, start, end, ms));
            }
        }
    }
}

/// Daemon sink: forwards progress onto the run's [`ShardRunEvent`] channel.
///
/// Uses `try_send`, so a slow or stalled consumer can never backpressure the
/// inference loop — telemetry is advisory, and dropping an event is strictly
/// better than delaying a token. Drops are counted, reported on COMPLETE and
/// logged when the sink is dropped, so a gap is never silent.
pub struct ChannelProgressSink {
    tx: tokio::sync::mpsc::Sender<ShardRunEvent>,
    dropped: std::sync::atomic::AtomicU64,
}

impl ChannelProgressSink {
    pub fn new(tx: tokio::sync::mpsc::Sender<ShardRunEvent>) -> Self {
        Self {
            tx,
            dropped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// How many events were dropped because the channel was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Send an event that must not be lost, waiting for channel room.
    /// For once-per-run events only; per-hop events go through `emit`.
    pub async fn send_awaited(&self, ev: InferenceProgress) {
        let _ = self.tx.send(ShardRunEvent::Progress(Box::new(ev))).await;
    }
}

impl Drop for ChannelProgressSink {
    // Covers the error path too, which never reaches COMPLETE.
    fn drop(&mut self) {
        let dropped = *self.dropped.get_mut();
        if dropped > 0 {
            tracing::warn!(
                dropped,
                "inference progress events dropped — client view is incomplete"
            );
        }
    }
}

impl ProgressSink for ChannelProgressSink {
    fn emit(&self, ev: InferenceProgress) {
        if self
            .tx
            .try_send(ShardRunEvent::Progress(Box::new(ev)))
            .is_err()
        {
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Drive distributed inference end-to-end and yield [`ShardRunEvent`]s as
/// tokens are produced. The final event is always `Done` or `Error`.
///
/// Behaviour notes vs [`cmd_shard_run`]:
///
/// - No stdout writes from this function. Side effects from helpers
///   (notably `print_warning` inside `forward_through_chain` on transient
///   peer errors) are unchanged — they're acceptable in the daemon context
///   today and out of scope for this refactor.
/// - The local node is honoured as a hop when it appears in the discovered
///   chain — `forward_through_chain` calls it through the daemon like any
///   other peer, just like the CLI path.
/// - On an empty chain (no peers serving the model) we poll every 2 s for up
///   to 30 s before yielding
///   `Error(anyhow!("no peers serving model …"))`.
/// - Opens its own `P2PClient` via `daemon_socket()` — matches the CLI and
///   avoids contending with `run_node`'s ownership of the daemon's primary
///   client. p2pd accepts concurrent IPC connections, so this is fine.
pub fn run_streaming(opts: ShardRunOptions) -> impl futures::Stream<Item = ShardRunEvent> {
    // We run the actual generation on a dedicated task and pipe events back
    // through an mpsc channel. This avoids the awkwardness of `?`-across-
    // `yield` inside `async_stream::stream!` and means the worker can use
    // ordinary Result propagation. The stream! body just forwards.
    //
    // Sized for progress events rather than tokens: when `opts.events` is set
    // a single token contributes two events per hop, so a multi-hop chain
    // bursts well past what a token-only channel needed. Progress is sent
    // with `try_send` and dropped when full, so a tight bound would silently
    // thin out the very telemetry the caller asked for.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ShardRunEvent>(256);

    tokio::spawn(async move {
        let result = run_streaming_inner(opts, tx.clone()).await;
        match result {
            Ok(reason) => {
                let _ = tx.send(ShardRunEvent::Done(reason)).await;
            }
            Err(e) => {
                let _ = tx.send(ShardRunEvent::Error(e)).await;
            }
        }
    });

    async_stream::stream! {
        while let Some(ev) = rx.recv().await {
            yield ev;
        }
    }
}

/// Worker that does all the I/O for `run_streaming` and sends each generated
/// piece into `tx` as a `ShardRunEvent::Token`. The terminator (`Done` or
/// `Error`) is emitted by the caller in `run_streaming` based on the
/// `Result` returned from here, so the worker never sends `Done`/`Error`
/// itself.
async fn run_streaming_inner(
    opts: ShardRunOptions,
    tx: tokio::sync::mpsc::Sender<ShardRunEvent>,
) -> Result<FinishReason> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let model_ref = opts.model.as_deref().unwrap_or(&cfg.model).to_string();
    let dht_prefix = if opts.model.is_some() && opts.model.as_deref() != Some(&cfg.model) {
        let base = model_ref.split('/').next_back().unwrap_or(&model_ref);
        base.replace('.', "-")
    } else {
        cfg.effective_dht_prefix()
    };
    let total_blocks = cfg.model_total_blocks() as usize;

    // Run clock. Every progress event is stamped relative to this, so a
    // client can lay out a timeline without trusting clock skew between us.
    let run_started = std::time::Instant::now();
    let progress = opts.events.then(|| ChannelProgressSink::new(tx.clone()));
    let sink: Option<&dyn ProgressSink> = progress.as_ref().map(|s| s as &dyn ProgressSink);

    emit_progress(sink, || {
        InferenceProgress::new(run_started, ProgressPhase::Resolved)
            .model(&model_ref, &dht_prefix)
            .total_blocks(total_blocks)
            .msg(format!("{model_ref} · {total_blocks} blocks"))
    });

    // An explicit length wins; otherwise shard.max_tokens, read per run.
    let max_tokens = opts.max_tokens.unwrap_or_else(|| cfg.shard.max_tokens());
    // Sampling defaults also mirror ShardRunArgs.
    let sampling = crate::block_rpc::SamplingParams {
        temperature: 1.0,
        top_k: 0,
        top_p: 1.0,
    };

    // p2pd connection — separate client from `run_node`'s; concurrent
    // IPC connections are supported by p2pd.
    let mut client = P2PClient::connect(&daemon_socket())
        .await
        .context("connecting to p2pd (is `kwaainet start` running?)")?;

    let peer_id_hex = client.identify().await.context("identify peer")?;
    let our_peer_id =
        PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;

    let route = RouteSource {
        our_peer_id,
        dht_prefix: dht_prefix.clone(),
        total_blocks,
        bootstrap_peers: if cfg.initial_peers.is_empty() {
            NetworkConfig::with_petals_bootstrap().bootstrap_peers
        } else {
            cfg.initial_peers.clone()
        },
        circuit_id: opts.circuit_id.clone(),
        reputation: cfg
            .reputation
            .enabled
            .then(|| Arc::new(std::sync::Mutex::new(ReputationStore::load()))),
        started: run_started,
    };
    let reputation = route.reputation.clone();

    // ── Tokenize / format prompt (matches cmd_shard_run exactly) ──
    let model_dir = hf::resolve_snapshot(&model_ref)?;
    let tokenizer_path = model_dir.join("tokenizer.json");
    let tokenizer = kwaai_inference::tokenizer::BpeTokenizer::from_file(&tokenizer_path)
        .context("Failed to load tokenizer")?;
    use kwaai_inference::tokenizer::Tokenizer as _;

    let formatted_prompt = format_chat(|t| tokenizer.token_to_id(t).is_some(), &opts.turns);

    let mut token_ids: Vec<u32> = tokenizer
        .encode(&formatted_prompt)
        .context("Failed to encode prompt")?;
    if let Some(bos) = tokenizer.bos_token_id() {
        token_ids.insert(0, bos);
    }
    let eos_id = tokenizer.eos_token_id().unwrap_or(2);
    let mode = RouteMode::resolve(None, &cfg);
    let mut router = Router::open(mode, &our_peer_id).await;
    let chunk = prefill_chunk_tokens_for_model(&model_dir);

    // ── Resume the conversation's cached session, or pin a fresh path ──
    let conversation = opts
        .conversation_id
        .as_deref()
        .zip(opts.conversations.as_deref());
    let mut turn = CacheTurn::begin(conversation, &model_ref, mode, &token_ids);
    // Read once: the cached-turn check and every pin below use the same mode.
    let local_route = cfg.shard.local_route();
    if let Some(why) = turn.enforce_local_route(&our_peer_id, local_route, token_ids.len()) {
        emit_progress(sink, || {
            InferenceProgress::new(run_started, ProgressPhase::PathRebuild)
                .msg(format!("{why} — discovering a new path"))
        });
        let _ = turn.fallback(why, token_ids.len());
    }
    if let Some(resume) = &turn.resume {
        let failed = dial_entries(
            &mut client,
            resume.ledger.path(),
            &our_peer_id,
            route.started,
            sink,
        )
        .await;
        if let Some(name) = failed.first().map(|e| e.public_name.clone()) {
            let why = format!("cached route: hop {name} unreachable");
            emit_progress(sink, || {
                InferenceProgress::new(run_started, ProgressPhase::PathRebuild)
                    .msg(format!("{why} — discovering a new path"))
            });
            let _ = turn.fallback(why, token_ids.len());
        }
    }
    let resumed = turn.resume.is_some();
    let mut chain: Option<Vec<BlockServerEntry>> = None;
    let mut unreached = std::collections::HashSet::new();
    let mut failed_peers: std::collections::HashSet<PeerId> = std::collections::HashSet::new();
    let (mut pinned_path, mut cur, mut ledger) = match turn.resume.take() {
        Some(r) => (
            r.ledger.path().to_vec(),
            PrefillCursor::resume(token_ids.clone(), r.ledger.session_id(), r.at, chunk),
            r.ledger,
        ),
        None => {
            let c = route.chain(&mut client, sink).await?;
            let path = pin_and_dial(
                &mut client,
                &c,
                total_blocks,
                &failed_peers,
                &mut unreached,
                &our_peer_id,
                local_route,
                sink.map(|s| (route.started, s)),
            )
            .await?;
            chain = Some(c);
            let cur = PrefillCursor::new(token_ids.clone(), rand_session_id(), chunk);
            let ledger = TurnLedger::fresh(cur.session_id, &path);
            (path, cur, ledger)
        }
    };
    // Generation of the pinned path: incremented on every rebuild, so a client
    // can tell the reroute after a failure from the original route.
    let mut path_attempt = 1usize;
    emit_progress(sink, || {
        InferenceProgress::new(run_started, ProgressPhase::ChainPinned)
            .hops(progress_hops(&pinned_path, &our_peer_id))
            .total_blocks(total_blocks)
            .attempt(path_attempt)
            .msg(format!(
                "{} hop(s){}",
                pinned_path.len(),
                if resumed { ", cached session" } else { "" }
            ))
    });
    if let Some(r) = turn.report() {
        let _ = tx.send(ShardRunEvent::Cache(r)).await;
    }

    let mut generated_ids: Vec<u32> = Vec::new();
    let mut token_started = std::time::Instant::now();
    // Whether a step has landed on the current session this turn.
    let mut confirmed = false;

    let finish = loop {
        // A cancelled run stores what it confirmed now, not at its next token,
        // so a regenerate sent straight after finds it.
        if tx.is_closed() {
            let _ = turn.finish(ledger);
            return Ok(FinishReason::Stop);
        }
        // While prefilling, a step is one chunk of the prompt (#301); a token
        // is sampled only once the whole prompt is in every hop's KV.
        let step = cur.step();
        let step_pos = cur.seq_pos;
        let token_ctx = TokenContext::new(
            generated_ids.len(),
            cur.prefilling(),
            run_started,
            cur.session_id,
            cur.seq_pos as u32,
        );
        let (shape, data) = token_ids_to_bytes(&step);
        let request = InferenceRequest {
            session_id: cur.session_id,
            seq_pos: cur.seq_pos as u32,
            payload_type: PayloadType::TokenIds,
            shape,
            data,
            // Sent on every chunk, including prefill chunks whose token is
            // discarded: a 4-byte reply beats [1, n, vocab] logits.
            sample: Some(sampling),
            expect_kv: None,
        };
        // Only a resumed turn's first step proves each hop's state.
        let mut kv = ledger.step_kv();
        let sent_at = std::time::Instant::now();

        let logits_bytes = match router
            .forward_kv(
                &mut client,
                &pinned_path,
                total_blocks,
                cur.session_id,
                cur.seq_pos as u32,
                request,
                Some(&our_peer_id),
                &mut failed_peers,
                &unreached,
                sink,
                reputation.clone(),
                token_ctx,
                &mut kv,
            )
            .await
        {
            Ok(r) => {
                let decode = !token_ctx.is_prefill;
                ledger.record(step_pos, &step, &kv.reported, sent_at, decode);
                confirmed = true;
                r
            }
            Err(e) => {
                // A stale cached session is the cache's failure, not the hops'.
                let refill = token_ids.len() + generated_ids.len();
                let stale = e.downcast_ref::<KvRefused>().is_some();
                let why = stale_reason(confirmed, &e);
                let fallback = if stale {
                    turn.fallback(why.clone(), refill)
                } else {
                    turn.rebuilt(&e, refill)
                };
                let uncounted = stale && fallback.is_some();
                if let Some(r) = fallback {
                    let _ = tx.send(ShardRunEvent::Cache(r)).await;
                }
                confirmed = false;
                // Rebuild the path and re-prefill in a fresh session, matching
                // cmd_shard_run's recovery behaviour.
                emit_progress(sink, || {
                    let cause = if uncounted {
                        why.clone()
                    } else {
                        format!("{e:#}")
                    };
                    let mut ev = InferenceProgress::new(run_started, ProgressPhase::PathRebuild)
                        .token(token_ctx)
                        .attempt(path_attempt + 1)
                        .msg(format!(
                            "{cause} — rebuilding path and re-prefilling {refill} token(s) in a new session"
                        ));
                    ev.block_start = e
                        .downcast_ref::<ChainPositionError>()
                        .map(|c| c.block)
                        .or_else(|| e.downcast_ref::<KvRefused>().map(|k| k.block));
                    ev
                });
                // A resumed turn skipped discovery; the rebuild needs it.
                if chain.is_none() {
                    chain = Some(route.chain(&mut client, sink).await?);
                }
                let c = chain.as_deref().unwrap_or_default();
                pinned_path = pin_and_dial(
                    &mut client,
                    c,
                    total_blocks,
                    &failed_peers,
                    &mut unreached,
                    &our_peer_id,
                    local_route,
                    sink.map(|s| (route.started, s)),
                )
                .await?;
                path_attempt += 1;
                emit_progress(sink, || {
                    InferenceProgress::new(run_started, ProgressPhase::ChainPinned)
                        .hops(progress_hops(&pinned_path, &our_peer_id))
                        .total_blocks(total_blocks)
                        .attempt(path_attempt)
                        .msg(format!("{} hop(s)", pinned_path.len()))
                });
                if uncounted {
                    cur.restart_uncounted(&generated_ids);
                } else {
                    cur.restart(&generated_ids)
                        .map_err(|r| anyhow::anyhow!("{e:#}; {r}"))?;
                }
                ledger = TurnLedger::fresh(cur.session_id, &pinned_path);
                continue;
            }
        };
        if !cur.advance(step.len()) {
            continue; // more of the prompt to prefill
        }

        let next_id = crate::block_rpc::next_token(&logits_bytes, sampling)?;

        if let Ok(piece) = tokenizer.decode(&[next_id]) {
            // If the consumer has dropped, stop generating — they're gone.
            if tx.send(ShardRunEvent::Token(piece)).await.is_err() {
                let _ = turn.finish(ledger);
                return Ok(FinishReason::Stop);
            }
        }

        emit_progress(sink, || {
            InferenceProgress::new(run_started, ProgressPhase::TokenSampled)
                .token(token_ctx)
                .ms(token_started.elapsed().as_secs_f64() * 1000.0)
        });

        generated_ids.push(next_id);

        if next_id == eos_id || generated_ids.len() >= max_tokens {
            let (finish, stop_reason) = if next_id == eos_id {
                (FinishReason::Stop, "eos")
            } else {
                (FinishReason::Length, "max_tokens")
            };
            // Emitted here because only this scope knows why generation
            // stopped; FIFO on the shared channel keeps it ahead of Done.
            // Awaited, not try_sent, so the run's summary is never the drop.
            if let Some(ref s) = progress {
                let mut ev = InferenceProgress::new(run_started, ProgressPhase::Complete)
                    .token_index(generated_ids.len(), false)
                    .ms(run_started.elapsed().as_secs_f64() * 1000.0)
                    .msg(stop_reason);
                ev.dropped_events = Some(s.dropped());
                s.send_awaited(ev).await;
            }
            break finish;
        }
        cur.push(next_id);
        token_started = std::time::Instant::now();
    };

    if let Some(r) = turn.finish(ledger) {
        let _ = tx.send(ShardRunEvent::Cache(r)).await;
    }
    Ok(finish)
}

/// Where a run's chain comes from when it has to look: a saved circuit or
/// DHT discovery, with trust scores and a dial of every entry.
struct RouteSource {
    our_peer_id: PeerId,
    dht_prefix: String,
    total_blocks: usize,
    bootstrap_peers: Vec<String>,
    circuit_id: Option<String>,
    reputation: Option<Arc<std::sync::Mutex<ReputationStore>>>,
    started: std::time::Instant,
}

impl RouteSource {
    async fn chain(
        &self,
        client: &mut P2PClient,
        sink: Option<&dyn ProgressSink>,
    ) -> Result<Vec<BlockServerEntry>> {
        let mut chain = match self.circuit_id {
            Some(ref cid) => self.circuit(client, cid, sink).await?,
            None => self.discover(client, sink).await?,
        };
        // Enrich with reputation scores if enabled (mirrors cmd_shard_run).
        if let Some(store) = self.reputation.as_ref().and_then(|r| r.lock().ok()) {
            for entry in &mut chain {
                entry.trust_score = Some(store.score(&entry.peer_id.to_base58()).score);
            }
        }
        Ok(chain)
    }

    async fn circuit(
        &self,
        client: &mut P2PClient,
        cid: &str,
        sink: Option<&dyn ProgressSink>,
    ) -> Result<Vec<BlockServerEntry>> {
        let mut circuit = load_circuit_by_id(cid)?;
        circuit.last_used_epoch = now_epoch();
        let mut all = load_circuits();
        if let Some(c) = all.iter_mut().find(|c| c.id == circuit.id) {
            c.last_used_epoch = circuit.last_used_epoch;
        }
        let _ = save_circuits(&all);
        let mut entries: Vec<BlockServerEntry> =
            circuit.chain.iter().filter_map(|e| e.to_entry()).collect();
        refresh_circuit_addrs(
            &mut entries,
            client,
            &self.our_peer_id,
            &self.dht_prefix,
            self.total_blocks,
            &self.bootstrap_peers,
        )
        .await;
        emit_progress(sink, || {
            InferenceProgress::new(self.started, ProgressPhase::CircuitLoaded)
                .circuit(cid)
                .peer_count(entries.len())
                .msg(format!("circuit {cid} · {} peers", entries.len()))
        });
        Ok(entries)
    }

    /// Poll the DHT up to 30 s for peers serving this model. Each round is
    /// reported, so a client can tell "still looking" from "wedged".
    async fn discover(
        &self,
        client: &mut P2PClient,
        sink: Option<&dyn ProgressSink>,
    ) -> Result<Vec<BlockServerEntry>> {
        let (dht_prefix, total_blocks) = (&self.dht_prefix, self.total_blocks);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut attempt = 0usize;
        let chain = loop {
            attempt += 1;
            emit_progress(sink, || {
                InferenceProgress::new(self.started, ProgressPhase::DiscoveryStart)
                    .attempt(attempt)
                    .dht_prefix(dht_prefix)
                    .msg(format!("DHT lookup for {dht_prefix} (round {attempt})"))
            });
            let found = discover_chain(
                client,
                &self.our_peer_id,
                dht_prefix,
                total_blocks,
                &self.bootstrap_peers,
            )
            .await;
            emit_progress(sink, || {
                let covered = covered_block_count(&found, total_blocks);
                InferenceProgress::new(self.started, ProgressPhase::DiscoveryResult)
                    .attempt(attempt)
                    .peer_count(found.len())
                    .covered(covered)
                    .total_blocks(total_blocks)
                    .msg(if found.is_empty() {
                        "no peers found".to_string()
                    } else {
                        format!(
                            "{} peer(s), {covered}/{total_blocks} blocks covered",
                            found.len()
                        )
                    })
            });
            if !found.is_empty() || std::time::Instant::now() >= deadline {
                break found;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        if chain.is_empty() {
            bail!("no peers serving model {dht_prefix} (waited 30s)");
        }
        Ok(chain)
    }
}

/// Dial every entry, announcing each; returns the ones that failed. Our own
/// node is never dialed, so it never fails.
async fn dial_entries<'a>(
    client: &mut P2PClient,
    entries: &'a [BlockServerEntry],
    our_peer_id: &PeerId,
    started: std::time::Instant,
    sink: Option<&dyn ProgressSink>,
) -> Vec<&'a BlockServerEntry> {
    let mut failed = Vec::new();
    for entry in entries {
        let is_self = entry.peer_id == *our_peer_id;
        // Announced first because the dial itself can take tens of seconds
        // to time out, during which the result-only event would leave the
        // client unable to say who is being waited on.
        emit_progress(sink, || {
            InferenceProgress::new(started, ProgressPhase::PeerDialStart)
                .peer(entry, is_self)
                .msg("dialing")
        });
        let dial_started = std::time::Instant::now();
        let dialed = is_self
            || client
                .connect_peer_with_addrs(&entry.peer_id, &entry.dial_addrs)
                .await
                .is_ok();
        emit_progress(sink, || {
            InferenceProgress::new(started, ProgressPhase::PeerDial)
                .peer(entry, is_self)
                .ok(dialed)
                .ms(dial_started.elapsed().as_secs_f64() * 1000.0)
                .msg(if dialed { "dialed" } else { "dial failed" })
        });
        if !dialed {
            failed.push(entry);
        }
    }
    failed
}

/// Pin a path, then dial only its peers, one at a time. A peer whose dial
/// fails joins `unreached` and the path is pinned again, so a hop the new
/// path drops is never dialed. It ends when every remote hop on the path has
/// been dialed once; a path wholly our own dials nobody.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn pin_and_dial(
    client: &mut P2PClient,
    chain: &[BlockServerEntry],
    total_blocks: usize,
    failed_peers: &std::collections::HashSet<PeerId>,
    unreached: &mut std::collections::HashSet<PeerId>,
    our_peer_id: &PeerId,
    local_route: LocalRoute,
    progress: Option<(std::time::Instant, &dyn ProgressSink)>,
) -> Result<Vec<BlockServerEntry>> {
    let (started, sink) = match progress {
        Some((t, s)) => (t, Some(s)),
        None => (std::time::Instant::now(), None),
    };
    let mut dialer = LiveDial {
        client,
        our_peer_id,
        started,
        sink,
    };
    let local = (our_peer_id, local_route);
    pin_then_dial(
        chain,
        total_blocks,
        failed_peers,
        unreached,
        local,
        &mut dialer,
    )
    .await
}

/// How [`pin_then_dial`] reaches peers: given entries to dial, the peers it
/// failed to reach.
trait Dial {
    fn dial(
        &mut self,
        fresh: Vec<BlockServerEntry>,
    ) -> impl std::future::Future<Output = Vec<PeerId>> + Send;
}

struct LiveDial<'a> {
    client: &'a mut P2PClient,
    our_peer_id: &'a PeerId,
    started: std::time::Instant,
    sink: Option<&'a dyn ProgressSink>,
}

impl Dial for LiveDial<'_> {
    async fn dial(&mut self, fresh: Vec<BlockServerEntry>) -> Vec<PeerId> {
        dial_entries(
            self.client,
            &fresh,
            self.our_peer_id,
            self.started,
            self.sink,
        )
        .await
        .iter()
        .map(|e| e.peer_id)
        .collect()
    }
}

/// [`pin_and_dial`]'s loop; `dial` is given one not-yet-dialed remote entry
/// at a time and returns it if it failed to reach it.
async fn pin_then_dial(
    chain: &[BlockServerEntry],
    total_blocks: usize,
    failed_peers: &std::collections::HashSet<PeerId>,
    unreached: &mut std::collections::HashSet<PeerId>,
    (our_peer_id, local_route): (&PeerId, LocalRoute),
    dialer: &mut impl Dial,
) -> Result<Vec<BlockServerEntry>> {
    let mut tried = std::collections::HashSet::new();
    loop {
        let path = build_pinned_path_ranked(
            chain,
            total_blocks,
            failed_peers,
            unreached,
            Some((our_peer_id, local_route)),
        )?;
        // One dial per pass: a failure re-pins before the rest of the path
        // is dialed, since the new path may not need them.
        let Some(next) = path
            .iter()
            .find(|e| e.peer_id != *our_peer_id && !tried.contains(&e.peer_id))
            .cloned()
        else {
            return Ok(path);
        };
        let peer = next.peer_id;
        tried.insert(peer);
        let failed = dialer.dial(vec![next]).await;
        if failed.is_empty() {
            // A peer that answers now loses an earlier attempt's penalty.
            unreached.remove(&peer);
        } else {
            unreached.extend(failed);
        }
    }
}

/// A resumable session, as [`CacheTurn::begin`] found it.
struct Resume {
    ledger: TurnLedger,
    at: usize,
}

/// One turn's use of the conversation cache: the decision, any fallback,
/// and the entry stored for the next turn.
struct CacheTurn<'a> {
    conversation: Option<(&'a str, &'a ConversationCache)>,
    /// From [`ConversationCache::take`]: lets only this conversation's latest turn store.
    ticket: u64,
    model: String,
    mode: RouteMode,
    state: CacheState,
    cached_tokens: usize,
    reused: usize,
    prefill_tokens: usize,
    expires_at: Option<std::time::Instant>,
    miss_reason: Option<String>,
    resume: Option<Resume>,
    /// Set once the turn fell back from a cached session; it does so once.
    fell_back: bool,
}

impl<'a> CacheTurn<'a> {
    fn begin(
        conversation: Option<(&'a str, &'a ConversationCache)>,
        model: &str,
        mode: RouteMode,
        tokens: &[u32],
    ) -> Self {
        let (ticket, entry) = conversation.map_or((0, None), |(id, c)| c.take(id));
        let d = decide(
            entry.as_ref(),
            model,
            mode,
            tokens,
            std::time::Instant::now(),
        );
        let expires_at = entry.as_ref().and_then(|e| e.expires_at());
        let resume = entry.zip(d.resume_at).and_then(|(e, at)| {
            let ledger = TurnLedger::resumed(e, at)?;
            Some(Resume { ledger, at })
        });
        let reused = resume.as_ref().map_or(0, |r| r.at);
        let mut turn = Self {
            conversation,
            ticket,
            model: model.to_string(),
            mode,
            state: d.state,
            cached_tokens: d.cached_tokens,
            reused,
            prefill_tokens: tokens.len() - reused,
            expires_at,
            miss_reason: d.miss_reason,
            resume,
            fell_back: false,
        };
        if d.resume_at.is_some() && turn.resume.is_none() {
            let _ = turn.fallback("no checkpoint to resume from".into(), tokens.len());
        }
        turn
    }

    /// The cached session cannot be used: start fresh, prefilling `refill`
    /// tokens. `Some` (the report saying so) only for the turn's one fallback.
    fn fallback(&mut self, why: String, refill: usize) -> Option<CacheReport> {
        if self.fell_back || !matches!(self.state, CacheState::Hit | CacheState::Partial) {
            return None;
        }
        self.fell_back = true;
        self.resume = None;
        self.missed(why, refill)
    }

    /// Drop the cached session when its path breaks `shard.local_route`
    /// (`never` or `only`), prefilling `refill` tokens; the reason, if dropped.
    fn enforce_local_route(
        &mut self,
        our_peer_id: &PeerId,
        mode: LocalRoute,
        refill: usize,
    ) -> Option<String> {
        let why = local_route_violation(self.resume.as_ref()?.ledger.path(), our_peer_id, mode)?;
        let _ = self.fallback(why.clone(), refill);
        Some(why)
    }

    /// A hop failed and the path was rebuilt: nothing cached survives it.
    fn rebuilt(&mut self, e: &anyhow::Error, refill: usize) -> Option<CacheReport> {
        if self.reused == 0 {
            return None;
        }
        self.missed(format!("path rebuilt: {e:#}"), refill)
    }

    fn missed(&mut self, why: String, refill: usize) -> Option<CacheReport> {
        self.state = CacheState::Miss;
        self.reused = 0;
        self.prefill_tokens = refill;
        self.miss_reason = Some(why);
        self.report()
    }

    fn report(&self) -> Option<CacheReport> {
        let (id, _) = self.conversation?;
        let now = std::time::Instant::now();
        Some(CacheReport {
            conversation_id: id.to_string(),
            state: self.state,
            cached_tokens: self.cached_tokens as u32,
            reused_tokens: self.reused as u32,
            prefill_tokens: self.prefill_tokens as u32,
            expires_at_unix_ms: self.expires_at.map(|t| unix_ms(t, now)),
            miss_reason: self.miss_reason.clone(),
        })
    }

    /// Store what the turn confirmed and report it, with the new expiry.
    fn finish(&mut self, ledger: TurnLedger) -> Option<CacheReport> {
        let (id, cache) = self.conversation?;
        let entry = ledger.into_entry(&self.model, self.mode);
        self.cached_tokens = entry.as_ref().map_or(0, |e| e.fed.len());
        self.expires_at = entry.as_ref().and_then(|e| e.expires_at());
        if let Some(e) = entry {
            cache.put(id, self.ticket, e);
        }
        self.report()
    }
}

/// Why a turn leaves its session for a hop's KV refusal: stale before any
/// step landed, lost once one had (an eviction mid-turn).
fn stale_reason(confirmed: bool, e: &anyhow::Error) -> String {
    if confirmed {
        format!("session lost mid-turn: {e:#}")
    } else {
        format!("cached session stale: {e:#}")
    }
}

/// Snapshot a pinned path as telemetry hops.
fn progress_hops(path: &[BlockServerEntry], our_peer_id: &PeerId) -> Vec<ProgressHop> {
    path.iter()
        .map(|e| ProgressHop {
            peer_id: e.peer_id.to_base58(),
            peer_name: e.public_name.clone(),
            block_start: e.start_block,
            block_end: e.end_block,
            is_self: &e.peer_id == our_peer_id,
            trust_score: e.trust_score,
            throughput: e.throughput,
        })
        .collect()
}

// ── status ────────────────────────────────────────────────────────────────────

pub async fn cmd_shard_status() -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;

    print_box_header("🧩 KwaaiNet Shard Status");
    println!("  Model:        {}", cfg.model);
    println!("  Start block:  {}", cfg.start_block());
    println!("  Blocks:       {}", cfg.blocks);
    println!(
        "  Range:        [{}, {})",
        cfg.start_block(),
        cfg.effective_end_block()
    );
    // `use_gpu` is what the *config asks for*, which is not what the process
    // ends up doing — on macOS `DeviceType::detect_best()` skips Metal because
    // candle's decode is slower than CPU, so `GPU: true` was printed while
    // inference ran on CPU (#118). Label it as configuration and state the
    // serving mode separately.
    println!("  GPU (config): {}", cfg.use_gpu);
    let auto_mlx = cfg.shard.backend == crate::config::ShardBackend::Auto
        && auto_serves_mlx(mlx_here(), hf::resolve_snapshot(&cfg.model).is_ok());
    if cfg!(target_os = "macos") && cfg.shard.backend == crate::config::ShardBackend::Mlx {
        println!("  Mode:         blocks with MLX (shard.backend: mlx)");
    } else if cfg!(target_os = "macos") && auto_mlx {
        println!("  Mode:         blocks with MLX (shard.backend: auto)");
    } else if cfg!(target_os = "macos") {
        println!(
            "  Mode:         whole model via Ollama (localhost:{})",
            cfg.ollama_port
        );
        if mlx_here() {
            println!("                the range above is used once the weights are local (shard download)");
        } else {
            println!("                the range above is unused unless shard.backend: candle");
        }
    }
    println!("  DHT prefix:   {}", cfg.effective_dht_prefix());
    println!();
    print_info("To serve this shard: kwaainet shard serve");
    print_info("To change range:     kwaainet config --set start_block 4");
    print_separator();

    Ok(())
}

// ── chain ─────────────────────────────────────────────────────────────────────

pub async fn cmd_shard_chain(args: ShardChainArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;

    let dht_prefix = args
        .dht_prefix
        .clone()
        .unwrap_or_else(|| cfg.effective_dht_prefix());

    let total_blocks = args.total_blocks;

    print_box_header("🗺  KwaaiNet Block Circuit");
    println!("  Model prefix: {}", dht_prefix);
    println!("  Querying {} blocks from DHT…", total_blocks);
    println!();

    let daemon_addr = daemon_socket();
    let mut client = match P2PClient::connect(&daemon_addr).await {
        Ok(c) => c,
        Err(_) => {
            print_error("Cannot connect to the KwaaiNet node — is it running?");
            print_info("Start it:     kwaainet start --daemon");
            print_info("Check status: kwaainet status");
            print_info("View logs:    kwaainet logs --follow");
            print_separator();
            bail!("KwaaiNet node is not running");
        }
    };

    let peer_id_hex = client.identify().await.context("identify peer")?;
    let our_peer_id =
        PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;

    let bootstrap_peers: Vec<String> = if cfg.initial_peers.is_empty() {
        NetworkConfig::with_petals_bootstrap().bootstrap_peers
    } else {
        cfg.initial_peers.clone()
    };

    let chain = discover_chain(
        &mut client,
        &our_peer_id,
        &dht_prefix,
        total_blocks,
        &bootstrap_peers,
    )
    .await;

    if chain.is_empty() {
        print_warning("No block servers found in DHT.");
        print_info("Start serving with: kwaainet shard serve");
        print_separator();
        return Ok(());
    }

    // Load reputation store for trust tier display.
    let rep_store = if cfg.reputation.enabled {
        Some(ReputationStore::load())
    } else {
        None
    };

    // Build coverage bitmap
    let mut covered = vec![false; total_blocks];
    for entry in &chain {
        covered[entry.start_block..entry.end_block.min(total_blocks)].fill(true);
    }
    let n_covered = covered.iter().filter(|&&c| c).count();

    println!(
        "  {:>3} server(s) — {}/{} blocks covered\n",
        chain.len(),
        n_covered,
        total_blocks
    );
    println!(
        "  {:<5}  {:<5}  {:<18} {:<10} NAME",
        "START", "END", "PEER ID (prefix)", "TRUST"
    );
    println!("  {}", "─".repeat(65));
    for entry in &chain {
        let peer_short = truncate_str(&entry.peer_id.to_base58(), 17);
        let tier_label = if let Some(ref store) = rep_store {
            store.score(&entry.peer_id.to_base58()).tier.as_str()
        } else {
            "—"
        };
        println!(
            "  {:>5}  {:>5}  {:<18} {:<10} {}",
            entry.start_block,
            entry.end_block,
            peer_short,
            tier_label,
            truncate_str(&entry.public_name, 24),
        );
    }
    println!();

    // Coverage bar
    print!("  Blocks: [");
    for &c in &covered {
        print!("{}", if c { "█" } else { "░" });
    }
    println!("]");
    println!();

    if n_covered < total_blocks {
        print_warning(&format!(
            "Gaps detected: {} block(s) not served",
            total_blocks - n_covered
        ));
    } else {
        print_success("Full model coverage — distributed inference ready");
    }
    print_separator();

    Ok(())
}

// ── Chain discovery ───────────────────────────────────────────────────────────

/// Metadata for one block-server node discovered from DHT.
#[derive(Debug, Clone)]
pub struct BlockServerEntry {
    pub peer_id: PeerId,
    pub start_block: usize,
    pub end_block: usize,
    pub public_name: String,
    /// Tokens/sec claimed by the peer in its DHT announcement (0.0 = unknown).
    pub throughput: f64,
    /// Local trust score for this peer (None until enriched from ReputationStore).
    pub trust_score: Option<f64>,
    /// Whether this peer announced Capacity Lease support (`capacity_lease.rs`).
    /// `false` for peers built before that feature existed. Not yet consumed
    /// by candidate selection — landed now so the decode path is ready for
    /// the shard-chain integration phase without another decoder pass.
    #[allow(dead_code)]
    pub lease_v1: bool,
    /// Bare multiaddrs from the peer's own signed record — the destination
    /// `/p2p/<its-peer-id>` stripped, a circuit's relay hop kept — as
    /// [`kwaai_p2p::peer_record::verified_addrs`] returns them.
    ///
    /// They are handed straight to the daemon, which keeps them in its
    /// learned-address map, so every later dial to the peer benefits and not
    /// just the pre-connect that supplied them. Empty for a peer running a
    /// binary that predates the field, and for one whose record failed
    /// verification.
    pub dial_addrs: Vec<libp2p::Multiaddr>,
}

/// The peers a DHT read should query, given the configured list.
///
/// With `decentralized_dht` off this is the configured list unchanged, so
/// every discovery path behaves exactly as before.
///
/// With it on, the peers this node is *actually* connected to are added. The
/// configured entries stay in the set rather than being replaced: they are
/// ordinary peers now, and on a cold start they may be all we have.
///
/// # Why this widens rather than narrows
///
/// Placement writes each key to the `k` peers nearest it, so a complete read
/// of one key would ask exactly those `k`. Discovery here is a different
/// shape — `discover_chain` asks for *every block key at once* in a single
/// `FindRequest`, and different keys have different nearest sets, so no single
/// small set of peers holds the whole answer. Asking everyone we know and
/// merging is therefore both simpler and more complete than ranking per key
/// would be at this call site, and a hivemind server answers a multi-key
/// `rpc_find` from its whole store regardless of distance.
///
/// The seam for a full iterative beam search is [`crate::placement`]: when the
/// network outgrows "ask everyone we know", the per-key ranking already exists
/// and this function becomes the place that consults it.
async fn resolve_query_peers(client: &mut P2PClient, configured: &[String]) -> Vec<String> {
    match KwaaiNetConfig::load_or_create() {
        Ok(c) if c.decentralized_dht => {}
        // Flag off, or the config could not be read: behave exactly as before.
        _ => return configured.to_vec(),
    }

    let mut out: Vec<String> = configured.to_vec();
    let seen: std::collections::HashSet<String> = configured
        .iter()
        .filter_map(|a| a.split("/p2p/").nth(1).map(str::to_string))
        .collect();

    match client.list_peers().await {
        Ok(peers) => {
            for peer in peers {
                let Ok(pid) = PeerId::from_bytes(&peer.id) else {
                    continue;
                };
                if seen.contains(&pid.to_base58()) {
                    continue;
                }
                // Any one dialable address is enough; the daemon dials on
                // demand once the peer ID is known.
                let Some(addr) = peer.addrs.first() else {
                    continue;
                };
                let Ok(ma) = libp2p::Multiaddr::try_from(addr.clone()) else {
                    continue;
                };
                out.push(format!("{ma}/p2p/{pid}"));
            }
        }
        Err(e) => {
            tracing::debug!("Decentralized discovery: could not list peers ({e})");
        }
    }

    // Cached peers, so a node whose configured peers are gone can still read.
    let cached =
        crate::peer_cache::PeerCache::load_default().dial_addrs(&out.iter().cloned().collect());
    out.extend(cached);
    out
}

/// Query bootstrap peers for all block keys of `dht_prefix` and return a
/// sorted, deduplicated list of [`BlockServerEntry`].
///
/// When `decentralized_dht` is set, the query set is widened from the
/// configured bootstraps to every peer this node knows — see
/// [`resolve_query_peers`]. Results are merged across peers either way, so a
/// partial answer from any one peer is filled in by the others.
pub async fn discover_chain(
    client: &mut P2PClient,
    our_peer_id: &PeerId,
    dht_prefix: &str,
    total_blocks: usize,
    bootstrap_peers: &[String],
) -> Vec<BlockServerEntry> {
    let our_dhtid = Sha1::new()
        .chain_update(our_peer_id.to_bytes())
        .finalize()
        .to_vec();

    // All block keys in a single FindRequest
    let keys: Vec<Vec<u8>> = (0..total_blocks)
        .map(|b| block_dht_id(dht_prefix, b))
        .collect();

    let find_req = FindRequest {
        auth: Some(RequestAuthInfo::new()),
        keys,
        peer: Some(NodeInfo { node_id: our_dhtid }),
    };
    let mut req_bytes = Vec::new();
    if find_req.encode(&mut req_bytes).is_err() {
        return vec![];
    }

    let mut servers: HashMap<String, Discovered> = HashMap::new();

    let query_peers = resolve_query_peers(client, bootstrap_peers).await;

    for addr in &query_peers {
        let Some(peer_str) = addr.split("/p2p/").nth(1) else {
            continue;
        };
        let bp = match peer_str.parse::<PeerId>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if client.connect_peer(addr).await.is_err() {
            continue;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;

        let resp_bytes = match client
            .call_unary_handler(&bp.to_bytes(), "DHTProtocol.rpc_find", &req_bytes)
            .await
        {
            Ok(b) => b,
            Err(_) => continue,
        };

        let Ok(resp) = FindResponse::decode(&resp_bytes[..]) else {
            continue;
        };

        for result in resp.results {
            if result.value.is_empty() {
                continue;
            }
            let rt = result.result_type;
            if rt == 1 {
                // FoundRegular — single value, peer_id embedded in map
                if let Some((key, entry)) = decode_server_info_regular(&result.value) {
                    merge_record(&mut servers, key, result.expiration_time, entry);
                }
            } else if rt == 2 {
                // FoundDictionary — multiple subkeys (Python Hivemind)
                decode_server_info_dictionary(&result.value, &mut servers);
            }
        }
    }

    let mut chain: Vec<BlockServerEntry> = servers.into_values().map(|d| d.entry).collect();
    chain.sort_by_key(|e| e.start_block);
    chain
}

/// One peer's record as discovery holds it, with the DHT expiry it came with.
struct Discovered {
    expiry: f64,
    entry: BlockServerEntry,
}

/// The same peer is read under every block key and from every bootstrap, and
/// those copies disagree after it re-announces — most usefully about where it
/// is reachable. A record with addresses beats one without; between two with
/// the same standing, the later expiry is the later announcement.
fn merge_record(
    out: &mut HashMap<String, Discovered>,
    key: String,
    expiry: f64,
    entry: BlockServerEntry,
) {
    let rank = |d: &Discovered| (!d.entry.dial_addrs.is_empty(), d.expiry);
    let candidate = Discovered { expiry, entry };
    match out.get(&key) {
        Some(held) if rank(held) >= rank(&candidate) => {}
        _ => {
            out.insert(key, candidate);
        }
    }
}

/// Connect to the local p2pd and resolve everything [`discover_chain`]
/// needs: the client, our own peer id, and the bootstrap peer list.
/// Shared by the CLI paths and the gRPC block-coverage handler.
pub async fn connect_for_discovery(
    cfg: &KwaaiNetConfig,
) -> Result<(P2PClient, PeerId, Vec<String>)> {
    let mut client = P2PClient::connect(&daemon_socket())
        .await
        .context("connecting to p2pd (is `kwaainet start` running?)")?;
    let peer_id_hex = client.identify().await.context("identify peer")?;
    let our_peer_id =
        PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;
    let bootstrap_peers = if cfg.initial_peers.is_empty() {
        NetworkConfig::with_petals_bootstrap().bootstrap_peers
    } else {
        cfg.initial_peers.clone()
    };
    Ok((client, our_peer_id, bootstrap_peers))
}

// ── Inference peer discovery ───────────────────────────────────────────────────

/// DHT key under which nodes advertise Ollama / shard-API availability.
pub const INFERENCE_NODES_DHT_KEY: &str = "_kwaai.inference.nodes";

/// Discover the best available inference peer from the DHT.
///
/// Queries `_kwaai.inference.nodes` first (direct Ollama/shard nodes); falls
/// back to any online block-serving peer if that key is empty.  Picks the
/// peer with the highest announced throughput.  Returns a `p2p://PEER_ID`
/// URL ready to pass to `resolve_inference_urls`.
///
/// Returns `None` when no reachable peers are found (caller should fall back
/// to localhost Ollama or surface an error).
pub async fn discover_inference_peer(
    client: &mut P2PClient,
    our_peer_id: &PeerId,
    bootstrap_peers: &[String],
    dht_prefix: Option<&str>,
    total_blocks: Option<usize>,
) -> Option<String> {
    use prost::Message as _;

    let our_dhtid = Sha1::new()
        .chain_update(our_peer_id.to_bytes())
        .finalize()
        .to_vec();

    // 1. Query _kwaai.inference.nodes for dedicated inference peers.
    let inf_key = {
        let packed = rmp_serde::to_vec(INFERENCE_NODES_DHT_KEY).ok()?;
        Sha1::new().chain_update(&packed).finalize().to_vec()
    };
    let find_req = FindRequest {
        auth: Some(RequestAuthInfo::new()),
        keys: vec![inf_key],
        peer: Some(NodeInfo {
            node_id: our_dhtid.clone(),
        }),
    };
    let mut req_bytes = Vec::new();
    find_req.encode(&mut req_bytes).ok()?;

    // (throughput, peer_id, name, the addresses the peer signed for itself)
    let mut candidates: Vec<(f64, PeerId, String, Vec<libp2p::Multiaddr>)> = Vec::new();

    let query_peers = resolve_query_peers(client, bootstrap_peers).await;

    for addr in &query_peers {
        let Some(peer_str) = addr.split("/p2p/").nth(1) else {
            continue;
        };
        let bp = match peer_str.parse::<PeerId>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        if client.connect_peer(addr).await.is_err() {
            continue;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let resp_bytes = match client
            .call_unary_handler(&bp.to_bytes(), "DHTProtocol.rpc_find", &req_bytes)
            .await
        {
            Ok(b) => b,
            Err(_) => continue,
        };
        let Ok(resp) = FindResponse::decode(&resp_bytes[..]) else {
            continue;
        };
        for result in resp.results {
            if result.value.is_empty() {
                continue;
            }
            // Values stored under _kwaai.inference.nodes use the same
            // DHTServerInfo msgpack encoding as block records.
            if result.result_type == 1 {
                if let Some(info) = decode_server_info_ext(&result.value) {
                    if info.state == 2 && version_meets_minimum(&info.version) {
                        if let Ok(pid) = info.peer_id_b58.parse::<PeerId>() {
                            candidates.push((
                                info.throughput,
                                pid,
                                info.public_name,
                                info.dial_addrs,
                            ));
                        }
                    }
                }
            } else if result.result_type == 2 {
                let mut tmp: HashMap<String, Discovered> = HashMap::new();
                decode_server_info_dictionary(&result.value, &mut tmp);
                for d in tmp.into_values() {
                    let e = d.entry;
                    candidates.push((e.throughput, e.peer_id, e.public_name, e.dial_addrs));
                }
            }
        }
    }

    // 2. Fall back to the block-serving chain when the inference key is empty.
    if candidates.is_empty() {
        if let (Some(prefix), Some(total)) = (dht_prefix, total_blocks) {
            let chain = discover_chain(client, our_peer_id, prefix, total, bootstrap_peers).await;
            for e in chain {
                candidates.push((e.throughput, e.peer_id, e.public_name, e.dial_addrs));
            }
        }
    }

    // Remove ourselves — dialling self via p2p proxy always fails.
    let our_b58 = our_peer_id.to_base58();
    candidates.retain(|(_, pid, _, _)| pid.to_base58() != our_b58);

    if candidates.is_empty() {
        return None;
    }

    // Pick the peer with the highest throughput; break ties by name for stability.
    candidates.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.2.cmp(&b.2))
    });
    let (tps, best_peer, name, dial_addrs) = &candidates[0];
    tracing::info!(
        "p2p://auto → {} ({}, {:.1} tok/s)",
        best_peer.to_base58(),
        name,
        tps
    );
    // The URL names the peer alone; the daemon keeps the addresses so the dial
    // it leads to is seeded, not bare. Best effort — the URL is still good.
    if !dial_addrs.is_empty() {
        let _ = client.connect_peer_with_addrs(best_peer, dial_addrs).await;
    }
    Some(format!("p2p://{}", best_peer.to_base58()))
}

// ── Gap detection ─────────────────────────────────────────────────────────────

/// Query the DHT and return the best `(start, end)` block range for this node.
///
/// Delegates all coverage logic to `rebalancer::pick_gap_from_chain()` so the
/// algorithm is unit-testable without a live daemon.  Never returns an error:
/// if the network is fully covered we join the least-covered window instead.
async fn pick_gap_blocks(
    client: &mut P2PClient,
    our_peer_id: &PeerId,
    dht_prefix: &str,
    total_blocks: usize,
    target_blocks: usize,
    bootstrap_peers: &[String],
) -> Result<(usize, usize)> {
    let chain = discover_chain(
        client,
        our_peer_id,
        dht_prefix,
        total_blocks,
        bootstrap_peers,
    )
    .await;

    // If the chain is empty the bootstrap peers may not have received other
    // nodes' announcements yet (propagation lag, simultaneous start).
    // Retry once after a short wait before defaulting to block 0.
    let chain = if chain.is_empty() {
        print_info("DHT returned no peers — waiting 5 s and retrying…");
        tokio::time::sleep(Duration::from_secs(5)).await;
        discover_chain(
            client,
            our_peer_id,
            dht_prefix,
            total_blocks,
            bootstrap_peers,
        )
        .await
    } else {
        chain
    };

    print_info(&format!(
        "DHT chain: {} other node(s) visible{}",
        chain.iter().filter(|e| e.peer_id != *our_peer_id).count(),
        if chain.iter().all(|e| e.peer_id == *our_peer_id) {
            " — joining as first node"
        } else {
            ""
        }
    ));

    let (start, end) =
        crate::rebalancer::pick_gap_from_chain(&chain, our_peer_id, total_blocks, target_blocks);

    // Log when joining as redundant (network is fully covered by others).
    let other_min_cov = {
        let mut cov = vec![0usize; total_blocks];
        for e in &chain {
            if e.peer_id == *our_peer_id {
                continue;
            }
            let s = e.start_block.min(total_blocks);
            let e2 = e.end_block.min(total_blocks);
            for c in &mut cov[s..e2] {
                *c += 1;
            }
        }
        cov.iter().copied().min().unwrap_or(0)
    };
    if other_min_cov > 0 {
        print_info(&format!(
            "Network fully covered (min {} node(s)/block) — \
             joining [{}, {}) as redundant.",
            other_min_cov, start, end
        ));
    }

    Ok((start, end))
}

// ── Sharding's reading of an announcement ────────────────────────────────────
//
// `announce::decode_server_info_ext` turns bytes into fields; these two turn
// fields into a `BlockServerEntry`, applying the policy only a chain builder
// has an opinion about — ONLINE-only, a version floor — and so belong with the
// consumer rather than with the wire format.

/// Parse `Ext(64, [state, throughput, {start_block, end_block, peer_id, …}])`
/// from a FoundRegular value.
///
/// Returns `(dedup_key, entry)`.  Legacy nodes (pre-v0.3.3) omit `peer_id`; we
/// synthesise a stable key from `public_name:start_block` so they still count
/// for gap detection even though they cannot be routed to directly.
fn decode_server_info_regular(bytes: &[u8]) -> Option<(String, BlockServerEntry)> {
    let info = decode_server_info_ext(bytes)?;
    // Only include ONLINE nodes (state=2); skip JOINING (1) and OFFLINE (0/-1).
    if info.state != 2 {
        return None;
    }
    if !version_meets_minimum(&info.version) {
        return None;
    }
    let (dedup_key, peer_id) = match info.peer_id_b58.parse::<PeerId>() {
        Ok(pid) => (pid.to_base58(), pid),
        Err(_) => {
            let key = format!("legacy:{}:{}", info.public_name, info.start_block);
            (key, PeerId::random())
        }
    };
    Some((
        dedup_key,
        BlockServerEntry {
            peer_id,
            start_block: info.start_block,
            end_block: info.end_block,
            public_name: info.public_name,
            throughput: info.throughput,
            trust_score: None,
            lease_v1: info.lease_v1,
            dial_addrs: info.dial_addrs,
        },
    ))
}

/// Parse `Ext(80, [expiry, created, [[subkey_bytes, value_bytes, expiry], …]])`
/// from a FoundDictionary value. Merges into `out` by peer id — see
/// [`merge_record`] for which copy of a peer wins.
fn decode_server_info_dictionary(bytes: &[u8], out: &mut HashMap<String, Discovered>) {
    let outer = match rmpv::decode::read_value(&mut &bytes[..]) {
        Ok(v) => v,
        Err(_) => return,
    };
    let inner_bytes = match &outer {
        rmpv::Value::Ext(80, b) => b.as_slice(),
        _ => return,
    };
    let inner = match rmpv::decode::read_value(&mut &inner_bytes[..]) {
        Ok(v) => v,
        Err(_) => return,
    };
    let outer_arr = match inner.as_array() {
        Some(a) if a.len() >= 3 => a,
        _ => return,
    };
    let entries = match outer_arr[2].as_array() {
        Some(e) => e,
        None => return,
    };

    for entry in entries {
        let arr = match entry.as_array() {
            Some(a) if a.len() >= 2 => a,
            _ => continue,
        };

        // Subkey is rmp_serde::to_vec(&peer_id_base58) = msgpack(string)
        let peer_id_b58 = match &arr[0] {
            rmpv::Value::String(s) => s.as_str().unwrap_or("").to_string(),
            rmpv::Value::Binary(b) => {
                // Decode as msgpack string
                match rmpv::decode::read_value(&mut b.as_slice()) {
                    Ok(rmpv::Value::String(s)) => s.as_str().unwrap_or("").to_string(),
                    _ => continue,
                }
            }
            _ => continue,
        };

        let value_bytes = match &arr[1] {
            rmpv::Value::Binary(b) => b.as_slice(),
            _ => continue,
        };
        let expiry = arr.get(2).and_then(|v| v.as_f64()).unwrap_or(0.0);

        if peer_id_b58.is_empty() {
            continue;
        }

        let peer_id = match peer_id_b58.parse::<PeerId>() {
            Ok(p) => p,
            Err(_) => continue,
        };

        if let Some(info) = decode_server_info_ext(value_bytes) {
            if info.state != 2 {
                continue;
            }
            if !version_meets_minimum(&info.version) {
                continue;
            }
            // The entry is identified by its *subkey*, but the signature was
            // checked against the `peer_id` inside the value — and one writer
            // controls both. A value naming a different peer than the subkey
            // it sits under would hand this entry `peer_id` from the subkey
            // and addresses belonging to whoever the value names. Legacy
            // records omit `peer_id` entirely, so only a present-and-different
            // one is a contradiction. Compared as ids so an alternative
            // spelling of the same peer, should one ever parse, is agreement.
            if !info.peer_id_b58.is_empty()
                && info.peer_id_b58.parse::<PeerId>().ok() != Some(peer_id)
            {
                continue;
            }
            let entry = BlockServerEntry {
                peer_id,
                start_block: info.start_block,
                end_block: info.end_block,
                public_name: info.public_name,
                throughput: info.throughput,
                trust_score: None,
                lease_v1: info.lease_v1,
                dial_addrs: info.dial_addrs,
            };
            merge_record(out, peer_id_b58.clone(), expiry, entry);
        }
    }
}

/// Minimum version required for a node's DHT record to be trusted.
/// Nodes below this version announced stale block data unconditionally.
const MIN_VERSION: (u32, u32, u32) = (0, 3, 15);

/// Parse `"kwaai-X.Y.Z"` → `(major, minor, patch)`. Returns None if unparseable.
fn parse_kwaai_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.strip_prefix("kwaai-").unwrap_or(s);
    let mut parts = s.splitn(3, '.');
    let maj = parts.next()?.parse().ok()?;
    let min = parts.next()?.parse().ok()?;
    let pat = parts
        .next()?
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()?;
    Some((maj, min, pat))
}

fn version_meets_minimum(version_str: &str) -> bool {
    match parse_kwaai_version(version_str) {
        Some(v) => v >= MIN_VERSION,
        None => false, // unparseable / missing version → pre-0.3.15, exclude
    }
}

/// The valid block counts a node may serve.
const VALID_BLOCK_COUNTS: [usize; 6] = [4, 8, 16, 24, 32, 40];

/// Whether the rebalancer should run for this node.
///
/// Two conditions, both of which were bugs when missing:
///
/// * The CLI flag is not the only way to ask. `auto_rebalance` in config was
///   never read, so `kwaainet config set auto_rebalance false` did nothing and
///   only `--auto-rebalance` counted — the same shape as #116, where a
///   configured `start_block` was ignored in favour of the flag.
/// * An operator's pin wins over either. Pinning a range says this node serves
///   *that* range; a node the operator placed must not be moved. A range merely
///   recorded by auto-assignment is not such a statement — see
///   [`KwaaiNetConfig::start_block_user_pinned`].
pub fn should_rebalance(flag: bool, cfg: &KwaaiNetConfig) -> bool {
    (flag || cfg.auto_rebalance) && !cfg.start_block_user_pinned()
}

/// Round `n` to the nearest value in `VALID_BLOCK_COUNTS`; a tie goes to the smaller.
pub fn snap_to_valid_blocks(n: usize) -> usize {
    *VALID_BLOCK_COUNTS
        .iter()
        .min_by_key(|&&v| (v as i64 - n as i64).unsigned_abs())
        .unwrap_or(&4)
}

// ── Pinned path ──────────────────────────────────────────────────────────────

/// How many of `[0, total_blocks)` at least one entry in `chain` serves.
///
/// Counts distinct positions rather than summing range widths, since ranges
/// routinely overlap — several peers serving blocks 0-8 is one eighth of a
/// 64-block model covered, not several times over. Used to report whether a
/// discovery round found a *complete* chain, which is what decides between
/// inference running and failing with a coverage gap.
pub fn covered_block_count(chain: &[BlockServerEntry], total_blocks: usize) -> usize {
    (0..total_blocks)
        .filter(|pos| {
            chain
                .iter()
                .any(|e| e.start_block <= *pos && e.end_block > *pos)
        })
        .count()
}

/// Pin a deterministic, non-overlapping path covering `[0, total_blocks)`.
///
/// The cheapest path wins, compared in order: fewest unreached hops (a hint,
/// not proof, so a last resort), then — under [`LocalRoute::Prefer`] — fewest
/// blocks served by anyone but us, then fewest hops. `failed_peers` are
/// avoided while any path avoids them, and otherwise a last resort ranked
/// like unreached peers (#393); `local` (our peer id and
/// `shard.local_route`) may also exclude our shard or everyone else's.
/// `None` is [`LocalRoute::Neutral`].
///
/// Each hop starts where the previous ended: a request carries no block
/// range, so a hop starting earlier would re-apply layers and silently
/// corrupt the activations. An earlier-starting entry is never a candidate.
pub fn build_pinned_path_ranked(
    chain: &[BlockServerEntry],
    total_blocks: usize,
    failed_peers: &std::collections::HashSet<PeerId>,
    unreached: &std::collections::HashSet<PeerId>,
    local: Option<(&PeerId, LocalRoute)>,
) -> Result<Vec<BlockServerEntry>> {
    let (us, mode) = local.map_or((None, LocalRoute::Neutral), |(p, m)| (Some(p), m));
    let is_us = |e: &BlockServerEntry| us == Some(&e.peer_id);
    let allowed = |e: &BlockServerEntry| match mode {
        LocalRoute::Never => !is_us(e),
        LocalRoute::Only => is_us(e),
        LocalRoute::Neutral | LocalRoute::Prefer => true,
    };
    let prefer_us = mode == LocalRoute::Prefer;
    let free = |e: &BlockServerEntry| prefer_us && is_us(e);
    let pinned = cheapest_path(
        chain,
        total_blocks,
        unreached,
        |e| !failed_peers.contains(&e.peer_id) && allowed(e),
        free,
    )
    .or_else(|_| {
        // A peer that failed this run is a last resort, not excluded: when
        // no path avoids every failed peer, retrying one beats failing the
        // turn. The only server for a block may have been slow, not dead —
        // a first hop over the 30 s request timeout (#393). Failed peers
        // rank as unreached, so the path uses as few of them as it can;
        // `PrefillCursor`'s caps bound the retries.
        let shunned: std::collections::HashSet<PeerId> =
            unreached.union(failed_peers).copied().collect();
        cheapest_path(chain, total_blocks, &shunned, |e| allowed(e), free)
    });
    match pinned {
        Ok(path) => Ok(path),
        Err(gap) if mode == LocalRoute::Only => anyhow::bail!(
            "This node does not serve block {gap}, and shard.local_route is 'only' — it must \
             serve every block itself (a whole-model Ollama server advertises no blocks, so it \
             does not count)"
        ),
        Err(gap) => {
            // Name the setting when our own shard would have closed the gap.
            let ours_would_cover = mode == LocalRoute::Never
                && cheapest_path(chain, total_blocks, unreached, |_| true, |_| false).is_ok();
            anyhow::bail!(
                "No server covers block {} — chain has a gap{}",
                gap,
                if ours_would_cover {
                    "; this node could, but shard.local_route is 'never'"
                } else {
                    ""
                }
            )
        }
    }
}

/// Why a path pinned earlier (a cached turn) breaks `never` or `only`, if
/// it does. `neutral` and `prefer` accept any path, so its KV is kept.
fn local_route_violation(
    path: &[BlockServerEntry],
    our_peer_id: &PeerId,
    mode: LocalRoute,
) -> Option<String> {
    let ours = |e: &BlockServerEntry| e.peer_id == *our_peer_id;
    match mode {
        LocalRoute::Never if path.iter().any(ours) => {
            Some("cached route uses this node but shard.local_route is 'never'".into())
        }
        LocalRoute::Only if !path.iter().all(ours) => {
            Some("cached route uses other peers but shard.local_route is 'only'".into())
        }
        _ => None,
    }
}

/// The DP behind [`build_pinned_path_ranked`]; `free` marks entries whose
/// blocks cost nothing. A gap returns the furthest position reached.
fn cheapest_path(
    chain: &[BlockServerEntry],
    total_blocks: usize,
    unreached: &std::collections::HashSet<PeerId>,
    usable: impl Fn(&&BlockServerEntry) -> bool,
    free: impl Fn(&BlockServerEntry) -> bool,
) -> std::result::Result<Vec<BlockServerEntry>, usize> {
    let mut edges: Vec<&BlockServerEntry> = chain
        .iter()
        .filter(|e| e.start_block < total_blocks && e.end_block > e.start_block)
        .filter(usable)
        .collect();
    // Positions ascend, so every hop into a position is relaxed before any
    // hop out of it; ties keep the first, which this order makes stable.
    edges.sort_by(|a, b| {
        a.start_block
            .cmp(&b.start_block)
            .then_with(|| b.end_block.cmp(&a.end_block))
            .then_with(|| a.peer_id.to_bytes().cmp(&b.peer_id.to_bytes()))
    });

    // (unreached hops, costed blocks, hops); tuples compare in that order.
    type Cost = (usize, usize, usize);
    // best[pos] = (cost to reach pos, index into `edges` of the hop that did).
    let mut best: Vec<Option<(Cost, Option<usize>)>> = vec![None; total_blocks + 1];
    best[0] = Some(((0, 0, 0), None));
    for (i, e) in edges.iter().enumerate() {
        let Some(((unr, blocks, hops), _)) = best[e.start_block] else {
            continue;
        };
        let end = e.end_block.min(total_blocks);
        let cost = (
            unr + usize::from(unreached.contains(&e.peer_id)),
            blocks + if free(e) { 0 } else { end - e.start_block },
            hops + 1,
        );
        if best[end].is_none_or(|(held, _)| cost < held) {
            best[end] = Some((cost, Some(i)));
        }
    }

    if best[total_blocks].is_none() {
        // The furthest position reached with no way on is where the gap is.
        return Err((0..total_blocks)
            .rev()
            .find(|&p| best[p].is_some())
            .unwrap_or(0));
    }
    let mut path = Vec::new();
    let mut pos = total_blocks;
    while let Some((_, Some(i))) = best[pos] {
        path.push(edges[i].clone());
        pos = edges[i].start_block;
    }
    path.reverse();
    Ok(path)
}

// ── Circuits ─────────────────────────────────────────────────────────────────

/// A long-lived peer path that can serve multiple chat completions.
/// Created once (chain discovery + path pinning), reused across invocations.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Circuit {
    pub id: String,
    pub pinned_path: Vec<SerializableEntry>,
    pub chain: Vec<SerializableEntry>,
    pub total_blocks: usize,
    pub ttl_secs: u64,
    pub created_epoch: u64,
    pub last_used_epoch: u64,
}

/// Serializable version of BlockServerEntry (PeerId is not Serialize).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SerializableEntry {
    pub peer_id_b58: String,
    pub start_block: usize,
    pub end_block: usize,
    pub public_name: String,
    /// The peer's dial addresses as discovered when the circuit was made.
    /// Absent from files written before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dial_addrs: Vec<String>,
}

impl SerializableEntry {
    fn from_entry(e: &BlockServerEntry) -> Self {
        Self {
            peer_id_b58: e.peer_id.to_base58(),
            start_block: e.start_block,
            end_block: e.end_block,
            public_name: e.public_name.clone(),
            dial_addrs: e.dial_addrs.iter().map(|a| a.to_string()).collect(),
        }
    }

    pub fn to_entry(&self) -> Option<BlockServerEntry> {
        let peer_id = self.peer_id_b58.parse::<PeerId>().ok()?;
        Some(BlockServerEntry {
            peer_id,
            start_block: self.start_block,
            end_block: self.end_block,
            public_name: self.public_name.clone(),
            throughput: 0.0,
            trust_score: None,
            // A persisted circuit doesn't record whether the peer supports
            // Capacity Lease — conservatively unknown/false, same as any
            // other legacy-shaped record with the key absent.
            lease_v1: false,
            dial_addrs: self
                .dial_addrs
                .iter()
                .filter_map(|a| a.parse().ok())
                .collect(),
        })
    }
}

/// A circuit loaded without addresses — saved before they were persisted,
/// or made when its peers announced none — would pre-connect by bare
/// PeerId, which is the failure circuits exist to skip. One DHT read fills
/// in what the live records say; a peer not found keeps its empty list.
pub async fn refresh_circuit_addrs(
    entries: &mut [BlockServerEntry],
    client: &mut P2PClient,
    our_peer_id: &PeerId,
    dht_prefix: &str,
    total_blocks: usize,
    bootstrap_peers: &[String],
) {
    if entries.iter().all(|e| !e.dial_addrs.is_empty()) {
        return;
    }
    let live = discover_chain(
        client,
        our_peer_id,
        dht_prefix,
        total_blocks,
        bootstrap_peers,
    )
    .await;
    fill_missing_addrs(entries, &live);
}

fn fill_missing_addrs(entries: &mut [BlockServerEntry], live: &[BlockServerEntry]) {
    for entry in entries.iter_mut().filter(|e| e.dial_addrs.is_empty()) {
        if let Some(found) = live.iter().find(|l| l.peer_id == entry.peer_id) {
            entry.dial_addrs = found.dial_addrs.clone();
        }
    }
}

fn circuits_file() -> PathBuf {
    crate::config::run_dir().join("circuits.json")
}

fn load_circuits() -> Vec<Circuit> {
    let path = circuits_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_circuits(circuits: &[Circuit]) -> Result<()> {
    let path = circuits_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(circuits)?;
    std::fs::write(&path, json)?;
    Ok(())
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Truncate to `max` Unicode scalar values, appending "..." if cut.
/// Uses char boundaries — safe for any UTF-8 input.
fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn circuit_id_from(seed: &str) -> String {
    use sha1::Digest;
    let hash = sha1::Sha1::digest(seed.as_bytes());
    hex::encode(&hash[..4])
}

/// Prune expired circuits and return the live ones.
fn prune_circuits(mut circuits: Vec<Circuit>) -> Vec<Circuit> {
    let now = now_epoch();
    circuits.retain(|c| now.saturating_sub(c.last_used_epoch) < c.ttl_secs);
    circuits
}

pub fn load_circuit_by_id(id: &str) -> Result<Circuit> {
    let circuits = prune_circuits(load_circuits());
    circuits
        .into_iter()
        .find(|c| c.id == id || c.id.starts_with(id))
        .ok_or_else(|| anyhow::anyhow!("Circuit '{}' not found (expired or never created)", id))
}

// ── Circuit commands ─────────────────────────────────────────────────────────

async fn cmd_circuit_create(args: CircuitCreateArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let dht_prefix = cfg.effective_dht_prefix();
    let total_blocks = cfg.model_total_blocks() as usize;

    print_box_header("🔗 Create Inference Circuit");
    println!("  Model prefix: {}", dht_prefix);
    println!("  Total blocks: {}", total_blocks);
    println!();

    // Connect to p2pd
    let daemon_addr = daemon_socket();
    let mut client = P2PClient::connect(&daemon_addr)
        .await
        .context("Cannot connect to node — is it running? (`kwaainet start --daemon`)")?;
    let peer_id_hex = client.identify().await.context("identify peer")?;
    let our_peer_id =
        PeerId::from_bytes(&hex::decode(&peer_id_hex)?).context("parse our peer ID")?;

    // Discover chain
    let bootstrap_peers: Vec<String> = if cfg.initial_peers.is_empty() {
        NetworkConfig::with_petals_bootstrap().bootstrap_peers
    } else {
        cfg.initial_peers.clone()
    };

    print_info("Discovering block circuit from DHT…");
    let chain = discover_chain(
        &mut client,
        &our_peer_id,
        &dht_prefix,
        total_blocks,
        &bootstrap_peers,
    )
    .await;

    // Apply optional name filter
    let chain = if let Some(ref f) = args.name_filter {
        let filtered: Vec<_> = chain
            .into_iter()
            .filter(|e| e.public_name.contains(f.as_str()))
            .collect();
        if filtered.is_empty() {
            bail!("No block servers matched name filter {:?}", f);
        }
        filtered
    } else {
        chain
    };

    println!("  Found {} node(s)", chain.len());

    // Pin by reachability, as `shard run` does — this path outlives the
    // session, so an undialable peer baked in here costs more.
    let pinned_path = pin_and_dial(
        &mut client,
        &chain,
        total_blocks,
        &std::collections::HashSet::new(),
        &mut std::collections::HashSet::new(),
        &our_peer_id,
        cfg.shard.local_route(),
        None,
    )
    .await?;

    // Generate circuit ID
    let seed = format!("{}{}", now_epoch(), our_peer_id.to_base58());
    let id = circuit_id_from(&seed);

    let circuit = Circuit {
        id: id.clone(),
        pinned_path: pinned_path
            .iter()
            .map(SerializableEntry::from_entry)
            .collect(),
        chain: chain.iter().map(SerializableEntry::from_entry).collect(),
        total_blocks,
        ttl_secs: args.ttl_minutes * 60,
        created_epoch: now_epoch(),
        last_used_epoch: now_epoch(),
    };

    // Persist
    let mut circuits = prune_circuits(load_circuits());
    circuits.push(circuit);
    save_circuits(&circuits)?;

    println!();
    print_success(&format!("Circuit {} established", id));
    println!();
    println!("  Pinned path:");
    for (i, entry) in pinned_path.iter().enumerate() {
        println!(
            "    [{:>2}] blocks {:>3}–{:>3}  {}",
            i + 1,
            entry.start_block,
            entry.end_block - 1,
            entry.public_name,
        );
    }
    println!();
    println!("  TTL: {} minutes", args.ttl_minutes);
    print_info(&format!(
        "Use: kwaainet shard run \"prompt\" --circuit {}",
        id
    ));
    print_separator();
    Ok(())
}

async fn cmd_circuit_list() -> Result<()> {
    let circuits = prune_circuits(load_circuits());
    save_circuits(&circuits)?; // write back pruned list

    print_box_header("🔗 Active Circuits");

    if circuits.is_empty() {
        println!("  No active circuits.");
        println!();
        print_info("Create one: kwaainet shard circuit create");
        print_separator();
        return Ok(());
    }

    let now = now_epoch();
    for c in &circuits {
        let age_secs = now.saturating_sub(c.created_epoch);
        let age = if age_secs >= 3600 {
            format!("{}h {}m", age_secs / 3600, (age_secs % 3600) / 60)
        } else {
            format!("{}m", age_secs / 60)
        };
        let hops = c.pinned_path.len();
        let path_str: Vec<String> = c
            .pinned_path
            .iter()
            .map(|e| {
                e.public_name
                    .split('/')
                    .next()
                    .unwrap_or(&e.public_name)
                    .to_string()
            })
            .collect();
        println!(
            "  {}  {} hop(s)  {}  created {} ago",
            c.id,
            hops,
            path_str.join(" → "),
            age
        );
    }

    println!();
    print_separator();
    Ok(())
}

async fn cmd_circuit_close(args: CircuitCloseArgs) -> Result<()> {
    let mut circuits = load_circuits();
    let before = circuits.len();
    circuits.retain(|c| c.id != args.id && !c.id.starts_with(&args.id));
    let removed = before - circuits.len();
    save_circuits(&circuits)?;

    if removed > 0 {
        print_success(&format!("Circuit {} closed", args.id));
    } else {
        print_warning(&format!("Circuit '{}' not found", args.id));
    }
    Ok(())
}

/// Hand a loaded shard to the RPC handler and tell the daemon it is live.
async fn publish_shard(
    cell: &ShardCell,
    shard: Arc<LoadedShard>,
    kv_limits: kwaai_inference::kv::KvLimits,
) {
    shard.set_kv_limits(kv_limits);
    *cell.write().await = Some(shard.clone());

    // Signal daemon that inference is live — daemon will re-announce
    // with real block coverage instead of [0, 0).
    //
    // A supervised child wrote its PID file at start; a standalone
    // `kwaainet shard serve` needs one too, or `shard_is_ready()`
    // (ready sentinel AND live process) keeps the node at JOINING.
    crate::daemon::ShardManager::new().write_pid(std::process::id());
    let ready_file = crate::daemon::ShardManager::ready_file();
    let _ = std::fs::write(&ready_file, "");
    crate::daemon::DaemonManager::new().signal_reannounce();

    // Background GC task: evict idle sessions every 30 s.
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            shard.gc_sessions();
        }
    });
}

#[cfg(feature = "synthetic")]
async fn start_synthetic_shard(
    client: &mut P2PClient,
    cell: &ShardCell,
    start_block: usize,
    end_block: usize,
    sc: crate::synthetic::SyntheticConfig,
    kv_limits: kwaai_inference::kv::KvLimits,
) -> Result<()> {
    let me = hex::decode(client.identify().await.context("identify")?)?;
    print_success(&format!(
        "Synthetic shard ready  (blocks [{start_block}, {end_block}) of {}, hidden {}, vocab {})",
        sc.total_blocks, sc.hidden_dim, sc.vocab
    ));
    let shard = crate::synthetic::SyntheticShard::new(me, start_block as u32, end_block as u32, sc);
    publish_shard(cell, Arc::new(LoadedShard::Synthetic(shard)), kv_limits).await;
    Ok(())
}

#[cfg(not(feature = "synthetic"))]
async fn start_synthetic_shard(
    _: &mut P2PClient,
    _: &ShardCell,
    _: usize,
    _: usize,
    never: std::convert::Infallible,
    _: kwaai_inference::kv::KvLimits,
) -> Result<()> {
    match never {}
}

// ── Bypass generation loop (reuse shard serve's loaded model) ────────────────

/// Run the `--local` generation loop through the running `shard serve` TCP bypass
/// server instead of loading the model a second time.
#[allow(clippy::too_many_arguments)]
async fn run_via_local_bypass(
    port: u16,
    tokenizer: &kwaai_inference::tokenizer::BpeTokenizer,
    token_ids: Vec<u32>,
    eos_id: u32,
    session_id: u64,
    max_tokens: usize,
    temperature: f32,
    top_k: usize,
    top_p: f32,
    n_input: usize,
    show_stats: bool,
) -> Result<()> {
    use kwaai_inference::tokenizer::Tokenizer as _;
    use std::io::Write as _;

    let mut current_ids = token_ids;
    let mut generated_ids: Vec<u32> = Vec::new();
    let mut seq_pos: usize = 0;

    let mut prefill_spinner: Option<crate::progress::Spinner> = Some(
        crate::progress::Spinner::start(format!("Prefilling {} input tokens", n_input)),
    );
    let mut gen_bar = crate::progress::GenBar::new(max_tokens);
    let mut token_times_ms: Vec<f64> = Vec::new();

    let cpu = candle_core::Device::Cpu;

    loop {
        let token_start = std::time::Instant::now();

        let (shape, data) = token_ids_to_bytes(&current_ids);
        let request = InferenceRequest {
            session_id,
            seq_pos: seq_pos as u32,
            payload_type: PayloadType::TokenIds,
            shape,
            data,
            // Local bypass: the logits never cross the network, so sample here.
            sample: None,
            expect_kv: None,
        };

        let response = local_inference_call(port, &request).await?;

        if response.response_type != crate::block_rpc::ResponseType::Logits {
            bail!(
                "Local shard does not cover all blocks — got {:?} response, need Logits. \
                 Ensure shard serve is configured to serve the full model.",
                response.response_type
            );
        }

        let logits = f16_bytes_to_tensor(&response.data, &response.shape, &cpu)
            .context("decode logits from bypass response")?;

        // Stop prefill spinner on first token
        if generated_ids.is_empty() {
            let prefill_ms = token_start.elapsed().as_secs_f64() * 1000.0;
            if let Some(sp) = prefill_spinner.take() {
                sp.finish(format!(
                    "✓ Prefill  {:.0} ms  ({} input tokens)",
                    prefill_ms, n_input
                ))
                .await;
            }
            println!();
            println!("  Assistant:");
            print!("  ");
            std::io::stdout().flush().ok();
        }

        let last_logits = {
            let dims = logits.dims();
            if dims.len() == 3 && dims[1] > 1 {
                use candle_core::IndexOp as _;
                logits.i((0, dims[1] - 1, ..))?
            } else {
                logits.flatten_all()?
            }
        };
        let next_id = sample_token(&last_logits, temperature, top_k, top_p)? as u32;

        if let Ok(piece) = tokenizer.decode(&[next_id]) {
            print!("{}", piece);
            std::io::stdout().flush().ok();
        }

        let token_ms = token_start.elapsed().as_secs_f64() * 1000.0;
        token_times_ms.push(token_ms);
        generated_ids.push(next_id);
        seq_pos += current_ids.len();

        if generated_ids.len() > 1 {
            gen_bar.tick(generated_ids.len(), token_ms);
        }

        if next_id == eos_id || generated_ids.len() >= max_tokens {
            break;
        }

        current_ids = vec![next_id];
    }

    let n = generated_ids.len();
    let total_secs = token_times_ms.iter().sum::<f64>() / 1000.0;
    let tps = gen_bar.tps();

    println!();
    println!();
    print_success(&format!(
        "Generated {} tok  •  {:.1} tok/s  •  {:.1}s",
        n, tps, total_secs
    ));

    if show_stats && !token_times_ms.is_empty() {
        println!();
        println!("  Per-token latency (ms):");
        for (i, ms) in token_times_ms.iter().enumerate() {
            println!("    [{:>4}]  {:.1}", i + 1, ms);
        }
    }

    print_separator();
    Ok(())
}

// ── Local inference bypass (avoids libp2p self-dial) ─────────────────────────

/// Path to the file that holds the local TCP bypass port written by `shard serve`.
fn local_server_port_file() -> std::path::PathBuf {
    crate::config::run_dir().join("shard_local.port")
}

/// Path to the file that holds the port written by `kwaainet shard api` at startup.
/// Read by `make_shard_proxy_handler` to forward incoming P2P requests to the local API.
pub fn shard_api_port_file() -> std::path::PathBuf {
    crate::config::run_dir().join("shard_api.port")
}

/// Load the block range on the engine `shard serve` was asked for.
fn load_serving_shard(
    paths: &[&Path],
    config_path: &Path,
    device: &candle_core::Device,
    start: usize,
    end: usize,
    mlx: bool,
) -> Result<LoadedShard> {
    #[cfg(mlx)]
    if mlx {
        let shard =
            kwaai_inference::mlx_shard::MlxTransformerShard::load(paths, config_path, start, end)?;
        return Ok(LoadedShard::mlx(shard));
    }
    #[cfg(not(mlx))]
    if mlx {
        bail!("this binary was built without MLX support");
    }
    Ok(LoadedShard::Candle(TransformerShard::load(
        paths,
        config_path,
        device,
        start,
        end,
    )?))
}

/// Spawn a local TCP server on `127.0.0.1:0` that serves the same
/// msgpack inference protocol as the p2pd handler, without going through p2pd.
/// Returns the bound port.  Called by `cmd_shard_serve`.
///
/// Accepts a [`ShardCell`] — returns a "warming up" error response when the
/// background load task hasn't written the shard yet.
async fn start_local_inference_server(
    shard: ShardCell,
    device: candle_core::Device,
) -> Result<u16> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind local inference server")?;
    let port = listener.local_addr()?.port();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let shard = shard.clone();
            let device = device.clone();
            tokio::spawn(async move {
                // Framing: 4-byte LE length prefix + msgpack bytes
                let mut len_buf = [0u8; 4];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    return;
                }
                let len = u32::from_le_bytes(len_buf) as usize;
                let mut buf = vec![0u8; len];
                if stream.read_exact(&mut buf).await.is_err() {
                    return;
                }

                // Grab the shard (if loaded) without holding the lock during inference.
                let shard_arc: Option<Arc<LoadedShard>> = {
                    let guard = shard.read().await;
                    guard.as_ref().cloned()
                };

                let resp_bytes = match shard_arc {
                    None => {
                        let err_resp = crate::block_rpc::InferenceResponse {
                            session_id: 0,
                            response_type: crate::block_rpc::ResponseType::HiddenStates,
                            shape: vec![],
                            data: vec![],
                            error: Some(
                                "node warming up — model loading in background".to_string(),
                            ),
                            kv: None,
                        };
                        rmp_serde::to_vec_named(&err_resp).unwrap_or_default()
                    }
                    Some(s) => {
                        match crate::block_rpc::handle_inference_request(s, device.clone(), buf)
                            .await
                        {
                            Ok(r) => rmp_serde::to_vec_named(&r).unwrap_or_default(),
                            Err(e) => {
                                let err_resp = crate::block_rpc::InferenceResponse {
                                    session_id: 0,
                                    response_type: crate::block_rpc::ResponseType::HiddenStates,
                                    shape: vec![],
                                    data: vec![],
                                    error: Some(e.to_string()),
                                    kv: None,
                                };
                                rmp_serde::to_vec_named(&err_resp).unwrap_or_default()
                            }
                        }
                    }
                };

                let len_bytes = (resp_bytes.len() as u32).to_le_bytes();
                let _ = stream.write_all(&len_bytes).await;
                let _ = stream.write_all(&resp_bytes).await;
            });
        }
    });

    Ok(port)
}

/// Call the local TCP inference bypass server (used instead of p2pd self-dial).
async fn local_inference_call(
    port: u16,
    request: &InferenceRequest,
) -> Result<crate::block_rpc::InferenceResponse> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let req_bytes = rmp_serde::to_vec_named(request).context("serialise InferenceRequest")?;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", port))
        .await
        .context("connect to local inference server")?;

    let len_bytes = (req_bytes.len() as u32).to_le_bytes();
    stream.write_all(&len_bytes).await.context("write length")?;
    stream
        .write_all(&req_bytes)
        .await
        .context("write request")?;

    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .context("read response length")?;
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.context("read response")?;

    let response: crate::block_rpc::InferenceResponse =
        rmp_serde::from_slice(&buf).context("deserialise InferenceResponse")?;
    if let Some(ref err) = response.error {
        anyhow::bail!("Local inference error: {err}");
    }
    Ok(response)
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/// SHA1(msgpack(raw_key)) — Hivemind's DHTID.generate() equivalent.
fn block_dht_id(prefix: &str, block: usize) -> Vec<u8> {
    let raw = format!("{}.{}", prefix, block);
    let packed = rmp_serde::to_vec(&raw).expect("msgpack key");
    Sha1::new().chain_update(&packed).finalize().to_vec()
}

/// UDS socket path for p2pd.
/// Override with `KWAAINET_SOCKET=/tmp/my.sock` to point at a different p2pd instance
/// (e.g. when running multiple nodes on the same machine).
pub fn daemon_socket() -> String {
    #[cfg(unix)]
    let addr = {
        let sock =
            std::env::var("KWAAINET_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET_NAME.to_string());
        format!("/unix/{}", sock)
    };
    #[cfg(not(unix))]
    let addr = "/ip4/127.0.0.1/tcp/5005".to_string();
    addr
}

/// Check whether chain entries cover every block in `0..total_blocks`.
fn coverage_check(chain: &[BlockServerEntry], total_blocks: usize) -> bool {
    let mut covered = vec![false; total_blocks];
    for entry in chain {
        covered[entry.start_block..entry.end_block.min(total_blocks)].fill(true);
    }
    covered.iter().all(|&c| c)
}

/// Collect all `*.safetensors` files in a directory (sorted for determinism).
fn collect_safetensors(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("Reading directory {}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("safetensors"))
        .collect();
    paths.sort();
    Ok(paths)
}

/// Sample the next token id from logits using temperature + top-k + top-p (nucleus) filtering.
/// Falls back to greedy argmax when temperature == 1.0, top_k == 0, top_p >= 1.0.
pub fn sample_token(
    logits: &candle_core::Tensor,
    temperature: f32,
    top_k: usize,
    top_p: f32,
) -> Result<usize> {
    use candle_core::DType;
    let logits_f32 = logits.to_dtype(DType::F32)?.flatten_all()?;
    let mut vals: Vec<f32> = logits_f32.to_vec1()?;
    let n = vals.len();

    // Temperature scaling
    if temperature != 1.0 && temperature > 0.0 {
        vals.iter_mut().for_each(|v| *v /= temperature);
    }

    // Pure greedy when no sampling is requested
    if (temperature <= 0.0 || temperature == 1.0) && top_k == 0 && top_p >= 1.0 {
        return Ok(vals
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, _)| i)
            .unwrap_or(0));
    }

    // Softmax
    let max = vals.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    vals.iter_mut().for_each(|v| *v = (*v - max).exp());
    let sum: f32 = vals.iter().sum();
    vals.iter_mut().for_each(|v| *v /= sum);

    // Build (prob, index) sorted descending by prob
    let mut indexed: Vec<(f32, usize)> =
        vals.into_iter().enumerate().map(|(i, p)| (p, i)).collect();
    indexed.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    // Top-k filter
    if top_k > 0 && top_k < n {
        indexed.truncate(top_k);
    }

    // Top-p nucleus filter
    if top_p < 1.0 {
        let mut cumsum = 0.0f32;
        let cutoff = indexed
            .iter()
            .position(|(p, _)| {
                cumsum += p;
                cumsum >= top_p
            })
            .map(|i| i + 1)
            .unwrap_or(indexed.len());
        indexed.truncate(cutoff.max(1));
    }

    // Renormalize and sample
    let total: f32 = indexed.iter().map(|(p, _)| p).sum();
    let mut rng = rand_f32() * total;
    for (p, i) in &indexed {
        rng -= p;
        if rng <= 0.0 {
            return Ok(*i);
        }
    }
    Ok(indexed[0].1)
}

/// Simple time-seeded float in [0, 1) — good enough for sampling.
fn rand_f32() -> f32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(42) as u64;
    let shuffled = ns
        .wrapping_mul(6_364_136_223_846_793_005_u64)
        .wrapping_add(1_442_695_040_888_963_407_u64);
    ((shuffled >> 33) as u32 as f32) / (u32::MAX as f32)
}

/// Prompt tokens sent per prefill step (#301). Every hop but the last replies
/// with `[1, n, hidden]` f16, so a whole-prompt step outgrows the control
/// socket's frame cap past a few hundred tokens and the request fails. A step
/// is sized to fill at most half the cap, at 2 bytes per f16 value and up to
/// 2× for msgpack writing the bytes as an integer array (#300).
fn prefill_chunk_tokens(hidden_size: usize) -> usize {
    let per_token = hidden_size.max(1) * 2 * 2;
    (kwaai_p2p_daemon::persistent::MAX_FRAME_SIZE / 2 / per_token).clamp(16, 512)
}

/// [`prefill_chunk_tokens`] for the model in `model_dir`, read from its
/// `config.json`. Without one, a hidden size of 8192 (70B) keeps the steps
/// small enough for every model the network serves today.
///
/// Read through [`kwaai_inference::hf_flat_config`]: a Gemma-4 nests
/// `hidden_size` under `text_config`, so a top-level read found nothing and
/// fell back to 8192 for a 1536-wide model — sizing every prefill step for a
/// 70B that is not the one being served.
pub(crate) fn prefill_chunk_tokens_for_model(model_dir: &Path) -> usize {
    let hidden = std::fs::read_to_string(model_dir.join("config.json"))
        .ok()
        .and_then(|s| kwaai_inference::hf_flat_config(&s).ok())
        .and_then(|v| v.get("hidden_size")?.as_u64())
        .unwrap_or(8192) as usize;
    prefill_chunk_tokens(hidden)
}

/// Times a generation loop may start over before [`TOKENS_TO_CLEAR_RESTARTS`]
/// tokens have been sampled since the last restart.
const MAX_PREFILL_RESTARTS: usize = 2;

/// Tokens sampled after a restart before the restart cap clears. One is not
/// enough: a re-prefill samples a token itself, so a hop that fails every
/// decode step would otherwise crawl on, one full re-prefill per token — and
/// now that a failed sole server is retried rather than excluded (#393),
/// nothing else would stop it. Failures this far apart are independent.
const TOKENS_TO_CLEAR_RESTARTS: usize = 8;

/// A generation loop's place in its token stream, shared by the three chain
/// clients (`cmd_shard_run`, `run_streaming_inner`, `shard api`). It hands out
/// the prompt in chunks of at most `chunk` tokens, then one sampled token at
/// a time, and tracks the session and position they go to.
pub(crate) struct PrefillCursor {
    prompt: Vec<u32>,
    /// Tokens not yet sent: what is left of the prompt, then the last sample.
    pending: Vec<u32>,
    chunk: usize,
    pub(crate) session_id: u64,
    /// Position of the first pending token.
    pub(crate) seq_pos: usize,
    /// Restarts not yet cleared by [`TOKENS_TO_CLEAR_RESTARTS`] sampled tokens.
    restarts: usize,
    /// Tokens sampled since the last restart.
    since_restart: usize,
    decoding: bool,
}

impl PrefillCursor {
    pub(crate) fn new(prompt: Vec<u32>, session_id: u64, chunk: usize) -> Self {
        Self {
            pending: prompt.clone(),
            prompt,
            chunk,
            session_id,
            seq_pos: 0,
            restarts: 0,
            since_restart: 0,
            decoding: false,
        }
    }

    /// The tokens to send next: at most `chunk` while prefilling, else the
    /// one sampled token.
    pub(crate) fn step(&self) -> Vec<u32> {
        self.pending[..self.pending.len().min(self.chunk)].to_vec()
    }

    /// Whether the next step is part of a (re-)prefill rather than a decode step.
    pub(crate) fn prefilling(&self) -> bool {
        !self.decoding
    }

    /// Record that the first `sent` pending tokens reached every hop. Returns
    /// whether a token can be sampled now, i.e. nothing is left to send.
    pub(crate) fn advance(&mut self, sent: usize) -> bool {
        self.pending.drain(..sent);
        self.seq_pos += sent;
        if self.pending.is_empty() {
            self.since_restart += 1;
            if self.since_restart >= TOKENS_TO_CLEAR_RESTARTS {
                self.restarts = 0;
            }
        }
        self.pending.is_empty()
    }

    /// Queue a sampled token for the next decode step.
    pub(crate) fn push(&mut self, token: u32) {
        self.pending = vec![token];
        self.decoding = true;
    }

    /// A cursor whose session already holds `prompt[..at]`: it sends the rest
    /// at `at`. `restart` still re-prefills the whole prompt.
    pub(crate) fn resume(prompt: Vec<u32>, session_id: u64, at: usize, chunk: usize) -> Self {
        Self {
            pending: prompt[at..].to_vec(),
            seq_pos: at,
            ..Self::new(prompt, session_id, chunk)
        }
    }

    /// Start over in a new session after a hop failed: re-prefill the prompt
    /// plus every token `generated` so far. Hops that survived the path
    /// rebuild already hold what was sent, and a replacement holds none of it,
    /// so the old session's KV is unusable. A transient failure does not
    /// blacklist its peer, and a failed sole server is retried, so the same
    /// hop can fail again: after [`MAX_PREFILL_RESTARTS`] with fewer than
    /// [`TOKENS_TO_CLEAR_RESTARTS`] tokens between them this gives up.
    pub(crate) fn restart(&mut self, generated: &[u32]) -> Result<()> {
        if self.restarts == MAX_PREFILL_RESTARTS {
            bail!(
                "gave up after {MAX_PREFILL_RESTARTS} restarts with fewer than \
                 {TOKENS_TO_CLEAR_RESTARTS} tokens between them"
            );
        }
        self.restarts += 1;
        self.since_restart = 0;
        self.restart_uncounted(generated);
        Ok(())
    }

    /// [`Self::restart`] without spending one of its attempts: for a cached
    /// session found stale, which says nothing about the hops.
    pub(crate) fn restart_uncounted(&mut self, generated: &[u32]) {
        self.session_id = rand_session_id();
        self.seq_pos = 0;
        self.pending = self.prompt.iter().chain(generated).copied().collect();
        self.decoding = false;
    }
}

/// A random session ID. Servers key KV by it, so it comes from the OS CSPRNG;
/// splitmix64 over (nanos ⊕ pid) only if that fails.
pub(crate) fn rand_session_id() -> u64 {
    let mut b = [0u8; 8];
    if getrandom::getrandom(&mut b).is_ok() {
        return u64::from_le_bytes(b);
    }
    use std::time::{SystemTime, UNIX_EPOCH};
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64) // low 64 bits of epoch-nanos
        .unwrap_or(42);
    let pid = std::process::id() as u64;
    // splitmix64: thoroughly mixes bits, eliminates collision from same-ns calls
    let mut x = ns ^ pid.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod assigned_range_is_persisted_whole {
    use crate::config::KwaaiNetConfig;

    // The auto-assign write-back used to persist only `start_block`, leaving
    // `blocks` at whatever it already was. A node assigned [8, 16) with
    // `blocks: 32` already in config therefore stored [8, 32) — a range nothing
    // chose, disagreeing with both the assignment and what the running process
    // announced. Observed on rezas-mini-2: config said [8, 32), `shard status`
    // said [8, 32), the DHT said [8, 16).
    //
    // These pin the invariant the fix restores: whatever range is assigned, the
    // pair written to config must describe exactly that range.

    fn cfg_with(start: u32, blocks: u32) -> KwaaiNetConfig {
        KwaaiNetConfig {
            model: "unsloth/Llama-3.1-8B-Instruct".to_string(),
            start_block: Some(start),
            blocks,
            ..KwaaiNetConfig::default()
        }
    }

    #[test]
    fn a_partial_write_is_what_the_bug_looked_like() {
        // start from an assignment of [8, 16) but keep a stale blocks: 32
        let broken = cfg_with(8, 32);
        assert_eq!(
            broken.effective_end_block(),
            32,
            "the stale block count silently widened the range to [8, 32)"
        );
    }

    #[test]
    fn writing_the_whole_range_keeps_config_self_consistent() {
        // what the fix writes for the same assignment
        let fixed = cfg_with(8, 8);
        assert_eq!(fixed.start_block(), 8);
        assert_eq!(
            fixed.effective_end_block(),
            16,
            "config now describes [8, 16)"
        );
    }

    #[test]
    fn a_full_model_assignment_round_trips() {
        let full = cfg_with(0, 32);
        assert_eq!(full.start_block(), 0);
        assert_eq!(full.effective_end_block(), 32);
    }
}

#[cfg(test)]
mod tests {

    /// A tokenizer vocabulary, as `format_user_turn` sees it.
    fn vocab(tokens: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |t| tokens.contains(&t)
    }

    // #293: Mistral prompts went out with no chat template, so the GUI's
    // answers looped and rambled until the token cap.
    #[test]
    fn format_user_turn_wraps_mistral_in_inst() {
        let mistral = vocab(&["<s>", "</s>", "[INST]", "[/INST]"]);
        assert_eq!(format_user_turn(&mistral, "Hi"), "[INST]Hi[/INST]");
    }

    #[test]
    fn format_user_turn_does_not_rewrap_an_inst_prompt() {
        let mistral = vocab(&["[INST]", "[/INST]"]);
        assert_eq!(
            format_user_turn(&mistral, "[INST]Hi[/INST]"),
            "[INST]Hi[/INST]"
        );
    }

    #[test]
    fn format_user_turn_keeps_llama3_and_chatml() {
        let llama = vocab(&["<|start_header_id|>", "<|end_header_id|>", "<|eot_id|>"]);
        assert_eq!(
            format_user_turn(&llama, "Hi"),
            "<|start_header_id|>user<|end_header_id|>\n\nHi<|eot_id|><|start_header_id|>assistant<|end_header_id|>\n\n"
        );
        let chatml = vocab(&["<|im_start|>", "<|im_end|>"]);
        assert_eq!(
            format_user_turn(&chatml, "Hi"),
            "<|im_start|>user\nHi<|im_end|>\n<|im_start|>assistant\n"
        );
    }

    #[test]
    fn format_user_turn_passes_base_models_through() {
        assert_eq!(format_user_turn(vocab(&["<s>"]), "Hi"), "Hi");
        // [INST] alone, without its closing token, is not the Mistral template.
        assert_eq!(format_user_turn(vocab(&["[INST]"]), "Hi"), "Hi");
    }

    /// What a resumed turn can reuse with a real tokenizer: the next turn's
    /// tokens must start with everything the hops were fed (#339). Run with
    /// `KWAAINET_CHAT_TOKENIZERS=<tokenizer.json>[:<tokenizer.json>…] cargo test -- --ignored`.
    #[test]
    #[ignore = "needs real tokenizer.json files"]
    fn a_rendered_transcript_extends_what_the_hops_hold() {
        use kwaai_inference::tokenizer::{BpeTokenizer, Tokenizer as _};
        let paths = std::env::var("KWAAINET_CHAT_TOKENIZERS").expect("KWAAINET_CHAT_TOKENIZERS");
        let answers = [
            "The capital of France is Paris.",
            "Rome.\n\nIt has been Italy's capital since 1871.",
            "Here is a list:\n\n1. **Madrid** — Spain\n2. Lisbon, Portugal\n\n```python\nprint(\"hi\")\n```",
            "  Leading spaces, a trailing newline.\n",
        ];
        for path in paths.split(':') {
            let tok = BpeTokenizer::from_file(std::path::Path::new(path)).expect("tokenizer");
            let has = |t: &str| tok.token_to_id(t).is_some();
            let encode = |turns: &[Turn]| {
                let mut ids = tok.encode(&format_chat(has, turns)).expect("encode");
                ids.splice(0..0, tok.bos_token_id());
                ids
            };
            let mut turns = vec![
                Turn {
                    role: Role::System,
                    content: "Be brief.".into(),
                },
                Turn::user("What is the capital of France?"),
            ];
            for (i, answer) in answers.iter().enumerate() {
                // The hops hold the prompt plus every sampled token but the last
                // (the stop token is sampled, never fed).
                let mut fed = encode(&turns);
                let generated = tok.encode(answer).expect("encode answer");
                fed.extend(&generated);
                let text = tok.decode(&generated).expect("decode");
                turns.push(Turn {
                    role: Role::Assistant,
                    content: text,
                });
                turns.push(Turn::user(format!("Question {}?", i + 2)));
                let next = encode(&turns);
                let lcp = next.iter().zip(&fed).take_while(|(a, b)| a == b).count();
                assert_eq!(
                    lcp,
                    fed.len(),
                    "{path}: turn {} reuses {lcp} of {} fed tokens",
                    i + 2,
                    fed.len()
                );
            }
        }
    }

    fn convo(turns: &[(&'static str, &'static str)]) -> Vec<Turn> {
        parse_conversation(turns.iter().copied(), false).expect("valid conversation")
    }

    const MULTI: &[(&str, &str)] = &[
        ("system", "Be brief."),
        ("user", "Hi"),
        ("assistant", "Hello."),
        ("user", "Bye"),
    ];

    #[test]
    fn format_chat_renders_every_turn_in_llama3() {
        let llama = vocab(&["<|start_header_id|>", "<|end_header_id|>", "<|eot_id|>"]);
        assert_eq!(
            format_chat(llama, &convo(MULTI)),
            "<|start_header_id|>system<|end_header_id|>\n\nBe brief.<|eot_id|>\
             <|start_header_id|>user<|end_header_id|>\n\nHi<|eot_id|>\
             <|start_header_id|>assistant<|end_header_id|>\n\nHello.<|eot_id|>\
             <|start_header_id|>user<|end_header_id|>\n\nBye<|eot_id|>\
             <|start_header_id|>assistant<|end_header_id|>\n\n"
        );
    }

    #[test]
    fn format_chat_renders_every_turn_in_chatml() {
        let chatml = vocab(&["<|im_start|>", "<|im_end|>"]);
        assert_eq!(
            format_chat(chatml, &convo(MULTI)),
            "<|im_start|>system\nBe brief.<|im_end|>\n\
             <|im_start|>user\nHi<|im_end|>\n\
             <|im_start|>assistant\nHello.<|im_end|>\n\
             <|im_start|>user\nBye<|im_end|>\n\
             <|im_start|>assistant\n"
        );
    }

    #[test]
    fn format_chat_closes_mistral_answers_with_eos() {
        let mistral = vocab(&["[INST]", "[/INST]"]);
        assert_eq!(
            format_chat(mistral, &convo(MULTI)),
            "[INST]Hi[/INST]Hello.</s>[INST]Be brief.\n\nBye[/INST]"
        );
        let with_sys = vocab(&["[INST]", "[/INST]", "[SYSTEM_PROMPT]"]);
        assert_eq!(
            format_chat(with_sys, &convo(MULTI)),
            "[SYSTEM_PROMPT]Be brief.[/SYSTEM_PROMPT][INST]Hi[/INST]Hello.</s>[INST]Bye[/INST]"
        );
    }

    /// Continuing renders exactly the original prompt plus the partial reply,
    /// so the model resumes mid-answer from the text it was given.
    #[test]
    fn format_chat_leaves_a_continued_reply_open() {
        let mut cont = MULTI.to_vec();
        cont.push(("assistant", "Good"));
        let cont = parse_conversation(cont.iter().copied(), true).expect("valid continuation");
        for v in [
            vocab(&["<|start_header_id|>", "<|end_header_id|>", "<|eot_id|>"]),
            vocab(&["<|im_start|>", "<|im_end|>"]),
            vocab(&["[INST]", "[/INST]"]),
            vocab(&["[INST]", "[/INST]", "[SYSTEM_PROMPT]"]),
            vocab(&["<s>"]),
        ] {
            assert_eq!(
                format_chat(&v, &cont),
                format_chat(&v, &convo(MULTI)) + "Good"
            );
        }
    }

    #[test]
    fn format_chat_joins_turns_for_base_models() {
        assert_eq!(
            format_chat(vocab(&["<s>"]), &convo(MULTI)),
            "Be brief.\n\nHi\n\nHello.\n\nBye"
        );
    }

    #[test]
    fn parse_conversation_rejects_what_no_template_can_render() {
        let err = |t: &[(&'static str, &'static str)]| {
            parse_conversation(t.iter().copied(), false).unwrap_err()
        };
        assert!(err(&[]).contains("no turns"));
        assert!(err(&[("tool", "x")]).contains("unknown role"));
        assert!(err(&[("user", "a"), ("system", "b"), ("user", "c")]).contains("only come first"));
        assert!(err(&[("user", "a"), ("assistant", "b")]).contains("last turn"));
        assert!(err(&[("user", "a"), ("user", "b")]).contains("alternate"));
        assert!(err(&[("assistant", "a"), ("user", "b")]).contains("alternate"));
        assert!(err(&[("system", "s"), ("assistant", "a"), ("user", "b")]).contains("alternate"));
        assert!(err(&[("system", "s")]).contains("last turn"));
    }

    #[test]
    fn parse_conversation_continues_only_an_assistant_reply() {
        let cont = |t: &[(&'static str, &'static str)]| parse_conversation(t.iter().copied(), true);
        assert!(cont(&[("user", "a"), ("assistant", "b")]).is_ok());
        assert!(cont(&[("user", "a")]).unwrap_err().contains("last turn"));
        assert!(cont(&[("user", "a"), ("assistant", " \n")])
            .unwrap_err()
            .contains("no assistant reply"));
        assert!(cont(&[("assistant", "b")])
            .unwrap_err()
            .contains("alternate"));
    }

    #[test]
    fn range_is_pinned_only_by_the_operator() {
        use super::range_is_pinned;
        let cfg = KwaaiNetConfig::default();
        assert!(!range_is_pinned(None, None, &cfg), "defaults pin nothing");
        assert!(range_is_pinned(Some(8), None, &cfg));
        assert!(range_is_pinned(None, Some(8), &cfg));
        let auto = KwaaiNetConfig {
            start_block: Some(8),
            start_block_auto: true,
            ..Default::default()
        };
        assert!(
            !range_is_pinned(None, None, &auto),
            "auto-assigned is not a pin"
        );
        let user = KwaaiNetConfig {
            start_block: Some(8),
            ..Default::default()
        };
        assert!(range_is_pinned(None, None, &user));
    }

    use super::*;
    use crate::announce::DHTServerInfo;
    use crate::routing::{classify_hop_failure, hop_candidates};
    use libp2p::Multiaddr;

    fn server(peer_id: PeerId, start: usize, end: usize) -> BlockServerEntry {
        BlockServerEntry {
            peer_id,
            start_block: start,
            end_block: end,
            public_name: String::new(),
            throughput: 1.0,
            trust_score: None,
            lease_v1: false,
            dial_addrs: Vec::new(),
        }
    }

    /// #301: one prefill step's reply fits the control socket's frame cap,
    /// even at msgpack's worst case of 2 bytes per byte. The cases are the
    /// hidden sizes the network serves: 8B, Mistral Small 24B, 70B.
    #[test]
    fn a_prefill_steps_reply_fits_the_frame_cap() {
        let cap = kwaai_p2p_daemon::persistent::MAX_FRAME_SIZE;
        for (hidden, want) in [(4096, 320), (5120, 256), (8192, 160)] {
            let chunk = prefill_chunk_tokens(hidden);
            assert_eq!(chunk, want, "hidden {hidden}");
            assert!(chunk * hidden * 2 * 2 <= cap / 2, "hidden {hidden}");
        }
        // The clamp: tiny models don't send thousand-token steps, and huge
        // ones still make progress.
        assert_eq!(prefill_chunk_tokens(64), 512);
        assert_eq!(prefill_chunk_tokens(1 << 20), 16);
    }

    #[test]
    fn auto_serves_mlx_only_with_an_mlx_build_and_local_weights() {
        assert!(auto_serves_mlx(true, true));
        assert!(!auto_serves_mlx(true, false), "auto never downloads");
        assert!(
            !auto_serves_mlx(false, true),
            "Intel or a build without mlx"
        );
        assert!(!auto_serves_mlx(false, false));
    }

    #[test]
    fn the_chunk_size_comes_from_the_models_config() {
        let dir = std::env::temp_dir().join(format!("kwaai-301-{}", rand_session_id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Without a config.json, assume 70B's hidden size.
        assert_eq!(prefill_chunk_tokens_for_model(&dir), 160);
        std::fs::write(dir.join("config.json"), r#"{"hidden_size": 5120}"#).unwrap();
        assert_eq!(prefill_chunk_tokens_for_model(&dir), 256);
        // A Gemma-4 nests hidden_size under text_config. A top-level read
        // found nothing and fell back to 8192 — 70B's size — so every prefill
        // step was cut to 160 tokens for a 1536-wide model, three times more
        // round trips than the 512 the frame cap allows.
        std::fs::write(
            dir.join("config.json"),
            r#"{"model_type":"gemma4","text_config":{"hidden_size":1536}}"#,
        )
        .unwrap();
        assert_eq!(prefill_chunk_tokens_for_model(&dir), 512);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `PrefillCursor` is how all three generation loops walk their tokens:
    /// the prompt in steps of at most `chunk` at consecutive positions in
    /// one session, sampling only after the last; then one token per step.
    #[test]
    fn a_long_prompt_is_sent_in_consecutive_chunks() {
        let prompt: Vec<u32> = (0..2000).collect();
        let chunk = prefill_chunk_tokens(5120);
        let mut cur = PrefillCursor::new(prompt.clone(), 42, chunk);
        let (mut sent, mut steps) = (Vec::new(), Vec::new());
        loop {
            let step = cur.step();
            assert!(!step.is_empty() && step.len() <= chunk);
            assert_eq!(cur.session_id, 42);
            steps.push((cur.seq_pos, step.len()));
            sent.extend_from_slice(&step);
            if cur.advance(step.len()) {
                break;
            }
        }
        assert_eq!(sent, prompt);
        assert_eq!(steps.len(), 2000usize.div_ceil(chunk));
        assert_eq!(steps[1], (chunk, chunk));
        // Decode: one sampled token at the next position, never split.
        cur.push(7);
        assert_eq!((cur.step(), cur.seq_pos), (vec![7], 2000));
        assert!(cur.advance(1));
        assert_eq!(cur.seq_pos, 2001);
    }

    /// A failure mid-prefill starts the prompt over from position 0 in a new
    /// session, and a hop that keeps failing ends the run rather than
    /// restarting it forever.
    #[test]
    fn a_prefill_restart_starts_over_in_a_new_session_a_bounded_number_of_times() {
        let prompt: Vec<u32> = (0..600).collect();
        let mut cur = PrefillCursor::new(prompt.clone(), 42, 256);
        for _ in 0..MAX_PREFILL_RESTARTS {
            assert!(!cur.advance(cur.step().len())); // one chunk lands, then a hop fails
            let old = cur.session_id;
            cur.restart(&[]).unwrap();
            assert_ne!(cur.session_id, old);
            assert_eq!((cur.seq_pos, cur.step()), (0, prompt[..256].to_vec()));
        }
        assert!(cur.restart(&[]).is_err());
    }

    /// A resumed cursor sends only what the session lacks, at its position;
    /// a restart from it re-prefills everything in a new session.
    #[test]
    fn a_resumed_cursor_sends_the_tail_and_restarts_from_zero() {
        let prompt: Vec<u32> = (0..300).collect();
        let mut cur = PrefillCursor::resume(prompt.clone(), 42, 250, 32);
        assert_eq!((cur.session_id, cur.seq_pos), (42, 250));
        assert!(cur.prefilling());
        assert_eq!(cur.step(), prompt[250..282].to_vec());
        assert!(!cur.advance(32));
        assert_eq!(cur.step(), prompt[282..].to_vec());
        assert!(cur.advance(18));
        cur.push(7);
        cur.restart(&[7]).unwrap();
        assert_ne!(cur.session_id, 42);
        assert_eq!((cur.seq_pos, cur.step()), (0, prompt[..32].to_vec()));
    }

    /// A stale cached session falls back without spending a restart.
    #[test]
    fn an_uncounted_restart_leaves_the_cap_alone() {
        let mut cur = PrefillCursor::resume(vec![1, 2, 3, 4], 42, 3, 256);
        cur.restart_uncounted(&[]);
        assert_eq!((cur.seq_pos, cur.step()), (0, vec![1, 2, 3, 4]));
        for _ in 0..MAX_PREFILL_RESTARTS {
            cur.restart(&[]).unwrap();
        }
        assert!(cur.restart(&[]).is_err());
    }

    /// A resumed turn that falls back says so once, as a MISS that now
    /// prefills everything; later failures are ordinary restarts.
    #[test]
    fn a_fallback_reports_a_miss_with_the_full_prefill_once() {
        use crate::routing::conversation_cache::{CacheState, ConversationCache, TurnLedger};
        use crate::routing::HopKv;
        let path = vec![server(PeerId::random(), 0, 32)];
        let fed: Vec<u32> = (0..100).collect();
        let mut l = TurnLedger::fresh(5, &path);
        let kv = kwaai_inference::kv::KvState {
            len: 100,
            digest: [1; 32],
            expires_in_s: 600,
        };
        let r = [HopKv {
            peer_id: path[0].peer_id,
            start_block: 0,
            kv: Some(kv),
        }];
        l.record(0, &fed, &r, std::time::Instant::now(), false);
        let cache = ConversationCache::default();
        let (ticket, _) = cache.take("c");
        cache.put("c", ticket, l.into_entry("m", RouteMode::Star).unwrap());

        let mut tokens = fed.clone();
        tokens.push(7);
        let mut turn = CacheTurn::begin(Some(("c", &cache)), "m", RouteMode::Star, &tokens);
        let first = turn.report().unwrap();
        assert_eq!(
            (first.state, first.reused_tokens, first.prefill_tokens),
            (CacheState::Hit, 100, 1)
        );
        let why = stale_reason(true, &anyhow::anyhow!("KV_MISS"));
        assert!(why.starts_with("session lost mid-turn"), "{why}");
        let r = turn.fallback(why.clone(), 103).unwrap();
        assert_eq!(
            (r.state, r.reused_tokens, r.prefill_tokens),
            (CacheState::Miss, 0, 103)
        );
        assert_eq!(r.miss_reason, Some(why));
        assert!(turn.fallback("again".into(), 103).is_none());
        assert!(stale_reason(false, &anyhow::anyhow!("x")).starts_with("cached session stale"));
    }

    /// The cap clears after a few sampled tokens, so independent failures
    /// spread over a long run don't add up to end it.
    #[test]
    fn sampled_tokens_reset_the_restart_cap() {
        let mut cur = PrefillCursor::new(vec![1, 2, 3], 42, 256);
        let mut t = 0;
        for _ in 0..2 * MAX_PREFILL_RESTARTS {
            cur.restart(&[]).unwrap();
            for _ in 0..TOKENS_TO_CLEAR_RESTARTS {
                assert!(cur.advance(cur.step().len()));
                cur.push(t);
                t += 1;
            }
        }
    }

    /// #393: a hop that fails every decode step, now retried rather than
    /// excluded, still ends the run: one token per re-prefill does not
    /// clear the cap.
    #[test]
    fn a_restart_after_every_token_still_gives_up() {
        let mut cur = PrefillCursor::new(vec![1, 2, 3], 42, 256);
        let mut gave_up = None;
        for t in 0..10u32 {
            if let Err(e) = cur.restart(&[]) {
                gave_up = Some((t, e.to_string()));
                break;
            }
            assert!(cur.advance(cur.step().len()));
            cur.push(t);
        }
        let (t, e) = gave_up.expect("the cap never fired");
        assert_eq!(t as usize, MAX_PREFILL_RESTARTS, "{e}");
        assert!(e.contains("gave up after"), "{e}");
    }

    #[test]
    fn pinning_ranks_reached_peers_first_and_unreached_last() {
        let reached = PeerId::random();
        let unreached = PeerId::random();
        let failed = PeerId::random();
        let none = std::collections::HashSet::new();
        let skip: std::collections::HashSet<PeerId> = [unreached].into_iter().collect();
        let ids = |path: Vec<BlockServerEntry>| path.iter().map(|e| e.peer_id).collect::<Vec<_>>();

        // Equal spans: the connected peer wins, whatever order the chain is in.
        let chain = vec![server(unreached, 0, 32), server(reached, 0, 32)];
        assert_eq!(
            ids(build_pinned_path_ranked(&chain, 32, &none, &skip, None).unwrap()),
            [reached]
        );

        // A longer span does not beat reachability…
        let chain = vec![
            server(unreached, 0, 32),
            server(reached, 0, 16),
            server(reached, 16, 32),
        ];
        assert_eq!(
            ids(build_pinned_path_ranked(&chain, 32, &none, &skip, None).unwrap()),
            [reached, reached]
        );

        // …but an unreached peer is still used where nothing else covers.
        let chain = vec![server(reached, 0, 16), server(unreached, 16, 32)];
        assert_eq!(
            ids(build_pinned_path_ranked(&chain, 32, &none, &skip, None).unwrap()),
            [reached, unreached]
        );

        // A failed hop is excluded outright; the rebuild then prefers the
        // connected peer over the unreached one — the case that sent a
        // rebuild to a peer with no address at all.
        let chain = vec![
            server(failed, 0, 32),
            server(unreached, 0, 32),
            server(reached, 0, 32),
        ];
        let failed_set: std::collections::HashSet<PeerId> = [failed].into_iter().collect();
        assert_eq!(
            ids(build_pinned_path_ranked(&chain, 32, &failed_set, &skip, None).unwrap()),
            [reached]
        );
    }

    /// Every hop starts where the previous one ended — the invariant the
    /// "Pinned path" table and `forward_through_chain` both rely on.
    fn assert_contiguous(path: &[BlockServerEntry], total: usize) {
        assert_eq!(path[0].start_block, 0);
        for w in path.windows(2) {
            assert_eq!(
                w[0].end_block, w[1].start_block,
                "overlap or gap in {path:?}"
            );
        }
        assert!(path.last().unwrap().end_block >= total);
    }

    #[test]
    fn pinning_never_overlaps_ranges() {
        let a = PeerId::random();
        let u = PeerId::random();
        let none = std::collections::HashSet::new();
        let skip: std::collections::HashSet<PeerId> = [u].into_iter().collect();
        let ids = |path: &[BlockServerEntry]| path.iter().map(|e| e.peer_id).collect::<Vec<_>>();

        // A reached 0–15 beside an unreached 0–31: A alone leaves a gap at 16
        // and U starting at 0 must not follow it, so the walk backs out to U.
        let chain = vec![server(a, 0, 16), server(u, 0, 32)];
        let path = build_pinned_path_ranked(&chain, 32, &none, &skip, None).unwrap();
        assert_contiguous(&path, 32);
        assert_eq!(ids(&path), [u]);

        // Give A a reached successor and the reached pair wins over the span.
        let b = PeerId::random();
        let chain = vec![server(a, 0, 16), server(u, 0, 32), server(b, 16, 32)];
        let path = build_pinned_path_ranked(&chain, 32, &none, &skip, None).unwrap();
        assert_contiguous(&path, 32);
        assert_eq!(ids(&path), [a, b]);

        // Ranges that only overlap can never form a path: the error names
        // the position nothing starts at, rather than silently re-applying
        // blocks 8–15.
        let chain = vec![server(a, 0, 16), server(b, 8, 32)];
        let err = build_pinned_path_ranked(&chain, 32, &none, &none, None).unwrap_err();
        assert!(err.to_string().contains("block 16"), "{err}");
    }

    #[test]
    fn pinning_prefers_our_own_shard() {
        let us = PeerId::random();
        let r = PeerId::random();
        let u = PeerId::random();
        let none = std::collections::HashSet::new();
        let skip: std::collections::HashSet<PeerId> = [u].into_iter().collect();
        let pin = |chain: &[BlockServerEntry], unreached, failed| {
            let path = build_pinned_path_ranked(
                chain,
                32,
                failed,
                unreached,
                Some((&us, LocalRoute::Prefer)),
            )
            .unwrap();
            assert_contiguous(&path, 32);
            path.iter()
                .map(|e| (e.peer_id, e.start_block))
                .collect::<Vec<_>>()
        };

        // Same span: ours wins whatever order the chain is in.
        let chain = vec![server(r, 0, 32), server(us, 0, 32)];
        assert_eq!(pin(&chain, &none, &none), [(us, 0)]);
        let chain = vec![server(us, 0, 32), server(r, 0, 32)];
        assert_eq!(pin(&chain, &none, &none), [(us, 0)]);

        // A shorter local hop beats one longer remote hop.
        let chain = vec![server(r, 0, 32), server(us, 0, 16), server(r, 16, 32)];
        assert_eq!(pin(&chain, &none, &none), [(us, 0), (r, 16)]);

        // A local range mid-model is reached even off the longest-span walk.
        let chain = vec![
            server(r, 0, 8),
            server(r, 0, 16),
            server(us, 8, 24),
            server(r, 16, 32),
            server(r, 24, 32),
        ];
        assert_eq!(pin(&chain, &none, &none), [(r, 0), (us, 8), (r, 24)]);

        // Reachability still comes first: no local hop is worth an unreached one.
        let chain = vec![server(us, 0, 16), server(u, 16, 32), server(r, 0, 32)];
        assert_eq!(pin(&chain, &skip, &none), [(r, 0)]);

        // A failed local shard is excluded like any other peer.
        let chain = vec![server(us, 0, 32), server(r, 0, 32)];
        let failed: std::collections::HashSet<PeerId> = [us].into_iter().collect();
        assert_eq!(pin(&chain, &none, &failed), [(r, 0)]);
    }

    #[test]
    fn local_route_never_neutral_and_only() {
        let us = PeerId::random();
        let r = PeerId::random();
        let none = std::collections::HashSet::new();
        let pin = |chain: &[BlockServerEntry], mode| {
            build_pinned_path_ranked(chain, 32, &none, &none, Some((&us, mode))).map(|p| {
                p.iter()
                    .map(|e| (e.peer_id, e.start_block))
                    .collect::<Vec<_>>()
            })
        };
        // Prefer takes ours at the cost of a hop; the others take the one-hop path.
        let chain = vec![server(r, 0, 32), server(us, 0, 16), server(r, 16, 32)];

        assert_eq!(pin(&chain, LocalRoute::Prefer).unwrap(), [(us, 0), (r, 16)]);
        assert_eq!(pin(&chain, LocalRoute::Neutral).unwrap(), [(r, 0)]);
        assert_eq!(pin(&chain, LocalRoute::Never).unwrap(), [(r, 0)]);

        // Neutral leaves ours in play where it is the shorter path.
        let chain = vec![server(us, 0, 32), server(r, 0, 16), server(r, 16, 32)];
        assert_eq!(pin(&chain, LocalRoute::Neutral).unwrap(), [(us, 0)]);
        assert_eq!(pin(&chain, LocalRoute::Never).unwrap(), [(r, 0), (r, 16)]);
        assert_eq!(pin(&chain, LocalRoute::Only).unwrap(), [(us, 0)]);

        // Never names the setting when only our shard closes the gap.
        let chain = vec![server(us, 0, 16), server(r, 16, 32)];
        let err = pin(&chain, LocalRoute::Never).unwrap_err().to_string();
        assert!(err.contains("block 0") && err.contains("'never'"), "{err}");
        let err = pin(&[server(r, 16, 32)], LocalRoute::Never)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("'never'"), "{err}");

        // Only fails unless our own entries cover the whole model.
        let err = pin(&chain, LocalRoute::Only).unwrap_err().to_string();
        assert!(err.contains("block 16") && err.contains("'only'"), "{err}");
        assert!(err.starts_with("This node does not serve"), "{err}");
        let chain = vec![server(us, 0, 16), server(us, 16, 32), server(r, 0, 32)];
        assert_eq!(pin(&chain, LocalRoute::Only).unwrap(), [(us, 0), (us, 16)]);

        // Under `only` our own shard is the sole server, so a hop of ours
        // that failed is retried as the last resort (#393), not an error.
        let failed: std::collections::HashSet<PeerId> = [us].into_iter().collect();
        let path =
            build_pinned_path_ranked(&chain, 32, &failed, &none, Some((&us, LocalRoute::Only)))
                .unwrap();
        assert!(path.iter().all(|e| e.peer_id == us), "{path:?}");
    }

    /// #393: a peer that failed this run is avoided while another path
    /// exists, and retried when it is the only server for its blocks —
    /// the Mac's own shard, slow on its first hop, used to end the chat.
    #[test]
    fn a_failed_sole_server_is_a_last_resort() {
        let (us, a, b, c) = (
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
        );
        let none = std::collections::HashSet::new();
        let ids = |path: &[BlockServerEntry]| path.iter().map(|e| e.peer_id).collect::<Vec<_>>();
        let set = |ps: &[PeerId]| ps.iter().copied().collect::<std::collections::HashSet<_>>();
        let pin = |chain: &[BlockServerEntry], failed: &[PeerId], local| {
            ids(&build_pinned_path_ranked(chain, 32, &set(failed), &none, local).unwrap())
        };

        // The incident: our shard alone serves 0–16 and its hop failed.
        let chain = vec![server(us, 0, 16), server(b, 16, 32)];
        for mode in [LocalRoute::Prefer, LocalRoute::Neutral] {
            assert_eq!(pin(&chain, &[us], Some((&us, mode))), [us, b], "{mode:?}");
        }
        // A failed remote sole server too, and both at once.
        assert_eq!(pin(&chain, &[b], None), [us, b]);
        assert_eq!(pin(&chain, &[us, b], None), [us, b]);

        // With an alternative, the failed peer is still avoided — even one
        // we have not reached beats one that failed.
        let chain = vec![server(a, 0, 16), server(c, 0, 16), server(b, 16, 32)];
        let path = build_pinned_path_ranked(&chain, 32, &set(&[a]), &set(&[c]), None).unwrap();
        assert_eq!(ids(&path), [c, b]);

        // The last resort uses as few failed peers as it can, then as few
        // hops: [c] beats [a, b] when all three failed, and ties with it
        // (one failed peer each) when only `a` and `c` did.
        let chain = vec![server(a, 0, 16), server(b, 16, 32), server(c, 0, 32)];
        assert_eq!(pin(&chain, &[a, b, c], None), [c]);
        assert_eq!(pin(&chain, &[a, c], None), [c]);

        // The dispatcher takes the path it is handed: star asks
        // `hop_candidates` for each position, and a failed peer the path
        // relies on must still be offered, or the retry never happens.
        let chain = vec![server(us, 0, 16), server(b, 16, 32)];
        let failed = set(&[us]);
        let path =
            build_pinned_path_ranked(&chain, 32, &failed, &none, Some((&us, LocalRoute::Prefer)))
                .unwrap();
        let at_0 = hop_candidates(&path, 0, &failed, &none, Some(&us));
        assert_eq!(ids(&at_0.into_iter().cloned().collect::<Vec<_>>()), [us]);

        // `never` still never uses our shard, failed or not.
        let chain = vec![server(us, 0, 16), server(b, 16, 32)];
        let err = build_pinned_path_ranked(
            &chain,
            32,
            &set(&[us]),
            &none,
            Some((&us, LocalRoute::Never)),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("No server covers block 0"), "{err}");
        assert!(err.contains("shard.local_route is 'never'"), "{err}");
    }

    /// A cached turn whose path breaks `never`/`only` falls back to a MISS
    /// with the reason; `neutral` and `prefer` keep the cached session.
    #[test]
    fn a_cached_turn_falls_back_when_its_path_breaks_local_route() {
        use crate::routing::conversation_cache::{CacheState, ConversationCache, TurnLedger};
        use crate::routing::HopKv;
        let us = PeerId::random();
        let r = PeerId::random();
        let fed: Vec<u32> = (0..100).collect();
        let mut tokens = fed.clone();
        tokens.push(7);
        // A cached conversation over `path`, begun as a fresh turn.
        fn turn_over<'a>(
            cache: &'a ConversationCache,
            path: &[BlockServerEntry],
            fed: &[u32],
            tokens: &[u32],
        ) -> CacheTurn<'a> {
            let mut l = TurnLedger::fresh(5, path);
            let r: Vec<HopKv> = path
                .iter()
                .map(|e| HopKv {
                    peer_id: e.peer_id,
                    start_block: e.start_block,
                    kv: Some(kwaai_inference::kv::KvState {
                        len: 100,
                        digest: [1; 32],
                        expires_in_s: 600,
                    }),
                })
                .collect();
            l.record(0, fed, &r, std::time::Instant::now(), false);
            let (ticket, _) = cache.take("c");
            cache.put("c", ticket, l.into_entry("m", RouteMode::Star).unwrap());
            CacheTurn::begin(Some(("c", cache)), "m", RouteMode::Star, tokens)
        }
        let mixed = vec![server(us, 0, 16), server(r, 16, 32)];
        let remote = vec![server(r, 0, 32)];

        for (path, mode, drops) in [
            (&mixed, LocalRoute::Never, true),
            (&mixed, LocalRoute::Only, true),
            (&remote, LocalRoute::Only, true),
            (&remote, LocalRoute::Never, false),
            (&mixed, LocalRoute::Neutral, false),
            (&mixed, LocalRoute::Prefer, false),
        ] {
            let cache = ConversationCache::default();
            let mut turn = turn_over(&cache, path, &fed, &tokens);
            assert!(turn.resume.is_some(), "{mode:?}: the turn starts as a hit");
            let why = turn.enforce_local_route(&us, mode, tokens.len());
            assert_eq!(why.is_some(), drops, "{mode:?} {why:?}");
            assert_eq!(turn.resume.is_some(), !drops, "{mode:?}");
            let rep = turn.report().unwrap();
            if drops {
                assert_eq!(
                    (rep.state, rep.reused_tokens, rep.prefill_tokens),
                    (CacheState::Miss, 0, tokens.len() as u32),
                    "{mode:?}"
                );
                assert_eq!(rep.miss_reason, why, "{mode:?}");
            } else {
                assert_eq!(
                    (rep.state, rep.reused_tokens),
                    (CacheState::Hit, 100),
                    "{mode:?}"
                );
            }
        }
    }

    #[test]
    fn a_cached_path_is_dropped_only_when_it_breaks_never_or_only() {
        let us = PeerId::random();
        let r = PeerId::random();
        let mixed = vec![server(us, 0, 16), server(r, 16, 32)];
        let local = vec![server(us, 0, 32)];
        let remote = vec![server(r, 0, 32)];
        let v = |p: &[BlockServerEntry], m| local_route_violation(p, &us, m).is_some();

        for m in [LocalRoute::Neutral, LocalRoute::Prefer] {
            assert!(!v(&mixed, m) && !v(&local, m) && !v(&remote, m), "{m:?}");
        }
        assert!(v(&mixed, LocalRoute::Never) && v(&local, LocalRoute::Never));
        assert!(!v(&remote, LocalRoute::Never));
        assert!(v(&mixed, LocalRoute::Only) && v(&remote, LocalRoute::Only));
        assert!(!v(&local, LocalRoute::Only));
    }

    /// A pinned hop as (peer, start block).
    type Hop = (PeerId, usize);

    /// Runs [`pin_then_dial`] against a fake dialer; returns the path and
    /// every batch it was asked to dial.
    fn pin_dialing(
        chain: &[BlockServerEntry],
        us: PeerId,
        mode: LocalRoute,
        down: &[PeerId],
    ) -> (Result<Vec<Hop>>, Vec<Vec<PeerId>>) {
        let none = std::collections::HashSet::new();
        pin_dialing_from(chain, us, mode, down, &none, none.clone())
    }

    /// [`pin_dialing`] with `failed_peers` and a starting `unreached`.
    fn pin_dialing_from(
        chain: &[BlockServerEntry],
        us: PeerId,
        mode: LocalRoute,
        down: &[PeerId],
        failed_peers: &std::collections::HashSet<PeerId>,
        mut unreached: std::collections::HashSet<PeerId>,
    ) -> (Result<Vec<Hop>>, Vec<Vec<PeerId>>) {
        struct Fake<'a> {
            down: &'a [PeerId],
            batches: Vec<Vec<PeerId>>,
        }
        impl Dial for Fake<'_> {
            async fn dial(&mut self, fresh: Vec<BlockServerEntry>) -> Vec<PeerId> {
                let ids: Vec<PeerId> = fresh.iter().map(|e| e.peer_id).collect();
                self.batches.push(ids.clone());
                ids.into_iter().filter(|p| self.down.contains(p)).collect()
            }
        }
        let mut fake = Fake {
            down,
            batches: Vec::new(),
        };
        let path = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(pin_then_dial(
                chain,
                32,
                failed_peers,
                &mut unreached,
                (&us, mode),
                &mut fake,
            ));
        let path = path.map(|p| p.iter().map(|e| (e.peer_id, e.start_block)).collect());
        (path, fake.batches)
    }

    #[test]
    fn a_path_of_our_own_dials_nobody() {
        let us = PeerId::random();
        let chain = vec![server(us, 0, 32), server(PeerId::random(), 0, 16)];
        for mode in [LocalRoute::Prefer, LocalRoute::Only] {
            let (path, batches) = pin_dialing(&chain, us, mode, &[]);
            assert_eq!(path.unwrap(), [(us, 0)], "{mode:?}");
            assert!(batches.is_empty(), "{mode:?} dialed {batches:?}");
        }
    }

    #[test]
    fn only_the_pinned_path_is_dialed_and_a_failure_repins() {
        let (us, c) = (PeerId::random(), PeerId::random());
        // `a` and `b` tie, and the tie goes to the lower peer id.
        let (a, b) = {
            let (x, y) = (PeerId::random(), PeerId::random());
            if x.to_bytes() < y.to_bytes() {
                (x, y)
            } else {
                (y, x)
            }
        };
        // Ours then `a` is pinned; `b` and `c` are never dialed.
        let chain = vec![
            server(us, 0, 16),
            server(a, 16, 32),
            server(b, 16, 32),
            server(c, 0, 32),
        ];
        let (path, batches) = pin_dialing(&chain, us, LocalRoute::Prefer, &[]);
        assert_eq!(path.unwrap(), [(us, 0), (a, 16)]);
        assert_eq!(batches, [vec![a]]);

        // `a` is down: the path is pinned again around it and `b` dialed.
        let (path, batches) = pin_dialing(&chain, us, LocalRoute::Prefer, &[a]);
        assert_eq!(path.unwrap(), [(us, 0), (b, 16)]);
        assert_eq!(batches, [vec![a], vec![b]]);

        // Every alternative down: the last resort is kept, each dialed once.
        let chain = vec![server(us, 0, 16), server(a, 16, 32)];
        let (path, batches) = pin_dialing(&chain, us, LocalRoute::Prefer, &[a]);
        assert_eq!(path.unwrap(), [(us, 0), (a, 16)]);
        assert_eq!(batches, [vec![a]]);
    }

    #[test]
    fn a_hop_the_repin_drops_is_never_dialed() {
        let (us, a, b, c) = (
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
            PeerId::random(),
        );
        // `c` alone is fewer hops but was unreached before, so `a`+`b` is
        // pinned. `a` is down; the re-pin takes `c`, which leaves `b` out.
        let chain = vec![server(a, 0, 16), server(b, 16, 32), server(c, 0, 32)];
        let none = std::collections::HashSet::new();
        let (path, batches) = pin_dialing_from(
            &chain,
            us,
            LocalRoute::Neutral,
            &[a],
            &none,
            [c].into_iter().collect(),
        );
        assert_eq!(path.unwrap(), [(c, 0)]);
        assert_eq!(batches, [vec![a], vec![c]]);
    }

    #[test]
    fn a_failed_own_shard_is_routed_around_under_prefer() {
        let (us, a) = (PeerId::random(), PeerId::random());
        // Our shard covers everything and `prefer` would pick it, but its hop
        // failed earlier in the run: the path goes to `a`, which is dialed.
        let chain = vec![server(us, 0, 32), server(a, 0, 32)];
        let failed: std::collections::HashSet<PeerId> = [us].into_iter().collect();
        let (path, batches) = pin_dialing_from(
            &chain,
            us,
            LocalRoute::Prefer,
            &[],
            &failed,
            std::collections::HashSet::new(),
        );
        assert_eq!(path.unwrap(), [(a, 0)]);
        assert_eq!(batches, [vec![a]]);

        // With `a` down too, the dead `a` is the last resort; ours stays out.
        let (path, batches) = pin_dialing_from(
            &chain,
            us,
            LocalRoute::Prefer,
            &[a],
            &failed,
            std::collections::HashSet::new(),
        );
        assert_eq!(path.unwrap(), [(a, 0)]);
        assert_eq!(batches, [vec![a]]);
    }

    #[test]
    fn a_peer_that_answers_loses_its_unreached_penalty() {
        struct AllUp;
        impl Dial for AllUp {
            async fn dial(&mut self, _: Vec<BlockServerEntry>) -> Vec<PeerId> {
                Vec::new()
            }
        }
        let (us, a) = (PeerId::random(), PeerId::random());
        let chain = vec![server(us, 0, 16), server(a, 16, 32)];
        // An earlier pin found `a` down; it is the only way on, and answers.
        let mut unreached: std::collections::HashSet<PeerId> = [a].into_iter().collect();
        let none = std::collections::HashSet::new();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(pin_then_dial(
                &chain,
                32,
                &none,
                &mut unreached,
                (&us, LocalRoute::Prefer),
                &mut AllUp,
            ))
            .unwrap();
        assert!(unreached.is_empty(), "{unreached:?}");
    }

    #[test]
    fn pinning_is_independent_of_chain_order() {
        let peers: Vec<PeerId> = (0..4).map(|_| PeerId::random()).collect();
        let mut chain = vec![
            server(peers[0], 0, 16),
            server(peers[1], 0, 16),
            server(peers[2], 16, 32),
            server(peers[3], 16, 32),
            server(peers[1], 0, 32),
            server(peers[0], 0, 32),
        ];
        let none = std::collections::HashSet::new();
        let ids = |c: &[BlockServerEntry]| {
            build_pinned_path_ranked(c, 32, &none, &none, None)
                .unwrap()
                .iter()
                .map(|e| e.peer_id)
                .collect::<Vec<_>>()
        };
        let first = ids(&chain);
        assert_eq!(first.len(), 1, "fewest hops: {first:?}");
        for _ in 0..chain.len() {
            chain.rotate_left(1);
            assert_eq!(ids(&chain), first);
        }
        chain.reverse();
        assert_eq!(ids(&chain), first);
    }

    #[test]
    fn hop_candidates_follow_the_plan_and_rank_fallbacks() {
        let a = PeerId::random();
        let b = PeerId::random();
        let u = PeerId::random();
        let none = std::collections::HashSet::new();
        let skip: std::collections::HashSet<PeerId> = [u].into_iter().collect();
        let ids = |c: Vec<&BlockServerEntry>| c.iter().map(|e| e.peer_id).collect::<Vec<_>>();

        // A pinned path yields exactly its planned entry at each hop.
        let path = vec![server(a, 0, 16), server(b, 16, 32)];
        assert_eq!(ids(hop_candidates(&path, 0, &none, &none, None)), [a]);
        assert_eq!(ids(hop_candidates(&path, 16, &none, &none, None)), [b]);

        // In a wider chain the reached peer is tried before the unreached
        // one even though the latter spans more, and an entry that started
        // before the hop is never offered.
        let chain = vec![server(u, 0, 32), server(a, 0, 16), server(b, 16, 32)];
        assert_eq!(ids(hop_candidates(&chain, 0, &none, &skip, None)), [a, u]);
        assert_eq!(ids(hop_candidates(&chain, 16, &none, &skip, None)), [b]);

        // Nothing known about reachability: span decides, as before.
        assert_eq!(ids(hop_candidates(&chain, 0, &none, &none, None)), [u, a]);

        // A failed peer is skipped while another serves the position, and
        // offered when it is the only one left (#393).
        let failed: std::collections::HashSet<PeerId> = [u].into_iter().collect();
        assert_eq!(ids(hop_candidates(&chain, 0, &failed, &none, None)), [a]);
        assert_eq!(
            ids(hop_candidates(
                &path,
                16,
                &[b].into_iter().collect(),
                &none,
                None
            )),
            [b]
        );
    }

    #[test]
    fn test_version_meets_minimum() {
        assert!(!version_meets_minimum("kwaai-0.3.14"));
        assert!(!version_meets_minimum("kwaai-0.2.99"));
        assert!(!version_meets_minimum("kwaai-0.3.0"));
        assert!(!version_meets_minimum("")); // missing → exclude
        assert!(!version_meets_minimum("unknown"));
        assert!(version_meets_minimum("kwaai-0.3.15"));
        assert!(version_meets_minimum("kwaai-0.3.16"));
        assert!(version_meets_minimum("kwaai-0.4.0"));
        assert!(version_meets_minimum("kwaai-1.0.0"));
    }

    #[test]
    fn test_snap_to_valid_blocks() {
        assert_eq!(snap_to_valid_blocks(1), 4);
        assert_eq!(snap_to_valid_blocks(4), 4);
        assert_eq!(snap_to_valid_blocks(5), 4);
        assert_eq!(snap_to_valid_blocks(6), 4);
        assert_eq!(snap_to_valid_blocks(7), 8);
        assert_eq!(snap_to_valid_blocks(8), 8);
        assert_eq!(snap_to_valid_blocks(12), 8);
        assert_eq!(snap_to_valid_blocks(13), 16);
        assert_eq!(snap_to_valid_blocks(16), 16);
        assert_eq!(snap_to_valid_blocks(20), 16);
        assert_eq!(snap_to_valid_blocks(21), 24);
        assert_eq!(snap_to_valid_blocks(24), 24);
        assert_eq!(snap_to_valid_blocks(28), 24);
        assert_eq!(snap_to_valid_blocks(29), 32);
        assert_eq!(snap_to_valid_blocks(32), 32);
        assert_eq!(snap_to_valid_blocks(36), 32);
        assert_eq!(snap_to_valid_blocks(37), 40);
        assert_eq!(snap_to_valid_blocks(40), 40);
        assert_eq!(snap_to_valid_blocks(64), 40);
    }

    // ── The consumer's half of the announcement decode ──────────────────────

    /// Helper: a signed envelope for `key` naming `addrs`, exactly as the
    /// publisher emits one.
    fn signed_envelope(key: &libp2p::identity::Keypair, addrs: &[&str]) -> Vec<u8> {
        let addrs = addrs
            .iter()
            .map(|a| a.parse().expect("a valid addr"))
            .collect();
        libp2p::core::PeerRecord::new_interop(key, addrs)
            .expect("signs")
            .into_signed_envelope()
            .into_protobuf_encoding()
    }

    /// Helper: one entry wrapped in the `Ext(80, [expiry, created, [[subkey,
    /// value, expiry]]])` shape a FoundDictionary response carries.
    fn dictionary_bytes(subkey_peer_b58: &str, value: &[u8]) -> Vec<u8> {
        dictionary_bytes_expiring(subkey_peer_b58, value, 0.0)
    }

    fn dictionary_bytes_expiring(subkey_peer_b58: &str, value: &[u8], expiry: f64) -> Vec<u8> {
        let subkey = rmp_serde::to_vec(&subkey_peer_b58).expect("msgpack subkey");
        let entry = rmpv::Value::Array(vec![
            rmpv::Value::Binary(subkey),
            rmpv::Value::Binary(value.to_vec()),
            rmpv::Value::from(expiry),
        ]);
        let inner = rmpv::Value::Array(vec![
            rmpv::Value::from(0.0),
            rmpv::Value::from(0.0),
            rmpv::Value::Array(vec![entry]),
        ]);
        let mut inner_bytes = Vec::new();
        rmpv::encode::write_value(&mut inner_bytes, &inner).expect("encodes");
        let mut out = Vec::new();
        rmpv::encode::write_value(&mut out, &rmpv::Value::Ext(80, inner_bytes)).expect("encodes");
        out
    }

    /// The dictionary path keys an entry by its *subkey* but verified the
    /// signature against the value's `peer_id`, and one writer controls both.
    /// A value naming a different peer must be dropped, or the entry would
    /// carry the victim's peer id beside a stranger's addresses.
    #[test]
    fn decode_server_info_dictionary_drops_a_value_naming_another_peer() {
        let victim = PeerId::random();
        let attacker = libp2p::identity::Keypair::generate_ed25519();
        let mut forged = DHTServerInfo::new(
            0,
            32,
            "test-node",
            true,
            10.0,
            Vec::new(),
            None,
            attacker.public().to_peer_id().to_base58(),
        );
        forged.state = 2;
        forged.signed_addrs = signed_envelope(&attacker, &["/ip4/198.51.100.9/tcp/4001"]);

        let mut out = HashMap::new();
        decode_server_info_dictionary(
            &dictionary_bytes(&victim.to_base58(), &forged.to_msgpack().expect("encodes")),
            &mut out,
        );
        assert!(
            out.is_empty(),
            "an entry whose value names a peer other than its subkey must not be used"
        );
    }

    /// The same shape, honestly published, still decodes — so the check above
    /// rejects the contradiction rather than the dictionary path itself.
    #[test]
    fn decode_server_info_dictionary_keeps_a_value_matching_its_subkey() {
        let key = libp2p::identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let mut honest = DHTServerInfo::new(
            0,
            32,
            "test-node",
            true,
            10.0,
            Vec::new(),
            None,
            peer.to_base58(),
        );
        honest.state = 2;
        honest.signed_addrs = signed_envelope(&key, &["/ip4/203.0.113.7/tcp/4001"]);

        let mut out = HashMap::new();
        decode_server_info_dictionary(
            &dictionary_bytes(&peer.to_base58(), &honest.to_msgpack().expect("encodes")),
            &mut out,
        );
        let entry = &out.get(&peer.to_base58()).expect("the entry decodes").entry;
        assert_eq!(
            entry.dial_addrs,
            vec!["/ip4/203.0.113.7/tcp/4001".parse::<Multiaddr>().unwrap()]
        );
    }

    fn entry_with(peer_id: PeerId, addrs: &[&str]) -> BlockServerEntry {
        BlockServerEntry {
            peer_id,
            start_block: 0,
            end_block: 8,
            public_name: "test-node".into(),
            throughput: 0.0,
            trust_score: None,
            lease_v1: false,
            dial_addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    /// A saved circuit carries its peers' addresses through the file, so
    /// loading one does not fall back to a bare-PeerId dial.
    #[test]
    fn serializable_entry_round_trips_dial_addrs() {
        let peer = PeerId::random();
        let circuit = "/ip4/198.51.100.1/tcp/4001/p2p/12D3KooWF7ckKo2HQojbtueQNuLYRT2XC2yzbvBbh4NK2rbi2Azg/p2p-circuit";
        let saved = SerializableEntry::from_entry(&entry_with(peer, &[circuit]));
        let json = serde_json::to_string(&saved).expect("serialises");
        let loaded: SerializableEntry = serde_json::from_str(&json).expect("parses");
        let entry = loaded.to_entry().expect("a valid entry");
        assert_eq!(entry.peer_id, peer);
        assert_eq!(
            entry.dial_addrs,
            vec![circuit.parse::<Multiaddr>().unwrap()]
        );
    }

    /// A file written before the field existed still loads, with no addresses.
    #[test]
    fn serializable_entry_loads_a_file_without_dial_addrs() {
        let peer = PeerId::random();
        let json = format!(
            r#"{{"peer_id_b58":"{}","start_block":0,"end_block":8,"public_name":"old"}}"#,
            peer.to_base58()
        );
        let loaded: SerializableEntry = serde_json::from_str(&json).expect("parses");
        let entry = loaded.to_entry().expect("a valid entry");
        assert_eq!(entry.peer_id, peer);
        assert!(entry.dial_addrs.is_empty());
    }

    /// The DHT fills only the entries that arrived empty; a peer the read
    /// did not find keeps its empty list rather than blocking the circuit.
    #[test]
    fn fill_missing_addrs_touches_only_the_empty_entries() {
        let (a, b, c) = (PeerId::random(), PeerId::random(), PeerId::random());
        let mut entries = vec![
            entry_with(a, &["/ip4/198.51.100.1/tcp/4001"]),
            entry_with(b, &[]),
            entry_with(c, &[]),
        ];
        let live = vec![
            entry_with(a, &["/ip4/198.51.100.9/tcp/4001"]),
            entry_with(b, &["/ip4/198.51.100.2/tcp/4001"]),
        ];
        fill_missing_addrs(&mut entries, &live);
        assert_eq!(
            entries[0].dial_addrs,
            vec!["/ip4/198.51.100.1/tcp/4001".parse::<Multiaddr>().unwrap()]
        );
        assert_eq!(
            entries[1].dial_addrs,
            vec!["/ip4/198.51.100.2/tcp/4001".parse::<Multiaddr>().unwrap()]
        );
        assert!(entries[2].dial_addrs.is_empty());
    }

    /// Every bootstrap and block key hands back its own copy of a peer's
    /// record. After the peer moves relay, the copy that names the old one is
    /// still around; the later announcement must win, whichever is read
    /// first — and a copy with no addresses never displaces one with.
    #[test]
    fn discovery_prefers_the_fresher_record_with_addresses() {
        let key = libp2p::identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let record = |addr: Option<&str>| {
            let mut info = DHTServerInfo::new(
                0,
                32,
                "test-node",
                true,
                10.0,
                Vec::new(),
                None,
                peer.to_base58(),
            );
            info.state = 2;
            if let Some(addr) = addr {
                info.signed_addrs = signed_envelope(&key, &[addr]);
            }
            info.to_msgpack().expect("encodes")
        };
        let old_relay = "/ip4/198.51.100.1/tcp/4001/p2p/12D3KooWF7ckKo2HQojbtueQNuLYRT2XC2yzbvBbh4NK2rbi2Azg/p2p-circuit";
        let new_relay = "/ip4/198.51.100.2/tcp/4001/p2p/12D3KooWF7ckKo2HQojbtueQNuLYRT2XC2yzbvBbh4NK2rbi2Azg/p2p-circuit";
        let addrs_of = |out: &HashMap<String, Discovered>| {
            out.get(&peer.to_base58())
                .expect("decodes")
                .entry
                .dial_addrs
                .clone()
        };

        // Stale copy read first, fresher copy second: the fresher wins.
        let mut out = HashMap::new();
        decode_server_info_dictionary(
            &dictionary_bytes_expiring(&peer.to_base58(), &record(Some(old_relay)), 100.0),
            &mut out,
        );
        decode_server_info_dictionary(
            &dictionary_bytes_expiring(&peer.to_base58(), &record(Some(new_relay)), 200.0),
            &mut out,
        );
        assert_eq!(
            addrs_of(&out),
            vec![new_relay.parse::<Multiaddr>().unwrap()]
        );

        // Same two, read the other way round: still the fresher.
        let mut out = HashMap::new();
        decode_server_info_dictionary(
            &dictionary_bytes_expiring(&peer.to_base58(), &record(Some(new_relay)), 200.0),
            &mut out,
        );
        decode_server_info_dictionary(
            &dictionary_bytes_expiring(&peer.to_base58(), &record(Some(old_relay)), 100.0),
            &mut out,
        );
        assert_eq!(
            addrs_of(&out),
            vec![new_relay.parse::<Multiaddr>().unwrap()]
        );

        // A fresher copy with no addresses does not displace one that has them.
        decode_server_info_dictionary(
            &dictionary_bytes_expiring(&peer.to_base58(), &record(None), 300.0),
            &mut out,
        );
        assert_eq!(
            addrs_of(&out),
            vec![new_relay.parse::<Multiaddr>().unwrap()]
        );
    }

    // ── Progress telemetry ────────────────────────────────────────────────

    fn progress(phase: ProgressPhase) -> InferenceProgress {
        InferenceProgress::new(std::time::Instant::now(), phase)
    }

    #[test]
    fn a_retry_re_prefills_everything_in_a_new_session() {
        let mut cur = PrefillCursor::new(vec![1, 2, 3], 42, 2);
        assert!(!cur.advance(2));
        assert!(cur.advance(1));
        cur.push(7);
        assert!(!cur.prefilling());
        assert!(cur.advance(1));
        cur.push(8);
        cur.restart(&[7, 8]).unwrap();
        assert!(cur.prefilling());
        assert_ne!(cur.session_id, 42);
        assert_eq!((cur.seq_pos, cur.step()), (0, vec![1, 2]));
        assert!(!cur.advance(2));
        assert_eq!((cur.seq_pos, cur.step()), (2, vec![3, 7]));
        assert!(!cur.advance(2));
        assert_eq!((cur.seq_pos, cur.step()), (4, vec![8]));
        assert!(cur.advance(1), "the in-flight token is re-sent once");
    }

    /// The `--stats` table is fed by this sink, so a HopOk must still produce
    /// exactly the tuple the pre-sink code pushed. This is the regression
    /// guard for the CLI output.
    #[test]
    fn hop_timing_sink_rebuilds_the_cli_tuple() {
        let sink = HopTimingSink::new();
        sink.emit(
            progress(ProgressPhase::HopOk)
                .blocks(4, 8)
                .ms(184.0)
                .msg("ignored"),
        );
        // peer_name comes from `.peer()` in real use; set it directly here so
        // the test needs no PeerId fixture.
        let mut ev = progress(ProgressPhase::HopOk).blocks(8, 12).ms(210.5);
        ev.peer_name = Some("node-c".to_string());
        sink.emit(ev);

        let timings = sink.take();
        // The first event had no peer_name, so it is incomplete and skipped.
        assert_eq!(timings, vec![("node-c".to_string(), 8, 12, 210.5)]);
        // `take` drains: a second call sees an empty sink, which is what lets
        // the CLI reuse one sink per token.
        assert!(sink.take().is_empty());
    }

    /// Every emit site goes through `emit_progress`, so this is the gate that
    /// keeps `events: false` silent past the point the gRPC test can reach.
    #[test]
    fn emit_progress_without_a_sink_never_builds_the_event() {
        let built = std::cell::Cell::new(false);
        emit_progress(None, || {
            built.set(true);
            progress(ProgressPhase::HopStart)
        });
        assert!(!built.get());

        let sink = HopTimingSink::new();
        emit_progress(Some(&sink), || {
            built.set(true);
            progress(ProgressPhase::HopStart)
        });
        assert!(built.get(), "a present sink must build the event");
    }

    #[test]
    fn hop_timing_sink_ignores_non_hop_ok_phases() {
        let sink = HopTimingSink::new();
        for phase in [
            ProgressPhase::HopStart,
            ProgressPhase::HopFailed,
            ProgressPhase::ChainPinned,
            ProgressPhase::TokenSampled,
            ProgressPhase::Complete,
        ] {
            let mut ev = progress(phase).blocks(0, 4).ms(1.0);
            ev.peer_name = Some("node-a".to_string());
            sink.emit(ev);
        }
        assert!(sink.take().is_empty());
    }

    /// Telemetry must never backpressure the token path: a full channel drops
    /// the event and counts it rather than blocking the inference loop.
    #[tokio::test]
    async fn channel_progress_sink_drops_instead_of_blocking() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<ShardRunEvent>(1);
        let sink = ChannelProgressSink::new(tx);

        sink.emit(progress(ProgressPhase::HopStart));
        assert_eq!(sink.dropped(), 0, "first event fits in the channel");

        // Channel is now full; these have nowhere to go.
        sink.emit(progress(ProgressPhase::HopOk));
        sink.emit(progress(ProgressPhase::HopOk));
        assert_eq!(sink.dropped(), 2);
    }

    /// COMPLETE waits for room instead of being the event a full channel drops.
    #[tokio::test]
    async fn channel_progress_sink_awaits_the_terminal_event() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ShardRunEvent>(1);
        let sink = ChannelProgressSink::new(tx);
        sink.emit(progress(ProgressPhase::HopStart));
        sink.emit(progress(ProgressPhase::HopOk));

        let mut complete = progress(ProgressPhase::Complete);
        complete.dropped_events = Some(sink.dropped());
        let (_, first) = tokio::join!(sink.send_awaited(complete), rx.recv());
        assert!(
            matches!(first, Some(ShardRunEvent::Progress(e)) if e.phase == ProgressPhase::HopStart)
        );
        match rx.recv().await {
            Some(ShardRunEvent::Progress(e)) => {
                assert_eq!(e.phase, ProgressPhase::Complete);
                assert_eq!(e.dropped_events, Some(1));
            }
            _ => panic!("COMPLETE was not delivered"),
        }
    }

    /// PATH_REBUILD reads the failed position back out of the anyhow error,
    /// while every other caller still sees only the message.
    #[test]
    fn chain_position_error_survives_anyhow() {
        let e: anyhow::Error = ChainPositionError {
            block: 12,
            message: "All 2 candidate(s) for block 12 failed".to_string(),
        }
        .into();
        assert_eq!(format!("{e:#}"), "All 2 candidate(s) for block 12 failed");
        assert_eq!(
            e.downcast_ref::<ChainPositionError>().map(|c| c.block),
            Some(12)
        );
    }

    #[test]
    fn classify_hop_failure_maps_the_real_error_strings() {
        assert_eq!(
            classify_hop_failure("protocols not supported: /kwaai/inference/1.0.0"),
            HopFailureKind::NoHandler
        );
        assert_eq!(
            classify_hop_failure(
                "Protocol error: remote does not support protocol /kwaai/inference/1.0.0"
            ),
            HopFailureKind::NoHandler
        );
        assert_eq!(
            classify_hop_failure("hop timeout after 300s — peer unresponsive"),
            HopFailureKind::Timeout
        );
        for transient in ["stream reset", "early eof", "connection closed by peer"] {
            assert_eq!(
                classify_hop_failure(transient),
                HopFailureKind::Transient,
                "{transient} should stay eligible for retry"
            );
        }
        assert_eq!(
            classify_hop_failure("something else entirely"),
            HopFailureKind::Other
        );
    }

    /// A reply lost after the hop ran the step makes `call_block_forward`
    /// resend it, and the hop refuses the replay. That hop did nothing wrong,
    /// so it must not be blacklisted: it may be the only server for its range.
    #[test]
    fn a_refused_replay_does_not_blacklist_the_hop() {
        let msg = format!(
            "Remote inference error: Inference failed: step at position 5 {} (next is 6)",
            kwaai_inference::shard::STEP_ALREADY_IN_KV
        );
        assert_eq!(classify_hop_failure(&msg), HopFailureKind::Transient);
    }

    /// A timeout must classify as Timeout rather than Transient, even though
    /// the timeout text could otherwise be mistaken for a stream error. The
    /// distinction matters: transient failures keep a peer eligible, timeouts
    /// blacklist it.
    #[test]
    fn classify_hop_failure_prefers_timeout_over_transient() {
        let msg = "hop timeout after 300s — connection closed";
        assert_eq!(classify_hop_failure(msg), HopFailureKind::Timeout);
    }

    #[test]
    fn covered_block_count_counts_positions_not_range_widths() {
        let entry = |start: usize, end: usize| BlockServerEntry {
            peer_id: PeerId::random(),
            start_block: start,
            end_block: end,
            public_name: String::new(),
            throughput: 0.0,
            trust_score: None,
            lease_v1: false,
            dial_addrs: Vec::new(),
        };

        // Fully covered by two adjacent ranges.
        assert_eq!(covered_block_count(&[entry(0, 8), entry(8, 16)], 16), 16);
        // Overlapping ranges must not double-count: 0-8 twice is still 8.
        assert_eq!(covered_block_count(&[entry(0, 8), entry(0, 8)], 16), 8);
        // A gap in the middle is visible as a shortfall.
        assert_eq!(covered_block_count(&[entry(0, 4), entry(8, 16)], 16), 12);
        assert_eq!(covered_block_count(&[], 16), 0);
    }
}

/// The rebalance gate. Regression for two bugs: `auto_rebalance` in config
/// being ignored, and an operator's pinned range being movable.
#[cfg(test)]
mod rebalance_gate {
    use super::*;

    fn cfg_with(start_block: Option<u32>, auto: bool, rebalance: bool) -> KwaaiNetConfig {
        KwaaiNetConfig {
            start_block,
            start_block_auto: auto,
            auto_rebalance: rebalance,
            ..Default::default()
        }
    }

    #[test]
    fn config_auto_rebalance_is_honoured_without_the_flag() {
        let cfg = cfg_with(None, false, true);
        assert!(
            should_rebalance(false, &cfg),
            "`config set auto_rebalance true` must work on its own"
        );
    }

    #[test]
    fn config_false_stops_rebalancing_when_no_flag_is_passed() {
        let cfg = cfg_with(None, false, false);
        assert!(!should_rebalance(false, &cfg));
    }

    #[test]
    fn the_flag_still_works_when_config_says_nothing() {
        let cfg = cfg_with(None, false, false);
        assert!(should_rebalance(true, &cfg), "--auto-rebalance is explicit");
    }

    #[test]
    fn an_operator_pin_outranks_both() {
        let cfg = cfg_with(Some(8), false, true);
        assert!(
            !should_rebalance(true, &cfg),
            "a hand-pinned node must not be moved, even with --auto-rebalance"
        );
    }

    #[test]
    fn an_auto_assigned_node_may_still_rebalance() {
        let cfg = cfg_with(Some(8), true, true);
        assert!(
            should_rebalance(false, &cfg),
            "#124 records every assignment; treating that as a pin would \
             disable rebalancing fleet-wide after the first start"
        );
    }
}
