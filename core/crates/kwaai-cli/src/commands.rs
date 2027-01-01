//! The body of each command: read config, call the node or the network, and
//! print the result. Start-up (the `kwaainet` binary) parses the command line,
//! sets up logging, runs the daemon itself for `run-node`, and hands every
//! other command to [`run`].

use crate::config_ext::NodeConfigExt as _;
use std::future::Future;
use std::pin::Pin;

use anyhow::{Context as _, Result};

use crate::cli::{self, Command, MonitorAction, ServeArgs, ServiceAction, StartOverrides};
use crate::config::{self, KwaaiNetConfig};
use crate::daemon::{DaemonManager, ShardManager, StorageApiManager};
use crate::display::*;
#[cfg(feature = "llama-cpp")]
use crate::llama_local;
#[cfg(feature = "rag")]
use crate::rag_cmd;
#[cfg(feature = "storage")]
use crate::storage;
use crate::{
    api, calibration, hf, hive, identity, map, monitor, ollama, p2p_cmd, reputation_cmd, run_cmd,
    service, shard_cmd, supervisor, throughput, uninstall, updater, vpk,
};
use kwaai_inference::{EngineConfig, InferenceEngine, InferenceProvider, ModelFormat};

/// The future [`RunNode`] returns.
pub type NodeFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + 'a>>;

/// Runs the node in this process until it stops, as `start` without
/// `--daemon` does. Start-up passes it in: the code that runs the node lives
/// with start-up, and this crate does not depend on it.
pub type RunNode = for<'a> fn(&'a KwaaiNetConfig, &'a StartOverrides) -> NodeFuture<'a>;

/// Returns true when the configured model weights are already on disk.
/// Checks both HuggingFace snapshot cache and Ollama blob store.
/// Spawn the daemon. It supervises its own shard and storage children, so all
/// `start` does is record the flags, launch `run-node`, and tell the operator
/// what the daemon is about to do. `overrides` must already be applied to `cfg`.
async fn launch_daemon(
    cfg: &KwaaiNetConfig,
    overrides: &cli::StartOverrides,
    verb: &str,
) -> Result<()> {
    // Record the flags first: a relaunch that raced this write would start bare.
    DaemonManager::write_start_args(overrides);
    let child_pid = DaemonManager::spawn_daemon_child(&overrides.to_argv())?;
    println!();
    print_success(&format!("KwaaiNet daemon {verb} (PID {})", child_pid));

    let plan = crate::workers::plan(cfg, overrides);
    match &plan.shard {
        supervisor::Decision::Start => {
            print_success("Shard serving: the daemon starts and supervises it");
            print_info("Shard logs:   kwaainet logs --shard");
        }
        supervisor::Decision::Skip(why) => print_info(why),
    }
    match &plan.storage {
        supervisor::Decision::Start => {
            print_success("Storage serving: the daemon starts and supervises it");
            print_info("Storage logs: kwaainet logs --storage");
        }
        supervisor::Decision::Skip(why) => print_info(why),
    }

    print_info("Check status: kwaainet status");
    print_info("View logs:    kwaainet logs");
    print_info("Stop daemon:  kwaainet stop");
    print_separator();
    Ok(())
}

/// Restart the node through launchd or systemd if a service there owns it: a
/// daemon of our own would lose the instance lock to the service's node.
/// Returns false, having done nothing, if none does.
async fn restart_through_service(old_node: Option<u32>) -> Result<bool> {
    let svc = service::get_service_manager();
    if !service::owns_node(&*svc, old_node, || DaemonManager::new().home_in_use()) {
        return Ok(false);
    }
    let binary = std::env::current_exe().context("finding own executable")?;
    let pid = service::restart_node(&*svc, old_node, &binary)
        .await
        .context("restarting through the auto-start service")?;
    print_success(&format!(
        "Node restarted by its auto-start service (PID {pid})"
    ));
    print_separator();
    Ok(true)
}

/// Stop a plain daemon (not a service's): `Daemon.Shutdown` first, the same
/// clean stop SIGTERM gives and the only one Windows has, then today's
/// signal or kill if the node cannot be asked or does not go in time.
async fn stop_daemon(mgr: &DaemonManager) -> Result<()> {
    if mgr.running_pid().is_none() && mgr.home_in_use() {
        return stop_unrecorded_node(mgr).await;
    }
    if let Some(pid) = mgr.running_pid() {
        match crate::node_control::shutdown().await {
            Ok(()) => {
                if mgr.wait_for_exit(pid, crate::daemon::NODE_STOP_GRACE) {
                    return Ok(());
                }
                print_warning("The node did not stop in time after being asked to — stopping it");
            }
            // An older node, or one whose local server is not up: stop it
            // the way `stop` always has.
            Err(e) => tracing::debug!("Daemon.Shutdown unavailable ({e}); signalling"),
        }
    }
    mgr.stop_process()
}

/// A node holds this home but its PID file is gone, so there is no PID to
/// signal: `Daemon.Shutdown` is the only way to ask it, and the home's lock
/// is how to know it went.
async fn stop_unrecorded_node(mgr: &DaemonManager) -> Result<()> {
    crate::node_control::shutdown().await.map_err(|e| {
        anyhow::anyhow!(
            "A node is running in this home but its PID file is missing, \
             and it could not be asked to stop ({e})"
        )
    })?;
    if mgr.wait_for_home_release(crate::daemon::NODE_STOP_GRACE) {
        return Ok(());
    }
    anyhow::bail!(
        "The node was asked to stop but is still running after {:?}; \
         its PID file is missing, so stop it by hand",
        crate::daemon::NODE_STOP_GRACE
    )
}

/// Children a pre-supervision binary spawned detached, or that outlived a
/// SIGKILLed daemon before the parent watch noticed. Normally there are none.
/// Returns whether it stopped any.
fn stop_orphaned_children(daemon_just_stopped: bool) -> bool {
    // A child of a daemon that just died is on its way out by itself (it
    // watches its parent). Give it a moment before calling it an orphan —
    // on Windows `stop` is a hard kill, so this is the normal path there.
    let mut grace = if daemon_just_stopped { 0 } else { 20 };
    while grace < 20 && (ShardManager::new().is_running() || StorageApiManager::new().is_running())
    {
        std::thread::sleep(std::time::Duration::from_millis(250));
        grace += 1;
    }
    let mut stopped = false;
    let shard_mgr = ShardManager::new();
    if shard_mgr.is_running() {
        shard_mgr.stop_process();
        print_success("Orphaned shard server stopped");
        stopped = true;
    }
    let storage_mgr = StorageApiManager::new();
    if storage_mgr.is_running() {
        storage_mgr.stop_process();
        print_success("Orphaned storage API stopped");
        stopped = true;
    }
    stopped
}

