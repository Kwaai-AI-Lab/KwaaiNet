//! The `Daemon` gRPC service (`proto/daemon.proto`): a thin adapter over
//! [`DaemonApi`], and the client-side conversions back to its plain types.
//!
//! Start-up hands [`service`] to the node's local server beside the other
//! services. A command connects however it connects, and gives the channel to
//! [`DaemonClient`]: the generated client takes any `tonic` channel.
//!
//! A refused reload is `FAILED_PRECONDITION` with an `ErrorInfo` in
//! [`ERROR_DOMAIN`] ([`REASON_CONFIG_INVALID`], [`REASON_CONFIG_UNREADABLE`])
//! and, for an invalid file, a `BadRequest` naming each key;
//! [`reload_failure`] reads them back. Nothing is decided from message text.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tonic::{Request, Response, Status};
use tonic_types::{ErrorDetails, StatusExt};

use crate::control::{
    DaemonApi, DaemonStatus, Problem, ProcessInfo, ReloadFailure, Reloaded, WorkerChange,
    WorkerInfo, WorkerState,
};
use crate::supervisor::{Failure, FailureKind, WorkerAction};

/// Generated protobuf and `tonic` code for `kwaai.daemon.v1`.
pub mod pb {
    tonic::include_proto!("kwaai.daemon.v1");
}

pub use pb::daemon_client::DaemonClient;
pub use pb::daemon_server::DaemonServer;

/// The `ErrorInfo` domain of this service's errors.
pub const ERROR_DOMAIN: &str = "kwaai.daemon";
/// `config.yaml` does not parse or does not pass the check.
pub const REASON_CONFIG_INVALID: &str = "CONFIG_INVALID";
/// `config.yaml` could not be read.
pub const REASON_CONFIG_UNREADABLE: &str = "CONFIG_UNREADABLE";

/// The `Daemon` service over `api`, ready to hand to the node's server.
pub fn service(api: Arc<dyn DaemonApi>) -> DaemonServer<Adapter> {
    DaemonServer::new(Adapter(api))
}

/// Converts between `kwaai.daemon.v1` messages and [`DaemonApi`].
pub struct Adapter(Arc<dyn DaemonApi>);

#[tonic::async_trait]
impl pb::daemon_server::Daemon for Adapter {
    async fn ping(&self, _: Request<pb::PingRequest>) -> Result<Response<pb::PingReply>, Status> {
        let (version, pid) = self.0.ping();
        Ok(Response::new(pb::PingReply { version, pid }))
    }

    async fn status(
        &self,
        _: Request<pb::StatusRequest>,
    ) -> Result<Response<pb::StatusReply>, Status> {
        Ok(Response::new(self.0.status().into()))
    }

    async fn shutdown(
        &self,
        _: Request<pb::ShutdownRequest>,
    ) -> Result<Response<pb::ShutdownReply>, Status> {
        self.0.shutdown();
        Ok(Response::new(pb::ShutdownReply {}))
    }

    async fn reload_config(
        &self,
        _: Request<pb::ReloadConfigRequest>,
    ) -> Result<Response<pb::ReloadConfigReply>, Status> {
        match self.0.reload_config() {
            Ok(r) => Ok(Response::new(r.into())),
            Err(f) => Err(reload_status(&f)),
        }
    }
}

/// The status a refused reload is sent as.
pub fn reload_status(failure: &ReloadFailure) -> Status {
    let (reason, path) = match failure {
        ReloadFailure::Unreadable { path, .. } => (REASON_CONFIG_UNREADABLE, path),
        ReloadFailure::Invalid { path, .. } => (REASON_CONFIG_INVALID, path),
    };
    let mut details = ErrorDetails::with_error_info(
        reason,
        ERROR_DOMAIN,
        HashMap::from([("path".to_string(), path.clone())]),
    );
    if let ReloadFailure::Invalid { problems, .. } = failure {
        for p in problems {
            details.add_bad_request_violation(&p.key, &p.message);
        }
    }
    let message = match failure {
        ReloadFailure::Unreadable { message, .. } => message.clone(),
        ReloadFailure::Invalid { .. } => "config.yaml is not valid".to_string(),
    };
    Status::with_error_details(tonic::Code::FailedPrecondition, message, details)
}

