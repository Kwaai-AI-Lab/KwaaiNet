//! The commands' side of the node's `Daemon` service: ask the running node
//! to stop, to reload `config.yaml`, or what its workers are doing, and word
//! the answers.
//!
//! An older node that does not know the service answers `UNIMPLEMENTED`,
//! which `kwaai_rpc` turns into its "update and restart the node" error;
//! nothing here checks versions of its own.

use crate::daemon::DaemonManager;
use crate::display::{print_info, print_success, print_warning};
use kwaai_daemon::control::{DaemonStatus, ReloadFailure, Reloaded, WorkerState};
use kwaai_daemon::grpc::{pb, reload_failure, DaemonClient};
use kwaai_daemon::supervisor::{FailureKind, WorkerAction};

/// Why a reload did not happen.
#[derive(Debug)]
pub enum ReloadError {
    /// The node could not be asked, or answered with some other error.
    Rpc(kwaai_rpc::Error),
    /// The node read the file and refused it; it keeps its running config.
    Refused(ReloadFailure),
}

impl std::fmt::Display for ReloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(e) => e.fmt(f),
            Self::Refused(why) => write!(
                f,
                "the running node refused the file and keeps its running config: {why}"
            ),
        }
    }
}

impl std::error::Error for ReloadError {}

async fn client() -> Result<DaemonClient<kwaai_rpc::Connection>, kwaai_rpc::Error> {
    let conn = kwaai_rpc::connect(&crate::config::run_dir()).await?;
    Ok(DaemonClient::new(conn))
}

/// The running node's process and workers.
pub async fn status() -> Result<DaemonStatus, kwaai_rpc::Error> {
    let reply = client()
        .await?
        .status(pb::StatusRequest {})
        .await
        .map_err(kwaai_rpc::Error::from)?;
    Ok(reply.into_inner().into())
}

/// Ask the running node to stop cleanly. Returns once it has begun to.
pub async fn shutdown() -> Result<(), kwaai_rpc::Error> {
    client()
        .await?
        .shutdown(pb::ShutdownRequest {})
        .await
        .map_err(kwaai_rpc::Error::from)?;
    Ok(())
}

/// Ask the running node to re-read `config.yaml`.
pub async fn reload() -> Result<Reloaded, ReloadError> {
    let mut client = client().await.map_err(ReloadError::Rpc)?;
    match client.reload_config(pb::ReloadConfigRequest {}).await {
        Ok(reply) => Ok(reply.into_inner().into()),
        Err(status) => Err(match reload_failure(&status) {
            Some(why) => ReloadError::Refused(why),
            None => ReloadError::Rpc(status.into()),
        }),
    }
}

/// After a command has changed `config.yaml`: ask a running node to take it,
/// and say what it did. Quiet when no node is running, and inside the node
/// itself, whose own writes reach its config without a reload. With `json`
/// the command's report owns stdout, so anything said goes to stderr.
pub async fn reload_after_edit(json: bool) {
    if kwaai_config::store::installed().is_some() || !DaemonManager::new().is_running() {
        return;
    }
    let say = |line: String| {
        if json {
            eprintln!("{line}");
        } else {
            print_info(&line);
        }
    };
    match reload().await {
        Ok(r) => {
            if json {
                return;
            }
            describe_reload(&r);
        }
        Err(ReloadError::Rpc(kwaai_rpc::Error::NotRunning)) => {}
        Err(e) => {
            if json {
                eprintln!("warning: {e}");
            } else {
                print_warning(&e.to_string());
            }
            say(
                "config.yaml is saved; the node picks it up when it restarts: kwaainet restart"
                    .into(),
            );
        }
    }
}