/// Run one command to completion. `run_node` runs the node in the foreground.
pub async fn run(command: Command, run_node: RunNode) -> Result<()> {
    // Spawn a background update check that runs concurrently with the command.
    // Uses a 24-hour on-disk cache so it only hits the network once per day.
    // Skipped for `update` (redundant) and `run-node` (internal daemon process).
    let skip_update_hint = matches!(command, Command::Update(_) | Command::RunNode(_))
        || std::env::var_os("KWAAINET_NO_AUTO_UPDATE").is_some_and(|v| !v.is_empty());
    let update_task = (!skip_update_hint)
        .then(|| tokio::spawn(async { updater::UpdateChecker::new().check(false).await }));

    match command {
        // -------------------------------------------------------------------
        // Internal: run the native node (used in daemon mode). Start-up runs
        // `run-node` itself and does not pass it here; this arm only keeps the
        // match whole, and does the same thing through `run_node`.
        // -------------------------------------------------------------------
        Command::RunNode(args) => {
            let mut cfg = KwaaiNetConfig::load()?;
            args.overrides.apply_to(&mut cfg);
            run_node(&cfg, &args.overrides).await?;
        }

        // -------------------------------------------------------------------
        // start
        // -------------------------------------------------------------------
        Command::Start(args) => {
            // `config migrate` first, which also covers `restart`, the GUI and
            // auto-update, all of which come through here. Not under a running
            // node, which may be using the keys a step would move. A failed
            // migration does not stop the start: the node uses the old keys as
            // they are and logs the command to run.
            if !DaemonManager::new().is_running() {
                match kwaai_config::migrate::run(&config::config_file()) {
                    Ok(r) if !r.applied.is_empty() => print_info(&format!(
                        "Migrated config.yaml ({}); backup at {}",
                        r.applied.join(", "),
                        r.backup.as_deref().unwrap_or("-")
                    )),
                    Ok(_) => {}
                    Err(e) => print_warning(&format!(
                        "config migrate failed ({e:#}); the node will use config.yaml as it is"
                    )),
                }
            }
            let mut cfg = KwaaiNetConfig::load_or_create()?;

            // Track whether the user explicitly chose a model on the CLI.
            let explicit_model = args.overrides.model.is_some();

            // In memory only; the flags reach the daemon child as argv.
            args.overrides.apply_to(&mut cfg);

            // ── Read the network map and select the best locally-available model ──
            if !explicit_model {
                print_box_header("🗺  Reading Network Map");
                // Prefer asking Ollama itself over the manifest-directory scan:
                // a systemd-managed Ollama's model files are commonly unreadable
                // to this process, which would silently look like no models at
                // all. Only fall back to the filesystem scan if Ollama isn't
                // reachable (e.g. not started yet).
                let local_models = match ollama::readiness(cfg.ollama_port).await {
                    Ok(models) => models,
                    Err(_) => ollama::list_local_models(),
                };
                if local_models.is_empty() {
                    print_warning("No local Ollama models found — using configured model");
                } else {
                    println!("  Local models ({}):", local_models.len());
                    for m in &local_models {
                        println!("    • {}", m);
                    }
                    println!();

                    match map::fetch_map(&cfg.health_monitoring.api_endpoint).await {
                        Ok(map_state) => {
                            println!(
                                "  Network map ({} model(s)):",
                                map_state.model_reports.len()
                            );
                            for r in &map_state.model_reports {
                                let avail = local_models.iter().any(|l| map::match_score(l, r) > 0);
                                println!(
                                    "    {:42}  {:2} server(s)  {}",
                                    r.short_name,
                                    r.server_count(),
                                    if avail {
                                        "✓ have locally"
                                    } else {
                                        "✗ not installed"
                                    },
                                );
                            }
                            println!();

                            match map::pick_best_model(&local_models, &map_state, &cfg.model) {
                                Some(choice) => {
                                    // Only switch the model name when the current one is an
                                    // Ollama short ref (no '/').  If the user has a HuggingFace
                                    // repo path (contains '/') such as
                                    // `unsloth/Llama-3.1-8B-Instruct`, keep it — the Ollama map
                                    // selection must not clobber an explicit HF model.
                                    let is_hf_model = cfg.model.contains('/');
                                    if !is_hf_model && choice.ollama_ref != cfg.model {
                                        print_info(&format!(
                                            "Switching model  {}  →  {}",
                                            cfg.model, choice.ollama_ref
                                        ));
                                        cfg.model = choice.ollama_ref;
                                    } else {
                                        print_success(&format!("Confirmed model: {}", cfg.model));
                                    }
                                    if let Some(ref mn) = choice.map_name {
                                        println!(
                                            "    Map entry:  {}  ({} server(s))",
                                            mn, choice.server_count
                                        );
                                    }
                                    // Only adopt the map's DHT prefix and repository when the
                                    // map selection actually drove the model choice (Ollama ref).
                                    // For HF models the user configured explicitly, the fallback
                                    // derivation in node.rs is correct and we must not overwrite
                                    // it with metadata for a different (Ollama-matched) model.
                                    if !is_hf_model {
                                        if let Some(ref dp) = choice.dht_prefix {
                                            println!("    DHT prefix: {}", dp);
                                            cfg.model_dht_prefix = Some(dp.clone());
                                        }
                                        if let Some(ref repo) = choice.repository {
                                            cfg.model_repository = Some(repo.clone());
                                        }
                                    } else {
                                        // Clear any stale map-derived values from a previous model.
                                        cfg.model_dht_prefix = None;
                                        cfg.model_repository = None;
                                    }
                                    // Persist so the daemon child picks it up —
                                    // only these fields; `cfg` also carries the
                                    // ephemeral flags, which must not be saved.
                                    let mut persisted = cfg.reloaded();
                                    persisted.model = cfg.model.clone();
                                    persisted.model_dht_prefix = cfg.model_dht_prefix.clone();
                                    persisted.model_repository = cfg.model_repository.clone();
                                    let _ = persisted.save();
                                }
                                None => {
                                    print_info(&format!(
                                        "No local model matched the map — using: {}",
                                        cfg.model
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            print_warning(&format!(
                                "Could not reach network map ({e}) — using: {}",
                                cfg.model
                            ));
                        }
                    }
                }
                print_separator();
            }

            let mgr = DaemonManager::new();

            // The early, friendly refusal; `run_node`'s instance lock is the guarantee.
            if mgr.is_running() {
                print_warning("A KwaaiNet node is already running on this KWAAINET_HOME.");
                print_info("Stop the existing node with: kwaainet stop");
                std::process::exit(1);
            }

            print_box_header("🚀 Starting KwaaiNet Node");
            println!("  Model:   {}", cfg.model);
            println!("  Blocks:  {}", cfg.blocks);
            println!("  Port:    {}", cfg.port);
            println!("  Peers:   {}", cfg.initial_peers.len());
            if let Some(ref name) = cfg.public_name {
                println!("  Name:    {}", name);
            }
            print_separator();

            if args.daemon {
                launch_daemon(&cfg, &args.overrides, "started").await?;
            } else {
                // Foreground – run until Ctrl-C
                run_node(&cfg, &args.overrides).await?;
            }
        }

        // -------------------------------------------------------------------
        // stop
        // -------------------------------------------------------------------
        Command::Stop => {
            let mgr = DaemonManager::new();
            print_box_header("🛑 Stopping KwaaiNet Node");
            // The daemon stops its own children on the way down. Stopping
            // them first would only have the supervisor restart them.
            let svc = service::get_service_manager();
            let daemon = if service::owns_node(&*svc, mgr.running_pid(), || mgr.home_in_use()) {
                service::stop_node(&*svc)?;
                print_success("KwaaiNet and its auto-start service stopped");
                print_info("The service starts again at your next login.");
                print_info("Start it now: kwaainet service restart");
                Ok(())
            } else {
                let daemon = stop_daemon(&mgr).await;
                if daemon.is_ok() {
                    print_success("KwaaiNet daemon stopped");
                }
                daemon
            };
            DaemonManager::remove_start_args();
            // Orphans can outlive the daemon's PID file, so "no daemon" is
            // an error only when there was nothing else to stop either. While
            // a node still holds the home its children are its own, not
            // orphans: stopping them only has its supervisor restart them.
            if mgr.home_in_use() {
                daemon?;
            } else if !stop_orphaned_children(daemon.is_ok()) {
                daemon?;
            }
            print_separator();
        }

        // -------------------------------------------------------------------
        // restart
        // -------------------------------------------------------------------
        Command::Restart => {
            let mgr = DaemonManager::new();
            print_box_header("🔄 Restarting KwaaiNet Node");

            // The same instance: config.yaml plus the flags it was started with.
            // Read before stopping, so a broken file leaves the running node up.
            let overrides = DaemonManager::read_start_args();
            let mut cfg = KwaaiNetConfig::load_or_create()?;
            overrides.apply_to(&mut cfg);

            // Daemon first (it takes its children with it), then any orphans
            // an older binary left behind, so the new daemon's children do
            // not hit port-in-use guards.
            let old_node = mgr.running_pid();
            if restart_through_service(old_node).await? {
                return Ok(());
            }
            if old_node.is_some() {
                mgr.stop_process()?;
            }
            stop_orphaned_children(old_node.is_some());

            launch_daemon(&cfg, &overrides, "restarted").await?;
        }

        // -------------------------------------------------------------------
        // status
        // -------------------------------------------------------------------
        Command::Status(args) => {
            let mgr = DaemonManager::new();
            let status = mgr.get_status();
            let shard_mgr = ShardManager::new();
            let shard_running = shard_mgr.is_running();
            let shard_pid = shard_mgr.read_pid();
            // The node's own account of its workers; an older node, or one
            // whose local server is not up yet, leaves the PID-file view.
            let daemon = if status.running {
                Some(crate::node_control::status().await)
            } else {
                None
            };

            if args.json {
                #[derive(serde::Serialize)]
                struct StatusJson {
                    running: bool,
                    pid: Option<u32>,
                    uptime_secs: Option<u64>,
                    cpu_percent: Option<f32>,
                    memory_mb: Option<f64>,
                    shard_running: bool,
                    shard_pid: Option<u32>,
                    /// Absent when no node answers the `Daemon` service.
                    #[serde(skip_serializing_if = "Option::is_none")]
                    workers: Option<Vec<crate::node_control::WorkerJson>>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    restart_pending: Option<Vec<String>>,
                }
                let answered = match &daemon {
                    Some(Ok(d)) => Some(d),
                    _ => None,
                };
                let out = StatusJson {
                    running: status.running,
                    pid: status.pid,
                    uptime_secs: status.uptime_secs,
                    cpu_percent: status.cpu_percent,
                    memory_mb: status.memory_mb,
                    shard_running,
                    shard_pid,
                    workers: answered.map(crate::node_control::workers_json),
                    restart_pending: answered.map(|d| d.restart_pending.clone()),
                };
                println!("{}", serde_json::to_string(&out).unwrap_or_default());
            } else {
                print_box_header("📊 KwaaiNet Node Status");

                if status.running {
                    let pid = status.pid.unwrap_or(0);
                    let uptime = status
                        .uptime_secs
                        .map(format_uptime)
                        .unwrap_or_else(|| "unknown".to_string());
                    let cpu = status
                        .cpu_percent
                        .map(|c| format!("{:.1}%", c))
                        .unwrap_or_else(|| "n/a".to_string());
                    let mem = status
                        .memory_mb
                        .map(|m| format!("{:.0} MB", m))
                        .unwrap_or_else(|| "n/a".to_string());

                    println!("  🟢 Status:  Running");
                    println!("  🔢 PID:     {}", pid);
                    println!("  ⏱️  Uptime:  {}", uptime);
                    println!("  💻 CPU:     {}", cpu);
                    println!("  🧠 Memory:  {}", mem);
                } else {
                    println!("  🔴 Status:  Not running");
                    print_info("Start with: kwaainet start --daemon");
                }

                println!();
                match &daemon {
                    Some(Ok(d)) => crate::node_control::print_workers(d),
                    other => {
                        if let Some(Err(e @ kwaai_rpc::Error::NodeTooOld)) = other {
                            print_info(&e.to_string());
                            println!();
                        }
                        if shard_running {
                            println!("  🟢 Shard:   Running (PID {})", shard_pid.unwrap_or(0));
                        } else {
                            println!("  ⚫ Shard:   Not running");
                            print_info("Block-shard serving is opt-in — enable with: kwaainet start --daemon --shard");
                            print_info("Or persist it: kwaainet config set contribute.shards true");
                        }

                        // Show storage API status (only when storage is configured)
                        let storage_mgr = StorageApiManager::new();
                        let cfg = KwaaiNetConfig::load_or_create().unwrap_or_default();
                        if cfg.storage.is_some() {
                            println!();
                            if storage_mgr.is_running() {
                                let storage_pid = storage_mgr.read_pid().unwrap_or(0);
                                let port = cfg.vpk_local_port.unwrap_or(7432);
                                println!(
                                    "  🟢 Storage: Running (PID {}, port {})",
                                    storage_pid, port
                                );
                            } else {
                                println!("  🔴 Storage: Not running");
                                print_info("Restart node: kwaainet restart");
                            }
                        }
                    }
                }

                print_separator();
            }
        }

        // -------------------------------------------------------------------
        // logs
        // -------------------------------------------------------------------
        Command::Logs(args) => {
            let log_path = if args.shard {
                config::log_dir().join("shard.log")
            } else if args.storage {
                config::log_dir().join("storage_serve.log")
            } else {
                config::log_file()
            };

            if !log_path.exists() {
                print_warning("No log file found. Start the node first: kwaainet start --daemon");
                return Ok(());
            }

            if args.follow {
                // Tail -f style
                let mut pos = {
                    let meta = std::fs::metadata(&log_path)?;
                    meta.len()
                };
                // Print last N lines first
                print_last_lines(&log_path, args.lines);
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    let meta = std::fs::metadata(&log_path)?;
                    if meta.len() > pos {
                        let mut file = std::fs::File::open(&log_path)?;
                        use std::io::{Read, Seek, SeekFrom};
                        file.seek(SeekFrom::Start(pos))?;
                        let mut buf = String::new();
                        file.read_to_string(&mut buf)?;
                        print!("{}", buf);
                        pos = meta.len();
                    }
                }
            } else {
                print_last_lines(&log_path, args.lines);
            }
        }

        // -------------------------------------------------------------------
        // config
        // -------------------------------------------------------------------
        Command::Config(args) => {
            use cli::ConfigAction;
            use kwaai_config::ops;
            let path = crate::config::config_file();

            match args.action {
                None | Some(ConfigAction::Show) => {
                    let cfg = KwaaiNetConfig::load_or_create()?;
                    if args.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| "{}".to_string())
                        );
                    } else {
                        print_box_header("⚙️  KwaaiNet Configuration");
                        println!("  🤖 model:          {}", cfg.model);
                        println!("  🧱 blocks:         {}", cfg.blocks);
                        println!("  🔌 port:           {}", cfg.port);
                        println!("  🖥️  use_gpu:        {}", cfg.use_gpu);
                        println!("  📋 log_level:      {}", cfg.log_level);
                        println!("  🌐 inference_url:  {}", cfg.inference_url);
                        if let Some(ref n) = cfg.public_name {
                            println!("  📋 public_name:  {}", n);
                        }
                        if let Some(ref ip) = cfg.public_ip {
                            println!("  📋 public_ip:    {}", ip);
                        }
                        if cfg.vpk_enabled {
                            println!();
                            println!("  🔐 vpk_enabled:  true");
                            println!(
                                "  🔐 vpk_mode:     {}",
                                cfg.vpk_mode.as_deref().unwrap_or("(not set)")
                            );
                            println!(
                                "  🔐 vpk_port:     {} (local health check)",
                                cfg.vpk_local_port.unwrap_or(7432)
                            );
                            println!("  🔐 vpk_access:   P2P relay via /kwaai/storage/1.0.0");
                        }
                        print_separator();
                    }
                }
                // Read-only: never creates the file.
                Some(ConfigAction::Get { keys }) => {
                    let report = ops::get(&path, &keys);
                    print_json(&report);
                    if !report.errors.is_empty() {
                        std::process::exit(1);
                    }
                }
                Some(ConfigAction::Check { file }) => {
                    let (name, text) = match file.as_deref() {
                        None => (
                            path.display().to_string(),
                            match std::fs::read_to_string(&path) {
                                Ok(t) => Ok(t),
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                    Ok(String::new())
                                }
                                Err(e) => Err(anyhow::Error::new(e)
                                    .context(format!("reading {}", path.display()))),
                            },
                        ),
                        Some(f) => (f.to_string(), read_file_or_stdin(f)),
                    };
                    let text = match text {
                        Ok(t) => t,
                        Err(e) => {
                            let report = ops::CheckReport {
                                file: name,
                                ok: false,
                                errors: vec![ops::KeyError::new(
                                    "",
                                    ops::ErrorKind::Io,
                                    format!("{e:#}"),
                                )],
                                warnings: Vec::new(),
                            };
                            print_json(&report);
                            std::process::exit(1);
                        }
                    };
                    let (report, _) = ops::check_text(&name, &text);
                    print_json(&report);
                    if !report.ok {
                        std::process::exit(1);
                    }
                }
                Some(ConfigAction::Set {
                    args: set_args,
                    unset,
                }) => {
                    let req =
                        cli::config_set_request(&set_args, &unset).unwrap_or_else(|e| e.exit());
                    let legacy_pair =
                        unset.is_empty() && set_args.len() == 2 && !set_args[0].contains('=');
                    // A running node is asked to reload afterwards, and says
                    // itself what it took and what waits for a restart.
                    let node_up = DaemonManager::new().is_running();
                    // A fresh home gets its default config first, as `config
                    // set` always has. A file that exists is left to `ops::set`,
                    // which reports one that does not parse as `invalid_file`.
                    if !path.exists() {
                        json_or_err(args.json, &path, KwaaiNetConfig::load_or_create())?;
                    }
                    let report = ops::set(&path, &req);
                    if args.json {
                        print_json(&report);
                        if !report.errors.is_empty() {
                            std::process::exit(1);
                        }
                        if !report.changed.is_empty() {
                            crate::node_control::reload_after_edit(true).await;
                        }
                    } else if !report.errors.is_empty() {
                        anyhow::bail!("{}", ops::describe(&report.errors));
                    } else if legacy_pair {
                        let (key, value) = &req.entries[0];
                        print_box_header("⚙️  Configuration Updated");
                        print_success(&format!("Set {} = {}", key, value));
                        if !report.changed.is_empty() {
                            crate::node_control::reload_after_edit(false).await;
                        }
                        print_separator();
                    } else {
                        print_box_header("⚙️  Configuration Updated");
                        if report.changed.is_empty() {
                            print_info("Nothing changed: config.yaml already held these values");
                        }
                        for key in &report.changed {
                            print_success(&format!("Changed {key}"));
                        }
                        if node_up && !report.changed.is_empty() {
                            crate::node_control::reload_after_edit(false).await;
                        } else if !report.restart_required.is_empty() {
                            print_info(&format!(
                                "Needs a restart to take effect: {}",
                                report.restart_required.join(", ")
                            ));
                        }
                        print_separator();
                    }
                }
                Some(ConfigAction::Replace { file }) => {
                    let text = json_or_err(true, &path, read_file_or_stdin(&file))?;
                    let report = ops::replace(&path, &text);
                    print_json(&report);
                    if !report.errors.is_empty() {
                        std::process::exit(1);
                    }
                    if !report.changed.is_empty() {
                        crate::node_control::reload_after_edit(true).await;
                    }
                }
                Some(ConfigAction::Migrate) => {
                    refuse_config_edit_while_running(args.json, &path)?;
                    let report = json_or_err(args.json, &path, kwaai_config::migrate::run(&path))?;
                    if args.json {
                        print_json(&report);
                    } else if report.applied.is_empty() {
                        print_success("config.yaml needs no migration");
                    } else {
                        print_box_header("⚙️  Configuration Migrated");
                        for step in &report.applied {
                            print_success(&format!("Migrated {step}"));
                        }
                        if let Some(ref b) = report.backup {
                            print_info(&format!("Backup of the old file: {b}"));
                        }
                        print_separator();
                    }
                }
            }
        }

        // -------------------------------------------------------------------
        // health-*
        // -------------------------------------------------------------------
        Command::HealthStatus => {
            let mgr = DaemonManager::new();
            let status = mgr.read_status().unwrap_or_default();
            print_box_header("📊 Health Monitoring Status");
            if let Some(h) = status.health_monitoring {
                println!("{}", serde_json::to_string_pretty(&h).unwrap_or_default());
            } else {
                println!("  Health monitoring data not available.");
                print_info("Start the node first: kwaainet start --daemon");
            }
            print_separator();
        }

        Command::HealthEnable => {
            let mut cfg = KwaaiNetConfig::load_or_create()?;
            cfg.health_monitoring.enabled = true;
            cfg.save()?;
            print_success("Health monitoring enabled.");
            crate::node_control::reload_after_edit(false).await;
        }

        Command::HealthDisable => {
            let mut cfg = KwaaiNetConfig::load_or_create()?;
            cfg.health_monitoring.enabled = false;
            cfg.save()?;
            print_success("Health monitoring disabled.");
            crate::node_control::reload_after_edit(false).await;
        }

        Command::NodeHealth => {
            let cfg = KwaaiNetConfig::load_or_create()?;
            let mgr = DaemonManager::new();
            print_box_header("🩺 Node Health");

            // kwaainet daemon
            let daemon_running = mgr.is_running();
            println!(
                "  kwaainet daemon : {}",
                if daemon_running {
                    "✅ running"
                } else {
                    "❌ stopped"
                }
            );

            // p2p node — try to connect and identify
            let p2p_status = async {
                use kwaai_p2p_daemon::P2PClient;
                let addr = match std::env::var("KWAAINET_SOCKET") {
                    Ok(sock) if !sock.is_empty() => format!("/unix/{sock}"),
                    _ => kwaai_p2p_daemon::default_socket_addr(),
                };
                let mut c = P2PClient::connect(&addr).await?;
                let peer_id = c.identify().await?;
                let peers = c.list_peers().await.unwrap_or_default();
                anyhow::Ok((peer_id, peers.len()))
            }
            .await;
            match p2p_status {
                Ok((peer_id, peer_count)) => {
                    println!("  p2p node        : ✅ running");
                    println!("  peer ID         : {}", peer_id);
                    println!("  connected peers : {}", peer_count);
                }
                Err(_) => println!("  p2p node        : ❌ unreachable"),
            }

            // Ollama
            let ollama_port = cfg.ollama_port;
            let ollama_url = format!("http://localhost:{}/api/tags", ollama_port);
            let ollama_status = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap_or_default()
                .get(&ollama_url)
                .send()
                .await;
            match ollama_status {
                Ok(resp) if resp.status().is_success() => {
                    let body: serde_json::Value =
                        resp.json().await.unwrap_or(serde_json::Value::Null);
                    let model_count = body["models"].as_array().map(|a| a.len()).unwrap_or(0);
                    println!(
                        "  Ollama (:{})    : ✅ running ({} model(s) loaded)",
                        ollama_port, model_count
                    );
                }
                _ => println!("  Ollama (:{})    : ❌ unreachable", ollama_port),
            }

            println!(
                "  ollama_manage   : {}",
                if cfg.ollama_manage {
                    "enabled"
                } else {
                    "disabled"
                }
            );
            print_separator();
        }

        // -------------------------------------------------------------------
        // service
        // -------------------------------------------------------------------
        Command::Service(args) => {
            let svc = service::get_service_manager();
            match args.action {
                ServiceAction::Install => {
                    print_box_header("🔧 Installing Auto-Start Service");
                    svc.install()?;
                    print_success("Auto-start service installed. KwaaiNet will start on boot.");
                    print_separator();
                }
                ServiceAction::Uninstall => {
                    print_box_header("🔧 Uninstalling Auto-Start Service");
                    svc.uninstall()?;
                    print_success("Auto-start service uninstalled.");
                    print_separator();
                }
                ServiceAction::Status => {
                    let st = svc.status();
                    print_box_header("🔧 Auto-Start Service Status");
                    println!(
                        "  Installed: {}",
                        if st.installed { "✅ Yes" } else { "❌ No" }
                    );
                    println!(
                        "  Running:   {}",
                        if st.running { "🟢 Yes" } else { "🔴 No" }
                    );
                    if let Some(pid) = st.pid {
                        println!("  PID:       {}", pid);
                    }
                    print_separator();
                }
                ServiceAction::Restart => {
                    print_box_header("🔧 Restarting Auto-Start Service");
                    svc.restart()?;
                    print_success("Service restarted.");
                    print_separator();
                }
            }
        }

        // -------------------------------------------------------------------
        // reconnect
        // -------------------------------------------------------------------
        Command::Reconnect => {
            print_box_header("🔄 P2P Network Reconnection");
            let mgr = DaemonManager::new();
            let old_node = mgr.running_pid();
            if restart_through_service(old_node).await? {
                return Ok(());
            }
            if old_node.is_some() {
                mgr.stop_process()?;
                let pid =
                    DaemonManager::spawn_daemon_child(&DaemonManager::read_start_args().to_argv())?;
                print_success(&format!(
                    "Node restarted (PID {}). Reconnecting to P2P network.",
                    pid
                ));
            } else {
                let svc = service::get_service_manager();
                if svc.status().running {
                    svc.restart()?;
                    print_success("Service restarted. Node will reconnect on startup.");
                } else {
                    print_error("No running node found. Start it first: kwaainet start --daemon");
                    std::process::exit(1);
                }
            }
            print_separator();
        }

        // -------------------------------------------------------------------
        // monitor
        // -------------------------------------------------------------------
        Command::Monitor(args) => match args.action {
            MonitorAction::Stats => {
                print_box_header("📈 P2P Connection Statistics");
                match monitor::load_stats() {
                    Some(stats) => {
                        println!("  Samples:     {}", stats.samples);
                        println!(
                            "  Connections: {} current / {:.1} avg",
                            stats.current_connections, stats.avg_connections
                        );
                        println!(
                            "  Min/Max:     {} / {}",
                            stats.min_connections, stats.max_connections
                        );
                        println!("  Uptime:      {:.1}%", stats.uptime_percent);
                    }
                    None => {
                        println!("  No monitoring data yet.");
                        print_info("Start the node and wait for data collection.");
                    }
                }
                print_separator();
            }
            MonitorAction::Alert(a) => {
                let mut cfg = monitor::load_alert_config();
                print_box_header("🚨 Alert Configuration");

                if a.enable {
                    cfg.enabled = true;
                }
                if a.disable {
                    cfg.enabled = false;
                }
                if let Some(t) = a.threshold {
                    cfg.disconnection_threshold_minutes = t;
                }
                if let Some(url) = a.webhook {
                    cfg.webhook_url = Some(url);
                }
                if let Some(m) = a.min_connections {
                    cfg.min_connections = m;
                }

                if a.enable || a.disable || a.threshold.is_some() || a.min_connections.is_some() {
                    monitor::save_alert_config(&cfg)?;
                }

                println!(
                    "  Enabled:    {}",
                    if cfg.enabled { "✅ Yes" } else { "❌ No" }
                );
                println!(
                    "  Threshold:  {} minutes",
                    cfg.disconnection_threshold_minutes
                );
                println!("  Min conns:  {}", cfg.min_connections);
                println!(
                    "  Webhook:    {}",
                    cfg.webhook_url.as_deref().unwrap_or("Not configured")
                );
                print_separator();
            }
        },

        // -------------------------------------------------------------------
        // update
        // -------------------------------------------------------------------
        Command::Update(args) => {
            print_box_header("🔄 KwaaiNet Update");
            let checker = updater::UpdateChecker::new();
            println!("  Current version: v{}", checker.current_version);
            println!("  Checking for updates…");
            println!();

            // Always do a live check when the user explicitly runs `kwaainet update`.
            // The 24-hour cache is only for the background ambient hint, not user-initiated checks.
            match checker.check(true).await? {
                None => {
                    print_success("You are running the latest version!");
                }
                Some(info) => {
                    println!("  🎉 New version available: v{}", info.version);
                    if let Some(ref name) = info.name {
                        println!("  Release: {}", name);
                    }
                    if let Some(ref url) = info.url {
                        println!("  Details: {}", url);
                    }
                    if let Some(ref body) = info.body {
                        println!("\n  Release notes:");
                        for line in body.lines().take(5) {
                            if !line.trim().is_empty() {
                                println!("     {}", line);
                            }
                        }
                    }
                    println!();
                    let step =
                        updater::next_step(updater::packaged_install(), args.check, &info.version);
                    if let updater::NextStep::PackageManager(cmd) = step {
                        print_info(
                            "This kwaainet came from a package manager, so it is upgraded there:",
                        );
                        println!("    {cmd}");
                    } else if step == updater::NextStep::CheckOnly {
                        print_info("Run 'kwaainet update' (without --check) to install");
                    } else {
                        // Stopping a node that launchd or systemd owns has the
                        // old binary back before the new one is downloaded. It
                        // runs on instead, and the service restarts it after.
                        let svc = service::get_service_manager();
                        let node = DaemonManager::new();
                        let old_node = node.running_pid();
                        let by_service = service::owns_node(&*svc, old_node, || node.home_in_use());

                        // Gracefully stop tracked services so the daemon can
                        // unannounce from DHT before the binary swap.
                        #[cfg(windows)]
                        let daemon_was_running = {
                            let node_mgr = DaemonManager::new();
                            let was = node_mgr.is_running();
                            if was {
                                let _ = node_mgr.stop_process();
                                print_info("Daemon stopping…");
                            }
                            stop_orphaned_children(was);
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            was
                        };
                        println!("  Installing v{}…", info.version);
                        println!();
                        #[cfg(not(windows))]
                        let daemon_was_running = {
                            let dm = DaemonManager::new();
                            let running = !by_service && dm.is_running();
                            if running {
                                print_info("Stopping daemon before swap…");
                                let _ = dm.stop_process();
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            }
                            running
                        };
                        let current_bin = updater::current_exe_path()
                            .unwrap_or_else(|| std::path::PathBuf::from("kwaainet"));
                        // Before the install replaces a symlink with the binary.
                        let superseded = current_bin
                            .canonicalize()
                            .unwrap_or_else(|_| current_bin.clone());
                        let outcome = checker.install_update(&info.version).await;
                        let followed = match &outcome {
                            Ok(bin) => service::follow_update(&*svc, by_service, &superseded, bin),
                            Err(_) => Ok(false),
                        };
                        let restarted = daemon_was_running.then(|| {
                            updater::relaunch_after_update(
                                &outcome,
                                &current_bin,
                                &DaemonManager::relaunch_args(),
                            )
                        });
                        println!();
                        match &followed {
                            Ok(false) => {}
                            Ok(true) => print_info("The auto-start service now starts the new binary."),
                            Err(e) => print_warning(&format!(
                                "The auto-start service still starts the old version: {e:#}.\n  Edit its file to start the new binary, then run 'kwaainet service restart'."
                            )),
                        }
                        match outcome {
                            Ok(installed) => {
                                let stale = updater::stale_binary_warning(&current_bin, &installed);
                                let flags = service::flags_in_the_way(&*svc, old_node);
                                // A bare `kwaainet` can still be the old copy.
                                let command = match stale {
                                    Some(_) => installed.display().to_string(),
                                    None => "kwaainet".to_string(),
                                };
                                match restarted {
                                    None if by_service && followed.is_err() => {
                                        print_warning(&format!(
                                            "v{} is installed, but the node was not restarted.",
                                            info.version
                                        ))
                                    }
                                    None if by_service && flags.is_some() => {
                                        print_warning(&format!(
                                            "v{} is installed, but the running node is still the old version: {}.",
                                            info.version,
                                            flags.unwrap_or_default()
                                        ))
                                    }
                                    None if by_service => {
                                        match service::restart_updated_node(
                                            &*svc, old_node, &installed,
                                        )
                                        .await
                                        {
                                            Ok(()) => print_success(&format!(
                                                "Updated to v{} — the service is running it from {}.",
                                                info.version,
                                                installed.display()
                                            )),
                                            Err(e) => print_warning(&format!(
                                                "v{} is installed, but the service restart failed: {e:#}.\n  Check: {command} logs\n  Run:   {command} service restart",
                                                info.version
                                            )),
                                        }
                                    }
                                    None => print_success(&format!(
                                        "Updated to v{}. Run '{command} start --daemon' to start the node.",
                                        info.version
                                    )),
                                    Some(Ok(_)) => print_success(&format!(
                                        "Updated to v{} — restarting the daemon from {}.",
                                        info.version,
                                        installed.display()
                                    )),
                                    Some(Err(e)) => print_warning(&format!(
                                        "Updated to v{} but daemon restart failed ({e}).\n  Run: {command} start --daemon",
                                        info.version
                                    )),
                                }
                                if let Some(stale) = stale {
                                    print_warning(&stale);
                                }
                            }
                            Err(e) => {
                                print_error(&format!("Update failed: {e:#}"));
                                match restarted {
                                    None if by_service => {
                                        print_info("The node was not stopped.")
                                    }
                                    None => {}
                                    Some(Ok(_)) => print_info(&format!(
                                        "Restarting the daemon from {}.",
                                        current_bin.display()
                                    )),
                                    Some(Err(e)) => print_warning(&format!(
                                        "Daemon restart failed ({e}).\n  Run: kwaainet start --daemon"
                                    )),
                                }
                            }
                        }
                    }
                }
            }
            print_separator();
        }

        // -------------------------------------------------------------------
        // calibrate
        // -------------------------------------------------------------------
        Command::Calibrate(args) => {
            let cfg = KwaaiNetConfig::load_or_create()?;
            let model = args.model.unwrap_or_else(|| cfg.model.clone());

            print_box_header("🔧 KwaaiNet Block Calibration");
            println!("  Model: {}", model);
            println!();

            let engine = calibration::CalibrationEngine::new();
            let hw = &engine.hardware;
            println!("  Hardware:");
            println!(
                "    Memory: {} total / {} available",
                format_bytes(hw.total_memory),
                format_bytes(hw.available_memory)
            );
            println!("    CPU cores: {}", hw.cpu_cores);
            if let Some(ref gpu) = hw.gpu {
                println!(
                    "    GPU: {} ({} total / {} free)",
                    gpu.name,
                    format_bytes(gpu.total_vram),
                    format_bytes(gpu.free_vram)
                );
            } else {
                println!("    GPU: none detected");
            }
            println!();

            let profile = engine.calibrate(&model);
            println!("  Total model blocks: {}", profile.total_blocks);
            if profile.gpu_based {
                println!("  Based on: GPU VRAM");
            } else {
                println!("  Based on: System RAM");
            }
            println!();
            println!("  Recommendations:");
            println!("    🔹 Minimum:       {} blocks", profile.min_blocks);
            println!(
                "    ⭐ Recommended:   {} blocks",
                profile.recommended_blocks
            );
            println!("    🔸 Maximum:       {} blocks", profile.max_blocks);
            println!();
            println!(
                "    📊 Available now: {} blocks",
                profile.available_now_blocks
            );
            print_separator();

            if let Some(ref apply) = args.apply {
                if let Some(new_blocks) = profile.get_blocks(apply) {
                    let mut cfg = KwaaiNetConfig::load_or_create()?;
                    cfg.blocks = new_blocks;
                    cfg.save()?;
                    print_success(&format!(
                        "Applied {} profile: blocks = {}",
                        apply, new_blocks
                    ));
                    if DaemonManager::new().is_running() {
                        crate::node_control::reload_after_edit(false).await;
                    } else {
                        print_info("Restart the node to use the new setting: kwaainet restart");
                    }
                } else {
                    print_error(&format!(
                        "Unknown profile '{}'. Use: min, recommended, or max",
                        apply
                    ));
                }
            } else {
                print_info("Apply recommended: kwaainet calibrate --apply recommended");
            }
        }

        // -------------------------------------------------------------------
        // load-model
        // -------------------------------------------------------------------
        Command::LoadModel(args) => {
            print_box_header("📦 KwaaiNet Model Loader");
            println!("  Model ref: {}", args.model);
            println!();

            // Detect source: `owner/model` without `hf.co/` prefix → HF cache.
            // Everything else (e.g. `qwen3:0.6b`, `hf.co/org/model:tag`) → Ollama.
            let is_hf = args.model.contains('/') && !args.model.starts_with("hf.co/");

            // Use available system RAM (85%) as the memory budget.
            let system_ram = {
                use sysinfo::System;
                let mut sys = System::new();
                sys.refresh_memory();
                sys.total_memory() // bytes
            };
            let max_memory = ((system_ram as f64 * 0.85) as usize).max(4 * 1024 * 1024 * 1024); // at least 4 GB

            let engine_config = EngineConfig {
                max_memory,
                ..EngineConfig::default()
            };

            let mut engine = match InferenceEngine::new(engine_config) {
                Ok(e) => e,
                Err(e) => {
                    print_error(&format!("Failed to create inference engine: {e}"));
                    return Ok(());
                }
            };

            if is_hf {
                // ── HuggingFace SafeTensors ──────────────────────────────────
                let snapshot_dir = match hf::resolve_snapshot(&args.model) {
                    Ok(p) => p,
                    Err(e) => {
                        print_error(&format!("{e}"));
                        return Ok(());
                    }
                };

                // Sum shard sizes for display (follow symlinks via std::fs::metadata).
                let total_size: u64 = std::fs::read_dir(&snapshot_dir)
                    .ok()
                    .map(|rd| {
                        rd.filter_map(|e| e.ok())
                            .map(|e| e.path())
                            .filter(|p| {
                                p.extension().and_then(|x| x.to_str()) == Some("safetensors")
                            })
                            .filter_map(|p| std::fs::metadata(&p).ok())
                            .map(|m| m.len())
                            .sum()
                    })
                    .unwrap_or(0);

                println!("  Source:   HuggingFace cache");
                println!("  Path:     {}", snapshot_dir.display());
                println!("  Size:     {}", format_bytes(total_size));
                println!();
                println!("  Loading SafeTensors shards into memory…");

                let start = std::time::Instant::now();
                match engine.load_model(&snapshot_dir, ModelFormat::SafeTensors) {
                    Ok(handle) => {
                        let elapsed = start.elapsed();
                        let info = engine.model_info(&handle).expect("handle was just created");
                        print_success(&format!("Loaded in {:.1}s", elapsed.as_secs_f32()));
                        println!();
                        println!("  Architecture:  {}", info.architecture);
                        println!("  Vocab size:    {}", info.vocab_size);
                        println!("  Context:       {} tokens", info.context_length);
                        println!(
                            "  Memory usage:  {}",
                            format_bytes(info.memory_bytes as u64)
                        );
                        println!("  Quantized:     {}", info.is_quantized);
                    }
                    Err(e) => {
                        print_error(&format!("Failed to load model: {e}"));
                    }
                }
            } else {
                // ── Ollama GGUF ──────────────────────────────────────────────
                let blob_path = match ollama::resolve_model_blob(&args.model) {
                    Ok(p) => p,
                    Err(e) => {
                        print_error(&format!("{e}"));
                        return Ok(());
                    }
                };

                let file_size = std::fs::metadata(&blob_path).map(|m| m.len()).unwrap_or(0);

                println!("  Source:   Ollama");
                println!("  Blob:     {}", blob_path.display());
                println!("  Size:     {}", format_bytes(file_size));
                println!();
                println!("  Loading GGUF weights into memory…");

                let start = std::time::Instant::now();
                match engine.load_model(&blob_path, ModelFormat::Gguf) {
                    Ok(handle) => {
                        let elapsed = start.elapsed();
                        let info = engine.model_info(&handle).expect("handle was just created");
                        print_success(&format!("Loaded in {:.1}s", elapsed.as_secs_f32()));
                        println!();
                        println!("  Architecture:  {}", info.architecture);
                        println!("  Vocab size:    {}", info.vocab_size);
                        println!("  Context:       {} tokens", info.context_length);
                        println!(
                            "  Memory usage:  {}",
                            format_bytes(info.memory_bytes as u64)
                        );
                        println!("  Quantized:     {}", info.is_quantized);
                    }
                    Err(e) => {
                        print_error(&format!("Failed to load model: {e}"));
                    }
                }
            }

            print_separator();
        }

        // -------------------------------------------------------------------
        // generate  (tokenizer smoke-test; forward pass not yet implemented)
        // -------------------------------------------------------------------
        Command::Generate(args) => {
            print_box_header("🧠 KwaaiNet Generate");
            println!("  Model:  {}", args.model);
            println!("  Prompt: {:?}", args.prompt);
            println!();

            let is_hf = args.model.contains('/') && !args.model.starts_with("hf.co/");

            // Detect system RAM for engine config (same as load-model).
            let system_ram = {
                use sysinfo::System;
                let mut sys = System::new();
                sys.refresh_memory();
                sys.total_memory()
            };
            let engine_config = EngineConfig {
                max_memory: ((system_ram as f64 * 0.85) as usize).max(4 * 1024 * 1024 * 1024),
                ..EngineConfig::default()
            };

            let mut engine = match InferenceEngine::new(engine_config) {
                Ok(e) => e,
                Err(e) => {
                    print_error(&format!("Engine init failed: {e}"));
                    return Ok(());
                }
            };

            // Load model (reuse same logic as load-model).
            let handle = if is_hf {
                let snapshot = match hf::resolve_snapshot(&args.model) {
                    Ok(p) => p,
                    Err(e) => {
                        print_error(&format!("{e}"));
                        return Ok(());
                    }
                };
                println!("  Loading SafeTensors shards…");
                match engine.load_model(&snapshot, ModelFormat::SafeTensors) {
                    Ok(h) => h,
                    Err(e) => {
                        print_error(&format!("{e}"));
                        return Ok(());
                    }
                }
            } else {
                let blob = match ollama::resolve_model_blob(&args.model) {
                    Ok(p) => p,
                    Err(e) => {
                        print_error(&format!("{e}"));
                        return Ok(());
                    }
                };
                println!("  Loading GGUF blob…");
                match engine.load_model(&blob, ModelFormat::Gguf) {
                    Ok(h) => h,
                    Err(e) => {
                        print_error(&format!("{e}"));
                        return Ok(());
                    }
                }
            };

            println!("  Model loaded.");
            println!();

            match engine.generate(&handle, &args.prompt) {
                Ok(text) => {
                    print_success("Generation complete");
                    println!("{text}");

                    // Report and persist throughput so `kwaainet start` can
                    // announce a real value to the network map.
                    let tps = engine.last_throughput_tps();
                    if tps > 0.0 {
                        let hidden_size = engine
                            .model_info(&handle)
                            .map(|i| i.hidden_dim)
                            .unwrap_or(4096);
                        println!();
                        println!(
                            "  Throughput: {:.1} tok/s  (hidden_dim={})",
                            tps, hidden_size
                        );
                        if let Err(e) = throughput::save(&args.model, tps, hidden_size) {
                            eprintln!("  Warning: could not save throughput cache: {e}");
                        }
                    }
                }
                Err(e) => {
                    println!("  {e}");
                }
            }

            print_separator();
        }

        // -------------------------------------------------------------------
        // benchmark
        // -------------------------------------------------------------------
        Command::Benchmark(args) => {
            let cfg = KwaaiNetConfig::load_or_create()?;
            let model = args.model.as_deref().unwrap_or(&cfg.model).to_string();

            // ── Try llama.cpp fast path first ────────────────────────────
            #[cfg(feature = "llama-cpp")]
            let ran_llama = {
                // Try to find a GGUF: explicit path > Ollama > ~/.kwaainet/models/
                let gguf_path: Option<std::path::PathBuf> = if let Some(ref p) = args.model_path {
                    if p.extension().and_then(|e| e.to_str()) == Some("gguf") && p.exists() {
                        Some(p.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
                .or_else(|| ollama::resolve_model_blob(&model).ok())
                .or_else(|| {
                    // Scan ~/.kwaainet/models/
                    let models_dir = dirs::home_dir()?.join(".kwaainet/models");
                    let base = model.split('/').last().unwrap_or(&model).to_lowercase();
                    std::fs::read_dir(&models_dir)
                        .ok()?
                        .flatten()
                        .find_map(|e| {
                            let name = e.file_name().to_string_lossy().to_lowercase();
                            if name.ends_with(".gguf") && name.contains(&base) {
                                Some(e.path())
                            } else {
                                None
                            }
                        })
                });

                if let Some(gguf_path) = gguf_path {
                    let n_steps = args.steps;

                    print_box_header("⚡ KwaaiNet Benchmark");
                    println!("  Model:  {}", model);
                    println!("  Device: llama.cpp (GPU)");
                    println!("  GGUF:   {}", gguf_path.display());
                    println!("  Steps:  {}", n_steps);
                    println!();

                    println!("  Loading model…");
                    let load_start = std::time::Instant::now();
                    let (backend, llama_model) =
                        llama_local::load_model(&gguf_path).context("Failed to load GGUF model")?;
                    let load_secs = load_start.elapsed().as_secs_f64();
                    print_success(&format!("Model loaded ({:.1}s)", load_secs));
                    println!();

                    // Use a prompt that elicits a long response to avoid early EOS.
                    let prompt = "<|start_header_id|>user<|end_header_id|>\n\nExplain the theory of general relativity in detail.<|eot_id|><|start_header_id|>assistant<|end_header_id|>\n\n";

                    // Warm-up + measure in a single spawn_blocking to avoid
                    // Send issues with LlamaBackend.
                    println!("  Warming up (5 tokens)…");
                    println!("  Measuring ({n_steps} decode tokens)…");
                    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                        // Warm-up (untimed, separate context)
                        let _ = llama_local::run_inference_streaming(
                            &backend,
                            &llama_model,
                            prompt,
                            5,
                            1.0,
                            0,
                            1.0,
                            |_| true,
                        );
                        // Measured run
                        llama_local::run_inference_streaming(
                            &backend,
                            &llama_model,
                            prompt,
                            n_steps,
                            1.0, // temperature=1.0 to avoid early EOS
                            0,
                            1.0,
                            |_| true,
                        )
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("benchmark join: {e}"))??;

                    let decode_tps = result.tokens_generated as f64 / (result.decode_ms / 1000.0);
                    let prefill_tps = 1.0 / (result.prefill_ms / 1000.0); // prompt is ~1 logical unit

                    // Use standard hidden_size for the model
                    let hidden_size = if model.to_lowercase().contains("70b") {
                        8192
                    } else {
                        4096
                    };

                    println!();
                    println!("  ── Results ───────────────────────────────────────────────");
                    println!("  Prefill:     {:>7.1}ms", result.prefill_ms);
                    println!(
                        "  Decode:      {:>7.1} tok/s  ({} tokens in {:.0}ms)",
                        decode_tps, result.tokens_generated, result.decode_ms
                    );
                    println!("  Load time:   {:>7.1}s", load_secs);
                    println!("  Device:      llama.cpp (GPU)");

                    if let Err(e) = throughput::save(&model, decode_tps, hidden_size) {
                        eprintln!("  Warning: could not save throughput cache: {e}");
                    } else {
                        println!("  Cached ✓     (~/.kwaainet/throughput_cache.json)");
                    }

                    print_separator();
                    true
                } else {
                    false
                }
            };
            #[cfg(not(feature = "llama-cpp"))]
            let ran_llama = false;

            // ── Fallback: candle TransformerShard benchmark ───────────────
            if !ran_llama {
                use kwaai_inference::tokenizer::Tokenizer as _;
                use kwaai_inference::TransformerShard;

                let device_type = if args.gpu {
                    kwaai_inference::DeviceType::require_gpu()
                        .context("--gpu was specified but no GPU is available")?
                } else {
                    // Auto-select best device. flash-attn (compiled into the CUDA
                    // binary) only runs on CUDA tensors — hardcoding Cpu here causes
                    // "no cpu support for flash-attn" at the first attention call.
                    kwaai_inference::DeviceType::detect_best()
                };

                print_box_header("⚡ KwaaiNet Benchmark");
                println!("  Model:  {}", model);
                println!("  Device: {}", device_type);
                println!("  Steps:  {} (+ 5 warm-up)", args.steps);
                println!();

                // Resolve model directory
                let model_dir = if let Some(p) = &args.model_path {
                    p.clone()
                } else {
                    hf::resolve_snapshot(&model)?
                };
                let config_path = model_dir.join("config.json");
                let total_blocks = cfg.model_total_blocks() as usize;

                // Collect safetensors shards
                let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&model_dir)
                    .context("read model dir")?
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("safetensors"))
                    .collect();
                paths.sort();
                if paths.is_empty() {
                    print_error(&format!(
                        "No .safetensors files found in {}",
                        model_dir.display()
                    ));
                    return Ok(());
                }

                let device = device_type
                    .to_candle_device()
                    .context("Failed to create compute device")?;

                // Load TransformerShard (same path as shard run --local)
                println!("  Loading TransformerShard ({} blocks)…", total_blocks);
                let load_start = std::time::Instant::now();
                let path_refs: Vec<&std::path::Path> = paths.iter().map(|p| p.as_path()).collect();
                let shard = std::sync::Arc::new(
                    TransformerShard::load(&path_refs, &config_path, &device, 0, total_blocks)
                        .context("Failed to load model")?,
                );
                let load_secs = load_start.elapsed().as_secs_f64();
                print_success(&format!(
                    "Model loaded ({} blocks, {:.1}s)",
                    total_blocks, load_secs
                ));
                println!();

                let hidden_size = shard.cfg.hidden_dim;

                // Tokenize a fixed benchmark prompt
                let prompt = "<|start_header_id|>user<|end_header_id|>\n\nThe capital of France is<|eot_id|><|start_header_id|>assistant<|end_header_id|>\n\n";
                let mut token_ids: Vec<u32> = {
                    use kwaai_inference::tokenizer::Tokenizer as _;
                    shard.tokenizer.encode(prompt).context("encode prompt")?
                };
                if let Some(bos) = shard.tokenizer.bos_token_id() {
                    token_ids.insert(0, bos);
                }

                // Run warm-up, prefill, and decode in a single blocking thread
                // to avoid Metal command-queue contention across thread boundaries.
                let n_prompt = token_ids.len();
                let n_steps = args.steps;
                let bench_shard = shard.clone();
                let bench_ids = token_ids.clone();

                println!("  Warming up (5 steps)…");
                println!("  Measuring ({n_steps} decode steps)…");

                let (prefill_ms, decode_ms) =
                    tokio::task::spawn_blocking(move || -> anyhow::Result<(f64, f64)> {
                        // ── Warm-up (separate session, not timed) ────────────
                        {
                            let session = 0xDEAD_BEEF_u64;
                            let mut ids = bench_ids.clone();
                            let mut sp = 0usize;
                            for _ in 0..5 {
                                let logits = bench_shard
                                    .forward_full(session, &ids, sp)
                                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                                let logits_cpu = logits.to_device(&candle_core::Device::Cpu)?;
                                let flat = logits_cpu.flatten_all()?;
                                let next = shard_cmd::sample_token(&flat, 1.0, 0, 1.0)? as u32;
                                sp += ids.len();
                                ids = vec![next];
                            }
                        }

                        // ── Prefill (timed) ──────────────────────────────────
                        let session = 0xBE_0001_u64;
                        let prefill_start = std::time::Instant::now();
                        let logits = bench_shard
                            .forward_full(session, &bench_ids, 0)
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                        let prefill_ms = prefill_start.elapsed().as_secs_f64() * 1000.0;

                        let logits_cpu = logits.to_device(&candle_core::Device::Cpu)?;
                        let flat = logits_cpu.flatten_all()?;
                        let mut id = shard_cmd::sample_token(&flat, 1.0, 0, 1.0)? as u32;

                        // ── Decode (timed) ───────────────────────────────────
                        let decode_start = std::time::Instant::now();
                        for (sp, _) in (n_prompt..).zip(0..n_steps) {
                            let logits = bench_shard
                                .forward_full(session, &[id], sp)
                                .map_err(|e| anyhow::anyhow!("{e}"))?;
                            let logits_cpu = logits.to_device(&candle_core::Device::Cpu)?;
                            let flat = logits_cpu.flatten_all()?;
                            id = shard_cmd::sample_token(&flat, 1.0, 0, 1.0)? as u32;
                        }
                        let decode_ms = decode_start.elapsed().as_secs_f64() * 1000.0;

                        Ok((prefill_ms, decode_ms))
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("benchmark join: {e}"))??;

                let prefill_tps = n_prompt as f64 / (prefill_ms / 1000.0);
                let decode_tps = n_steps as f64 / (decode_ms / 1000.0);

                println!();
                println!("  ── Results ───────────────────────────────────────────────");
                println!(
                    "  Prefill:     {:>7.1} tok/s  ({} tokens in {:.0}ms)",
                    prefill_tps, n_prompt, prefill_ms
                );
                println!(
                    "  Decode:      {:>7.1} tok/s  ({} tokens in {:.0}ms)",
                    decode_tps, n_steps, decode_ms
                );
                println!("  Load time:   {:>7.1}s", load_secs);
                println!("  Device:      {}", device_type);

                if let Err(e) = throughput::save(&model, decode_tps, hidden_size) {
                    eprintln!("  Warning: could not save throughput cache: {e}");
                } else {
                    println!("  Cached ✓     (~/.kwaainet/throughput_cache.json)");
                }

                print_separator();
            }
        }

        // -------------------------------------------------------------------
        // serve  — OpenAI-compatible API server
        // -------------------------------------------------------------------
        Command::Serve(args) => {
            serve_command(args).await?;
        }

        // -------------------------------------------------------------------
        // identity
        // -------------------------------------------------------------------
        Command::Identity(args) => {
            identity::run_identity_command(args).await?;
        }

        // -------------------------------------------------------------------
        // p2p
        // -------------------------------------------------------------------
        Command::P2p(args) => {
            p2p_cmd::run(args).await?;
        }

        // -------------------------------------------------------------------
        // vpk
        // -------------------------------------------------------------------
        Command::Vpk(args) => {
            vpk::run(args).await?;
        }

        // -------------------------------------------------------------------
        // reputation
        // -------------------------------------------------------------------
        Command::Reputation(args) => {
            reputation_cmd::run(args).await?;
        }

        // -------------------------------------------------------------------
        // cross-hive doorbell (open-hives/0.1)
        // -------------------------------------------------------------------
        Command::Ask(args) => {
            hive::ask_cmd(args).await?;
        }

        Command::Manifest(args) => {
            hive::manifest_cmd(args).await?;
        }

        Command::Run(args) => {
            run_cmd::run(args).await?;
        }

        // -------------------------------------------------------------------
        // storage (requires --features storage)
        // -------------------------------------------------------------------
        #[cfg(feature = "storage")]
        Command::Storage(args) => {
            storage::run(args).await?;
        }
        #[cfg(not(feature = "storage"))]
        Command::Storage(_) => {
            print_error(
                "Storage support not compiled. Rebuild with: cargo build --features storage",
            );
        }

        // -------------------------------------------------------------------
        // uninstall
        // -------------------------------------------------------------------
        Command::Uninstall(args) => {
            uninstall::run_uninstall(&args)?;
        }

        // -------------------------------------------------------------------
        // shard
        // -------------------------------------------------------------------
        Command::Shard(args) => {
            shard_cmd::run(args).await?;
        }

        // -------------------------------------------------------------------
        // rag
        // -------------------------------------------------------------------
        #[cfg(feature = "rag")]
        Command::Rag(args) => {
            rag_cmd::run(args).await?;
        }
        #[cfg(not(feature = "rag"))]
        Command::Rag(_) => {
            print_error("RAG support not compiled. Rebuild with: cargo build --features rag");
        }

        // -------------------------------------------------------------------
        // setup
        // -------------------------------------------------------------------
        Command::Setup(args) => {
            if args.get_deps {
                print_info("p2pd is no longer required; nothing to download");
            }
            print_box_header("🔧 KwaaiNet Setup");
            let cfg = KwaaiNetConfig::load_or_create()?;

            // Create all required directories
            std::fs::create_dir_all(config::run_dir())?;
            std::fs::create_dir_all(config::log_dir())?;

            print_success("Directories created");
            print_success(&format!(
                "Config written to {}",
                config::config_file().display()
            ));
            println!();
            println!("  Model:  {}", cfg.model);
            println!("  Blocks: {}", cfg.blocks);
            println!("  Port:   {}", cfg.port);
            println!();
            print_info("Start the node with: kwaainet start --daemon");
            print_separator();
        }
    }

    // Print a one-line update hint if a newer version was found.
    // Wait up to 2 s — for long-running commands the task finished long ago
    // (instant cache hit); for fast commands 2 s is a graceful upper bound.
    if let Some(task) = update_task {
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
        if let Ok(Ok(Ok(Some(info)))) = result {
            // Only show the hint when the cached version is actually newer than what's running.
            if updater::is_newer(&info.version, updater::CURRENT_VERSION) {
                println!();
                print_info(&updater::update_hint(
                    updater::packaged_install(),
                    &info.version,
                ));
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Serve helper
// ---------------------------------------------------------------------------

async fn serve_command(args: ServeArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let model = args.model.unwrap_or_else(|| cfg.model.clone());

    print_box_header("🌐 KwaaiNet OpenAI API Server");
    println!("  Model:  {}", model);
    println!("  Port:   {}", args.port);
    println!();

    if crate::config_ext::port_in_use(args.port, crate::config_ext::configured_ipv6_mode()) {
        print_warning(&format!(
            "Port {} is already in use — API server may already be running.",
            args.port
        ));
        print_info(&format!(
            "Check with: curl http://localhost:{}/v1/models",
            args.port
        ));
        print_separator();
        return Ok(());
    }

    let system_ram = {
        use sysinfo::System;
        let mut sys = System::new();
        sys.refresh_memory();
        sys.total_memory()
    };
    let engine_config = EngineConfig {
        max_memory: ((system_ram as f64 * 0.85) as usize).max(4 * 1024 * 1024 * 1024),
        ..EngineConfig::default()
    };

    let mut engine = match InferenceEngine::new(engine_config) {
        Ok(e) => e,
        Err(e) => {
            print_error(&format!("Engine init failed: {e}"));
            return Ok(());
        }
    };

    let is_hf = model.contains('/') && !model.starts_with("hf.co/");
    let handle = if is_hf {
        let snapshot = match hf::resolve_snapshot(&model) {
            Ok(p) => p,
            Err(e) => {
                print_error(&format!("{e}"));
                return Ok(());
            }
        };
        println!("  Loading SafeTensors shards…");
        match engine.load_model(&snapshot, ModelFormat::SafeTensors) {
            Ok(h) => h,
            Err(e) => {
                print_error(&format!("{e}"));
                return Ok(());
            }
        }
    } else {
        let blob = match ollama::resolve_model_blob(&model) {
            Ok(p) => p,
            Err(e) => {
                print_error(&format!("{e}"));
                return Ok(());
            }
        };
        println!("  Loading GGUF blob…");
        match engine.load_model(&blob, ModelFormat::Gguf) {
            Ok(h) => h,
            Err(e) => {
                let msg = e.to_string();
                print_error(&msg.to_string());
                if msg.contains("unknown dtype") {
                    print_info("This model uses a quantization type not yet supported by the");
                    print_info("candle inference backend. Use llama.cpp instead:");
                    print_info(&format!(
                        "  kwaainet shard api --model-path {} --port {}",
                        blob.display(),
                        args.port
                    ));
                    print_info("llama.cpp supports all GGUF quantization types including IQ* and Q4_0_8_8.");
                }
                return Ok(());
            }
        }
    };

    print_success("Model loaded — starting API server");
    print_separator();

    api::run_api_server(args.port, engine, handle, model).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn print_last_lines(path: &std::path::Path, n: usize) {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(n);
            for line in &lines[start..] {
                println!("{}", line);
            }
        }
        Err(e) => eprintln!("Error reading log: {}", e),
    }
}

/// Print a report as pretty JSON on stdout.
fn print_json<T: serde::Serialize>(report: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string())
    );
}

/// A file's contents, or stdin's for `-`.
fn read_file_or_stdin(file: &str) -> Result<String> {
    if file == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text).context("reading stdin")?;
        Ok(text)
    } else {
        std::fs::read_to_string(file).with_context(|| format!("reading {file}"))
    }
}

