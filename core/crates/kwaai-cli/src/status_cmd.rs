//! `kwaainet status`, `kwaainet node-health` and `kwaainet health-status`.
//!
//! Each command gathers its facts into a view and renders the view into a
//! [`Report`]. The renderers are pure, so the characterization tests in
//! [`crate::golden`] can pin their output for fixed inputs whatever the
//! facts are gathered from.
//!
//! The daemon's own facts come from its gRPC `Status` and `Network` ops
//! ([`crate::rpc_client`]); the shard and storage children are still read
//! from their PID files, which the daemon does not report on.

use anyhow::Result;

use crate::config::KwaaiNetConfig;
use crate::daemon::{DaemonManager, ShardManager, StorageApiManager};
use crate::display::*;
use crate::rpc_client::{fail, RpcClient, RpcError};
use kwaai_rpc::v1::{NetworkUpdate, StatusReply};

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

/// The daemon's half of the view, from its `StatusReply` (`None`: no daemon).
///
/// Fields an older daemon does not send read as unknown — no pid, no CPU or
/// memory — rather than as zero.
pub fn status_view_from_reply(reply: Option<&StatusReply>) -> StatusView {
    let Some(reply) = reply else {
        return StatusView::default();
    };
    StatusView {
        running: true,
        pid: (reply.pid != 0).then_some(reply.pid),
        uptime_secs: Some(reply.uptime_secs),
        cpu_percent: reply.resources.as_ref().map(|r| r.cpu_percent),
        memory_mb: reply.resources.as_ref().map(|r| r.memory_mb),
        ..StatusView::default()
    }
}

/// The daemon's `StatusReply`, or `None` when no daemon is running. Any other
/// failure — a rejected token above all — is the command's error.
async fn daemon_status() -> Result<Option<StatusReply>> {
    let reply = async {
        let mut client = RpcClient::connect().await?;
        client.status().await
    }
    .await;
    match reply {
        Ok(r) => Ok(Some(r)),
        Err(RpcError::NotRunning) => Ok(None),
        Err(e) => Err(fail(e)),
    }
}

