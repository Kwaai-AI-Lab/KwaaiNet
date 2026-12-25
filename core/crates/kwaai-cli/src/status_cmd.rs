//! `kwaainet status` and `kwaainet node-health`.
//!
//! Each command gathers its facts into a view and renders the view into a
//! [`Report`]. The renderers are pure, so the characterization tests in
//! [`crate::golden`] can pin their output for fixed inputs whatever the
//! facts are gathered from.

use anyhow::Result;

use crate::config::KwaaiNetConfig;
use crate::daemon::{DaemonManager, ShardManager, StorageApiManager};
use crate::display::*;

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

/// Everything `kwaainet status` prints.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusView {
    pub running: bool,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub cpu_percent: Option<f32>,
    pub memory_mb: Option<f64>,
    pub shard_running: bool,
    pub shard_pid: Option<u32>,
    /// Present only when storage is configured (text output only).
    pub storage: Option<StorageLine>,
}

/// The storage API line of `status`.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageLine {
    pub running: bool,
    pub pid: u32,
    pub port: u16,
}

pub fn render_status_json(v: &StatusView) -> String {
    #[derive(serde::Serialize)]
    struct StatusJson {
        running: bool,
        pid: Option<u32>,
        uptime_secs: Option<u64>,
        cpu_percent: Option<f32>,
        memory_mb: Option<f64>,
        shard_running: bool,
        shard_pid: Option<u32>,
    }
    let out = StatusJson {
        running: v.running,
        pid: v.pid,
        uptime_secs: v.uptime_secs,
        cpu_percent: v.cpu_percent,
        memory_mb: v.memory_mb,
        shard_running: v.shard_running,
        shard_pid: v.shard_pid,
    };
    serde_json::to_string(&out).unwrap_or_default()
}

pub fn render_status_text(v: &StatusView) -> Report {
    let mut r = Report::new();
    r.box_header("📊 KwaaiNet Node Status");

    if v.running {
        let pid = v.pid.unwrap_or(0);
        let uptime = v
            .uptime_secs
            .map(format_uptime)
            .unwrap_or_else(|| "unknown".to_string());
        let cpu = v
            .cpu_percent
            .map(|c| format!("{:.1}%", c))
            .unwrap_or_else(|| "n/a".to_string());
        let mem = v
            .memory_mb
            .map(|m| format!("{:.0} MB", m))
            .unwrap_or_else(|| "n/a".to_string());

        r.line("  🟢 Status:  Running");
        r.line(format!("  🔢 PID:     {}", pid));
        r.line(format!("  ⏱️  Uptime:  {}", uptime));
        r.line(format!("  💻 CPU:     {}", cpu));
        r.line(format!("  🧠 Memory:  {}", mem));
    } else {
        r.line("  🔴 Status:  Not running");
        r.info("Start with: kwaainet start --daemon");
    }

    r.blank();
    if v.shard_running {
        r.line(format!(
            "  🟢 Shard:   Running (PID {})",
            v.shard_pid.unwrap_or(0)
        ));
    } else {
        r.line("  ⚫ Shard:   Not running");
        r.info("Block-shard serving is opt-in — enable with: kwaainet start --daemon --shard");
        r.info("Or persist it: kwaainet config set contribute.shards true");
    }

    if let Some(s) = &v.storage {
        r.blank();
        if s.running {
            r.line(format!(
                "  🟢 Storage: Running (PID {}, port {})",
                s.pid, s.port
            ));
        } else {
            r.line("  🔴 Storage: Not running");
            r.info("Restart node: kwaainet stop && kwaainet start --daemon");
        }
    }

    r.separator();
    r
}

pub async fn status(json: bool) -> Result<()> {
    let mgr = DaemonManager::new();
    let status = mgr.get_status();
    let shard_mgr = ShardManager::new();

    let mut view = StatusView {
        running: status.running,
        pid: status.pid,
        uptime_secs: status.uptime_secs,
        cpu_percent: status.cpu_percent,
        memory_mb: status.memory_mb,
        shard_running: shard_mgr.is_running(),
        shard_pid: shard_mgr.read_pid(),
        storage: None,
    };

    if json {
        println!("{}", render_status_json(&view));
        return Ok(());
    }

    // Show storage API status (only when storage is configured)
    let storage_mgr = StorageApiManager::new();
    let cfg = KwaaiNetConfig::load_or_create().unwrap_or_default();
    if cfg.storage.is_some() {
        view.storage = Some(StorageLine {
            running: storage_mgr.is_running(),
            pid: storage_mgr.read_pid().unwrap_or(0),
            port: cfg.vpk_local_port.unwrap_or(7432),
        });
    }
    render_status_text(&view).emit();
    Ok(())
}

// ---------------------------------------------------------------------------
// node-health
// ---------------------------------------------------------------------------

/// Everything `kwaainet node-health` prints.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeHealthView {
    pub daemon_running: bool,
    /// Our peer id and live connection count, or `None` when the p2p node
    /// could not be reached.
    pub p2p: Option<(String, usize)>,
    pub ollama_port: u16,
    /// Models Ollama reported, or `None` when it could not be reached.
    pub ollama_models: Option<usize>,
    pub ollama_manage: bool,
}

pub fn render_node_health(v: &NodeHealthView) -> Report {
    let mut r = Report::new();
    r.box_header("🩺 Node Health");

    r.line(format!(
        "  kwaainet daemon : {}",
        if v.daemon_running {
            "✅ running"
        } else {
            "❌ stopped"
        }
    ));

    match &v.p2p {
        Some((peer_id, peer_count)) => {
            r.line("  p2p node        : ✅ running");
            r.line(format!("  peer ID         : {}", peer_id));
            r.line(format!("  connected peers : {}", peer_count));
        }
        None => r.line("  p2p node        : ❌ unreachable"),
    }

    match v.ollama_models {
        Some(model_count) => r.line(format!(
            "  Ollama (:{})    : ✅ running ({} model(s) loaded)",
            v.ollama_port, model_count
        )),
        None => r.line(format!("  Ollama (:{})    : ❌ unreachable", v.ollama_port)),
    }

    r.line(format!(
        "  ollama_manage   : {}",
        if v.ollama_manage {
            "enabled"
        } else {
            "disabled"
        }
    ));
    r.separator();
    r
}

/// Ollama's `/api/tags`: the number of models it lists, or `None` when it
/// does not answer.
async fn ollama_model_count(port: u16) -> Option<usize> {
    let ollama_url = format!("http://localhost:{}/api/tags", port);
    let resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_default()
        .get(&ollama_url)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    Some(body["models"].as_array().map(|a| a.len()).unwrap_or(0))
}

pub async fn node_health() -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let mgr = DaemonManager::new();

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

    let view = NodeHealthView {
        daemon_running: mgr.is_running(),
        p2p: p2p_status.ok(),
        ollama_port: cfg.ollama_port,
        ollama_models: ollama_model_count(cfg.ollama_port).await,
        ollama_manage: cfg.ollama_manage,
    };
    render_node_health(&view).emit();
    Ok(())
}
