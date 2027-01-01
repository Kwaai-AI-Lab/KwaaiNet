//! The running node's control: what the `Daemon` service answers, and what
//! SIGHUP runs.
//!
//! [`DaemonApi`] is the interface, in plain types; [`Control`] implements it
//! over the node's config store and its [`Supervisor`]. The gRPC adapter in
//! [`crate::grpc`] only converts messages. A reload is one function,
//! [`Control::reload`], whether a signal or a request asked for it.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{watch, Notify};
use tracing::info;

use kwaai_config::store::{ConfigStore, ReloadError};

use crate::supervisor::{
    Failure, Supervisor, WorkerAction, WorkerState as SupervisedState, Workers,
};

/// The node's process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub version: String,
    /// Unix seconds.
    pub started_at: u64,
    pub uptime: Duration,
}

/// Where one worker is, as the `Daemon` service reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerState {
    /// Started and ready.
    Running { pid: u32 },
    /// Started, or waiting to start, and not ready yet.
    Starting { pid: Option<u32> },
    /// Not running, and why.
    Off { reason: String },
    /// It could not start or it exited, `failures` times in a row, and is
    /// retried after `retry_in` (zero while a retry is under way).
    Failing {
        failure: Failure,
        failures: u32,
        pid: Option<u32>,
        retry_in: Duration,
    },
}

/// One worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerInfo {
    pub name: String,
    pub state: WorkerState,
}

/// The process and its workers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStatus {
    pub process: ProcessInfo,
    pub workers: Vec<WorkerInfo>,
    /// Keys whose value in `config.yaml` waits for a restart.
    pub restart_pending: Vec<String>,
}

/// One worker a reload started, stopped or restarted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerChange {
    pub name: String,
    pub action: WorkerAction,
}

/// What a reload took.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reloaded {
    /// Keys whose value in the file differs from what the node last read.
    pub changed: Vec<String>,
    /// The part of `changed` the node only picks up on a restart.
    pub restart_required: Vec<String>,
    /// Every key now waiting for a restart, from this reload or an earlier one.
    pub restart_pending: Vec<String>,
    /// Workers the reload started, stopped or restarted.
    pub workers: Vec<WorkerChange>,
}

/// One thing wrong with a key in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The dotted key, or empty for the file as a whole.
    pub key: String,
    pub message: String,
}

/// Why a reload kept the running config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadFailure {
    /// The file could not be read.
    Unreadable { path: String, message: String },
    /// The file does not parse or does not pass the check.
    Invalid {
        path: String,
        problems: Vec<Problem>,
    },
}