pub async fn status(json: bool) -> Result<()> {
    let shard_mgr = ShardManager::new();
    let mut view = status_view_from_reply(daemon_status().await?.as_ref());
    view.shard_running = shard_mgr.is_running();
    view.shard_pid = shard_mgr.read_pid();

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

/// node-health's p2p line from the daemon's `NetworkUpdate`: our peer id and
/// the live connection count.
///
/// The id is printed as hex of the peer id's bytes, which is how the control
/// socket's IDENTIFY reported it and so how node-health has always shown it.
/// An id that does not parse is shown as sent.
pub fn node_health_p2p(update: &NetworkUpdate) -> (String, usize) {
    let id = update
        .self_status
        .as_ref()
        .map(|s| s.peer_id.as_str())
        .unwrap_or_default();
    let shown = id
        .parse::<libp2p::PeerId>()
        .map(|p| hex::encode(p.to_bytes()))
        .unwrap_or_else(|_| id.to_string());
    (shown, update.connected.len())
}

pub async fn node_health() -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let mgr = DaemonManager::new();

    // p2p node — the daemon's view of its own swarm. A rejected token still
    // renders the report, then fails the command.
    let network = async {
        let mut client = RpcClient::connect().await?;
        client.network().await
    }
    .await;
    let (p2p, auth_failure) = match network {
        Ok(update) => (Some(node_health_p2p(&update)), None),
        Err(e @ RpcError::Auth(_)) => (None, Some(e)),
        Err(_) => (None, None),
    };

    let view = NodeHealthView {
        daemon_running: mgr.is_running(),
        p2p,
        ollama_port: cfg.ollama_port,
        ollama_models: ollama_model_count(cfg.ollama_port).await,
        ollama_manage: cfg.ollama_manage,
    };
    render_node_health(&view).emit();
    match auth_failure {
        Some(e) => Err(fail(e)),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// health-status
// ---------------------------------------------------------------------------

/// Everything `kwaainet health-status` prints: the node's health as its gRPC
/// `Status` reports it, and whether health monitoring is enabled in config.
#[derive(Debug, Clone, PartialEq)]
pub struct HealthStatusView {
    pub uptime_secs: u64,
    pub shard_ready: bool,
    pub peer_count: u32,
    pub bootstrap_reachable: u32,
    pub bootstrap_total: u32,
    /// `None` from a daemon that predates `resources`, or could not sample.
    pub cpu_percent: Option<f32>,
    pub memory_mb: Option<f64>,
    /// `health_monitoring.enabled` in config.yaml.
    pub monitoring_enabled: bool,
}

/// The view from the daemon's `StatusReply`. CPU and memory are read exactly
/// as `status` reads them ([`status_view_from_reply`]): unknown, not zero,
/// from a daemon that does not send them.
pub fn health_status_view(reply: &StatusReply, monitoring_enabled: bool) -> HealthStatusView {
    let status = status_view_from_reply(Some(reply));
    HealthStatusView {
        uptime_secs: reply.uptime_secs,
        shard_ready: reply.shard_ready,
        peer_count: reply.peer_count,
        bootstrap_reachable: reply.bootstrap_reachable,
        bootstrap_total: reply.bootstrap_total,
        cpu_percent: status.cpu_percent,
        memory_mb: status.memory_mb,
        monitoring_enabled,
    }
}

pub fn render_health_status(v: &HealthStatusView) -> Report {
    let mut r = Report::new();
    r.box_header("📊 Health Status");
    r.line(format!("  Uptime:      {}", format_uptime(v.uptime_secs)));
    r.line(format!(
        "  Shard:       {}",
        if v.shard_ready {
            "✅ ready"
        } else {
            "⚫ not ready"
        }
    ));
    r.line(format!("  Peers:       {}", v.peer_count));
    // `bootstrap_total` 0 means the daemon could not derive any bootstrap
    // peer id (or predates the field): unknowable, not healthy.
    if v.bootstrap_total == 0 {
        r.line("  Bootstrap:   unknown (no bootstrap peer ids)");
    } else {
        let mark = if v.bootstrap_reachable == 0 {
            "❌"
        } else {
            "✅"
        };
        r.line(format!(
            "  Bootstrap:   {mark} {}/{} reachable",
            v.bootstrap_reachable, v.bootstrap_total
        ));
    }
    r.line(format!(
        "  CPU:         {}",
        v.cpu_percent
            .map(|c| format!("{c:.1}%"))
            .unwrap_or_else(|| "n/a".to_string())
    ));
    r.line(format!(
        "  Memory:      {}",
        v.memory_mb
            .map(|m| format!("{m:.0} MB"))
            .unwrap_or_else(|| "n/a".to_string())
    ));
    r.blank();
    r.line(format!(
        "  Health monitoring: {}",
        if v.monitoring_enabled {
            "enabled"
        } else {
            "disabled"
        }
    ));
    r.separator();
    r
}

/// `kwaainet health-status`: the running node's health from its gRPC
/// `Status`. With no daemon it fails like every other gRPC command.
pub async fn health_status() -> Result<()> {
    let reply = async {
        let mut client = RpcClient::connect().await?;
        client.status().await
    }
    .await
    .map_err(fail)?;
    let cfg = KwaaiNetConfig::load_or_create()?;
    render_health_status(&health_status_view(&reply, cfg.health_monitoring.enabled)).emit();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kwaai_rpc::v1::ProcessResources;

    fn reply() -> StatusReply {
        StatusReply {
            uptime_secs: 90_061,
            shard_ready: true,
            peer_count: 7,
            bootstrap_total: 3,
            bootstrap_reachable: 2,
            resources: Some(ProcessResources {
                cpu_percent: 12.345,
                memory_mb: 512.4,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn health_status_view_takes_every_field_from_the_reply() {
        let v = health_status_view(&reply(), true);
        assert_eq!(
            v,
            HealthStatusView {
                uptime_secs: 90_061,
                shard_ready: true,
                peer_count: 7,
                bootstrap_reachable: 2,
                bootstrap_total: 3,
                cpu_percent: Some(12.345),
                memory_mb: Some(512.4),
                monitoring_enabled: true,
            }
        );
        assert!(!health_status_view(&reply(), false).monitoring_enabled);
    }

    /// A daemon that predates `resources` and the bootstrap fields: CPU and
    /// memory read as unknown, not zero.
    #[test]
    fn health_status_view_of_an_older_daemon_reads_unknown_not_zero() {
        let v = health_status_view(
            &StatusReply {
                uptime_secs: 5,
                ..Default::default()
            },
            false,
        );
        assert_eq!(v.cpu_percent, None);
        assert_eq!(v.memory_mb, None);
        assert_eq!((v.bootstrap_reachable, v.bootstrap_total), (0, 0));
        assert!(!v.shard_ready);
    }

    #[test]
    fn render_health_status_shows_every_field() {
        let text = render_health_status(&health_status_view(&reply(), true)).transcript();
        for line in [
            "📊 Health Status",
            "  Uptime:      1d 1h 1m 1s\n",
            "  Shard:       ✅ ready\n",
            "  Peers:       7\n",
            "  Bootstrap:   ✅ 2/3 reachable\n",
            "  CPU:         12.3%\n",
            "  Memory:      512 MB\n",
            "  Health monitoring: enabled\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in:\n{text}");
        }
    }

    #[test]
    fn render_health_status_marks_down_unknown_and_disabled() {
        let mut v = health_status_view(&reply(), false);
        v.shard_ready = false;
        v.bootstrap_reachable = 0;
        let text = render_health_status(&v).transcript();
        assert!(text.contains("  Shard:       ⚫ not ready\n"), "{text}");
        assert!(text.contains("  Bootstrap:   ❌ 0/3 reachable\n"), "{text}");
        assert!(text.contains("  Health monitoring: disabled\n"), "{text}");

        v.bootstrap_total = 0;
        v.cpu_percent = None;
        v.memory_mb = None;
        let text = render_health_status(&v).transcript();
        assert!(
            text.contains("  Bootstrap:   unknown (no bootstrap peer ids)\n"),
            "{text}"
        );
        assert!(text.contains("  CPU:         n/a\n"), "{text}");
        assert!(text.contains("  Memory:      n/a\n"), "{text}");
    }
}