/// What a reload did, in words.
pub fn describe_reload(r: &Reloaded) {
    let live: Vec<&String> = r
        .changed
        .iter()
        .filter(|k| !r.restart_required.contains(k))
        .collect();
    if !live.is_empty() {
        print_success(&format!(
            "The running node applied: {}",
            live.iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for w in &r.workers {
        let did = match w.action {
            WorkerAction::Started => "started",
            WorkerAction::Stopped => "stopped",
            WorkerAction::Restarted => "restarted",
        };
        print_success(&format!("{}: {did}", w.name));
    }
    if !r.restart_required.is_empty() {
        print_info(&format!(
            "Needs a restart to take effect: {} (kwaainet restart)",
            r.restart_required.join(", ")
        ));
    }
}

/// One worker's state in a word, for `status`.
pub fn state_word(state: &WorkerState) -> &'static str {
    match state {
        WorkerState::Running { .. } => "running",
        WorkerState::Starting { .. } => "starting",
        WorkerState::Off { .. } => "off",
        WorkerState::Failing { .. } => "failing",
    }
}

/// The workers, one line each, for `kwaainet status`.
pub fn print_workers(status: &DaemonStatus) {
    // Room for the longest name and its colon.
    let width = status
        .workers
        .iter()
        .map(|w| w.name.len() + 1)
        .max()
        .unwrap_or(0);
    for w in &status.workers {
        let name = format!("{}:", w.name);
        let line = match &w.state {
            WorkerState::Running { pid } => format!("🟢 {name:width$}  running (PID {pid})"),
            WorkerState::Starting { pid: Some(pid) } => {
                format!("🟡 {name:width$}  starting (PID {pid})")
            }
            WorkerState::Starting { pid: None } => format!("🟡 {name:width$}  starting"),
            WorkerState::Off { reason } => format!("⚫ {name:width$}  off — {reason}"),
            WorkerState::Failing {
                failure,
                failures,
                retry_in,
                ..
            } => {
                let what = match failure.kind {
                    FailureKind::Spawn => "could not start",
                    FailureKind::Exited => "exited",
                };
                let when = if retry_in.is_zero() {
                    "retrying now".to_string()
                } else {
                    format!("retry in {}s", retry_in.as_secs().max(1))
                };
                format!(
                    "🔴 {name:width$}  failing ({what}, {failures}× in a row; {when}) — {}",
                    failure.detail
                )
            }
        };
        println!("  {line}");
    }
    if !status.restart_pending.is_empty() {
        println!();
        print_info(&format!(
            "Changed in config.yaml, waiting for a restart: {}",
            status.restart_pending.join(", ")
        ));
    }
}

/// The workers for `status --json`.
#[derive(serde::Serialize)]
pub struct WorkerJson {
    pub name: String,
    /// `running`, `starting`, `off` or `failing`.
    pub state: &'static str,
    pub pid: Option<u32>,
    /// Off: why. Failing: what went wrong last.
    pub reason: Option<String>,
    /// Failing: `spawn` or `exited`.
    pub failure: Option<&'static str>,
    pub failures: Option<u32>,
    pub retry_in_secs: Option<u64>,
}

pub fn workers_json(status: &DaemonStatus) -> Vec<WorkerJson> {
    status
        .workers
        .iter()
        .map(|w| {
            let mut j = WorkerJson {
                name: w.name.clone(),
                state: state_word(&w.state),
                pid: None,
                reason: None,
                failure: None,
                failures: None,
                retry_in_secs: None,
            };
            match &w.state {
                WorkerState::Running { pid } => j.pid = Some(*pid),
                WorkerState::Starting { pid } => j.pid = *pid,
                WorkerState::Off { reason } => j.reason = Some(reason.clone()),
                WorkerState::Failing {
                    failure,
                    failures,
                    pid,
                    retry_in,
                } => {
                    j.pid = *pid;
                    j.reason = Some(failure.detail.clone());
                    j.failure = Some(match failure.kind {
                        FailureKind::Spawn => "spawn",
                        FailureKind::Exited => "exited",
                    });
                    j.failures = Some(*failures);
                    j.retry_in_secs = Some(retry_in.as_secs());
                }
            }
            j
        })
        .collect()
}