/// The refused reload a status carries, or `None` when it is some other error.
pub fn reload_failure(status: &Status) -> Option<ReloadFailure> {
    if status.code() != tonic::Code::FailedPrecondition {
        return None;
    }
    let details = status.get_error_details();
    let info = details.error_info().filter(|i| i.domain == ERROR_DOMAIN)?;
    let path = info.metadata.get("path").cloned().unwrap_or_default();
    match info.reason.as_str() {
        REASON_CONFIG_UNREADABLE => Some(ReloadFailure::Unreadable {
            path,
            message: status.message().to_string(),
        }),
        REASON_CONFIG_INVALID => Some(ReloadFailure::Invalid {
            path,
            problems: details
                .bad_request()
                .map(|b| {
                    b.field_violations
                        .iter()
                        .map(|v| Problem {
                            key: v.field.clone(),
                            message: v.description.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }),
        _ => None,
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl From<DaemonStatus> for pb::StatusReply {
    fn from(s: DaemonStatus) -> Self {
        Self {
            pid: s.process.pid,
            version: s.process.version,
            started_at: s.process.started_at,
            uptime_secs: s.process.uptime.as_secs(),
            workers: s.workers.into_iter().map(Into::into).collect(),
            restart_pending: s.restart_pending,
        }
    }
}

impl From<pb::StatusReply> for DaemonStatus {
    fn from(s: pb::StatusReply) -> Self {
        Self {
            process: ProcessInfo {
                pid: s.pid,
                version: s.version,
                started_at: s.started_at,
                uptime: Duration::from_secs(s.uptime_secs),
            },
            workers: s.workers.into_iter().map(Into::into).collect(),
            restart_pending: s.restart_pending,
        }
    }
}

impl From<WorkerInfo> for pb::Worker {
    fn from(w: WorkerInfo) -> Self {
        let mut out = pb::Worker {
            name: w.name,
            ..Default::default()
        };
        match w.state {
            WorkerState::Running { pid } => {
                out.set_state(pb::WorkerState::Running);
                out.pid = pid;
            }
            WorkerState::Starting { pid } => {
                out.set_state(pb::WorkerState::Starting);
                out.pid = pid.unwrap_or(0);
            }
            WorkerState::Off { reason } => {
                out.set_state(pb::WorkerState::Off);
                out.reason = reason;
            }
            WorkerState::Failing {
                failure,
                failures,
                pid,
                retry_in,
            } => {
                out.set_state(pb::WorkerState::Failing);
                out.set_failure(match failure.kind {
                    FailureKind::Spawn => pb::FailureKind::Spawn,
                    FailureKind::Exited => pb::FailureKind::Exited,
                });
                out.reason = failure.detail;
                out.failures = failures;
                out.pid = pid.unwrap_or(0);
                out.retry_in_ms = millis(retry_in);
            }
        }
        out
    }
}

impl From<pb::Worker> for WorkerInfo {
    fn from(w: pb::Worker) -> Self {
        let pid = (w.pid != 0).then_some(w.pid);
        let state = match w.state() {
            pb::WorkerState::Running => WorkerState::Running { pid: w.pid },
            pb::WorkerState::Starting => WorkerState::Starting { pid },
            pb::WorkerState::Failing => WorkerState::Failing {
                failure: Failure {
                    kind: match w.failure() {
                        pb::FailureKind::Spawn => FailureKind::Spawn,
                        // A kind a newer node added reads as the general case.
                        pb::FailureKind::Exited | pb::FailureKind::Unspecified => {
                            FailureKind::Exited
                        }
                    },
                    detail: w.reason.clone(),
                },
                failures: w.failures,
                pid,
                retry_in: Duration::from_millis(w.retry_in_ms),
            },
            // A state a newer node added reads as off, with its reason.
            pb::WorkerState::Off | pb::WorkerState::Unspecified => WorkerState::Off {
                reason: w.reason.clone(),
            },
        };
        Self {
            name: w.name,
            state,
        }
    }
}

impl From<Reloaded> for pb::ReloadConfigReply {
    fn from(r: Reloaded) -> Self {
        Self {
            changed: r.changed,
            restart_required: r.restart_required,
            restart_pending: r.restart_pending,
            workers: r
                .workers
                .into_iter()
                .map(|c| {
                    let mut out = pb::WorkerChange {
                        name: c.name,
                        ..Default::default()
                    };
                    out.set_action(match c.action {
                        WorkerAction::Started => pb::WorkerAction::Started,
                        WorkerAction::Stopped => pb::WorkerAction::Stopped,
                        WorkerAction::Restarted => pb::WorkerAction::Restarted,
                    });
                    out
                })
                .collect(),
        }
    }
}

impl From<pb::ReloadConfigReply> for Reloaded {
    fn from(r: pb::ReloadConfigReply) -> Self {
        Self {
            changed: r.changed,
            restart_required: r.restart_required,
            restart_pending: r.restart_pending,
            workers: r
                .workers
                .into_iter()
                .filter_map(|c| {
                    let action = match c.action() {
                        pb::WorkerAction::Started => WorkerAction::Started,
                        pb::WorkerAction::Stopped => WorkerAction::Stopped,
                        pb::WorkerAction::Restarted => WorkerAction::Restarted,
                        pb::WorkerAction::Unspecified => return None,
                    };
                    Some(WorkerChange {
                        name: c.name,
                        action,
                    })
                })
                .collect(),
        }
    }
}