impl std::fmt::Display for ReloadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable { path, message } => {
                write!(f, "{path} could not be read: {message}")
            }
            Self::Invalid { path, problems } => {
                write!(f, "{path} is not valid")?;
                for p in problems {
                    match p.key.as_str() {
                        "" => write!(f, "\n  {}", p.message)?,
                        key => write!(f, "\n  {key}: {}", p.message)?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ReloadFailure {}

impl From<ReloadError> for ReloadFailure {
    fn from(e: ReloadError) -> Self {
        match e {
            ReloadError::Unreadable { path, message } => Self::Unreadable {
                path: path.display().to_string(),
                message,
            },
            ReloadError::Invalid { path, problems } => Self::Invalid {
                path: path.display().to_string(),
                problems: problems
                    .into_iter()
                    .map(|p| Problem {
                        key: p.key,
                        message: p.message,
                    })
                    .collect(),
            },
        }
    }
}

/// The node's control surface, in plain types. The gRPC adapter serves it;
/// nothing in it knows gRPC.
pub trait DaemonApi: Send + Sync + 'static {
    /// The node's version and PID.
    fn ping(&self) -> (String, u32);
    /// The process and each of its workers.
    fn status(&self) -> DaemonStatus;
    /// Begin the clean stop SIGTERM begins. Returns at once.
    fn shutdown(&self);
    /// Re-read `config.yaml`, take what a running node can, and start or stop
    /// any worker whose setting changed.
    fn reload_config(&self) -> Result<Reloaded, ReloadFailure>;
}

/// The running node's [`DaemonApi`].
pub struct Control {
    store: Arc<ConfigStore>,
    supervisor: Supervisor,
    started_at: SystemTime,
    started: Instant,
    shutdown: watch::Sender<bool>,
    reloaded: Notify,
}

impl Control {
    /// Control over the node whose config is `store`, able to run `workers`.
    /// Nothing starts until [`Control::start_workers`].
    pub fn new(store: Arc<ConfigStore>, workers: &dyn Workers) -> Self {
        Self {
            store,
            supervisor: Supervisor::new(workers),
            started_at: SystemTime::now(),
            started: Instant::now(),
            shutdown: watch::channel(false).0,
            reloaded: Notify::new(),
        }
    }

    /// Wait `wait` for the node before a worker that needs it is reported as
    /// failing ([`Supervisor::with_node_wait`]).
    pub fn with_node_wait(mut self, wait: std::time::Duration) -> Self {
        self.supervisor = self.supervisor.with_node_wait(wait);
        self
    }

    /// Start the workers the running config turns on. Needs a tokio runtime.
    pub fn start_workers(&self) {
        self.supervisor.start(&self.store.snapshot());
    }

    /// The node has bound its control socket, which workers register on.
    pub fn node_ready(&self) {
        self.supervisor.node_ready();
    }

    /// Stop every worker and wait for them to go.
    pub async fn stop_workers(&self) {
        self.supervisor.shutdown().await;
    }

    /// Re-read `config.yaml`: the one reload, for SIGHUP and `ReloadConfig`
    /// alike. A file that does not pass the check is refused, and the node
    /// keeps what it has. Either way the node's loop is told to re-announce
    /// ([`Control::reloaded`]).
    pub fn reload(&self) -> Result<Reloaded, ReloadFailure> {
        let result = self.store.reload();
        self.reloaded.notify_one();
        let change = result?;
        let workers = self
            .supervisor
            .reconcile(&self.store.snapshot(), &change.changed)
            .into_iter()
            .map(|c| WorkerChange {
                name: c.name.to_string(),
                action: c.action,
            })
            .collect();
        Ok(Reloaded {
            changed: change.changed,
            restart_required: change.restart_required,
            restart_pending: change.restart_pending,
            workers,
        })
    }

    /// Resolves after each [`Control::reload`], refused or not.
    pub async fn reloaded(&self) {
        self.reloaded.notified().await;
    }

    /// Resolves once a stop has been asked for ([`DaemonApi::shutdown`]).
    pub async fn shutdown_requested(&self) {
        let mut rx = self.shutdown.subscribe();
        // The sender lives in `self`, so the channel cannot close under us.
        let _ = rx.wait_for(|stop| *stop).await;
    }
}

impl DaemonApi for Control {
    fn ping(&self) -> (String, u32) {
        (
            crate::updater::CURRENT_VERSION.to_string(),
            std::process::id(),
        )
    }

    fn status(&self) -> DaemonStatus {
        let now = Instant::now();
        let workers = self
            .supervisor
            .status()
            .into_iter()
            .map(|w| WorkerInfo {
                name: w.name.to_string(),
                state: match w.state {
                    SupervisedState::Running { pid } => WorkerState::Running { pid },
                    SupervisedState::Starting { pid } => WorkerState::Starting { pid },
                    SupervisedState::Off { reason } => WorkerState::Off { reason },
                    SupervisedState::Failing {
                        failure,
                        failures,
                        pid,
                        retry_at,
                    } => WorkerState::Failing {
                        failure,
                        failures,
                        pid,
                        retry_in: retry_at
                            .map(|t| t.saturating_duration_since(now))
                            .unwrap_or_default(),
                    },
                },
            })
            .collect();
        DaemonStatus {
            process: ProcessInfo {
                pid: std::process::id(),
                version: crate::updater::CURRENT_VERSION.to_string(),
                started_at: self
                    .started_at
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                uptime: self.started.elapsed(),
            },
            workers,
            restart_pending: self.store.restart_pending(),
        }
    }

    fn shutdown(&self) {
        info!("Shutdown requested over the Daemon service");
        self.shutdown.send_replace(true);
    }

    fn reload_config(&self) -> Result<Reloaded, ReloadFailure> {
        self.reload()
    }
}