/// Config edits wait for the node to stop.
///
/// A live shard worker can write config.yaml on its own (auto-rebalance
/// re-persists start_block/blocks), and the node only takes a file change on
/// reload. Refusing while either runs keeps an edit from being overtaken by
/// the node's own write, or from looking applied when it is not. In JSON mode
/// the refusal is a report like any other error.
fn refuse_config_edit_while_running(json: bool, path: &std::path::Path) -> Result<()> {
    if !(DaemonManager::new().is_running() || ShardManager::new().is_running()) {
        return Ok(());
    }
    let msg = "kwaainet is running — stop it first: kwaainet stop";
    if json {
        print_json(&kwaai_config::ops::WriteReport::refused(
            path,
            kwaai_config::ops::ErrorKind::NodeRunning,
            msg,
        ));
        std::process::exit(1);
    }
    anyhow::bail!("{msg}");
}

/// In JSON mode a failure still prints a report, so a script reading stdout
/// always gets one: `io` when the cause was reading or writing, else
/// `invalid_file`. Otherwise the error goes up as usual.
fn json_or_err<T>(json: bool, path: &std::path::Path, r: Result<T>) -> Result<T> {
    match r {
        Ok(v) => Ok(v),
        Err(e) if json => {
            let kind = if e.chain().any(|c| c.is::<std::io::Error>()) {
                kwaai_config::ops::ErrorKind::Io
            } else {
                kwaai_config::ops::ErrorKind::InvalidFile
            };
            print_json(&kwaai_config::ops::WriteReport::refused(
                path,
                kind,
                format!("{e:#}"),
            ));
            std::process::exit(1);
        }
        Err(e) => Err(e),
    }
}
