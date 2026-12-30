//! Every CLI command that changes config.yaml goes through here (#316 T4).
//!
//! * **A node is running** — the edit goes to the daemon as `config_set`.
//!   The daemon validates it, writes the file atomically, swaps its
//!   snapshot, and says which keys need a restart. Writing the file from
//!   here instead would change it behind the daemon's back: the change would
//!   silently do nothing until the next restart, and could race the
//!   daemon's own writes.
//! * **No node is running** — the edit is applied to the file directly,
//!   with the same validation and the same set/unset handling
//!   ([`crate::config_edit`]).
//! * **A node is running that predates the config ops** — the command
//!   refuses and says to stop the node first. It never falls back to a
//!   direct write while a daemon holds the home.
//!
//! "Running" is the instance lock a node holds for its whole life (so it is
//! right with no PID file), or a live PID in the PID file.

use anyhow::Result;
use kwaai_rpc::v1::error::Code;

use crate::config::KwaaiNetConfig;
use crate::config_edit::{self, Edit};
use crate::display::*;
use crate::rpc_client::{RpcClient, RpcError};

/// Where an edit was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The running daemon applied it (`config_set`).
    Daemon,
    /// No node was running; the file was edited directly.
    File,
}

/// What a config write did.
#[derive(Debug, Clone)]
pub struct Written {
    pub via: Via,
    /// Keys whose value in the file changed.
    pub changed: Vec<String>,
    /// Keys from `changed` the running node picks up only on restart.
    /// Always empty for [`Via::File`]: there is no running node.
    pub restart_required: Vec<String>,
}

impl Written {
    /// Tell the operator when the change takes effect.
    pub fn report(&self) {
        match self.via {
            Via::File => {
                if !self.changed.is_empty() {
                    print_info("No node is running — the change applies when it starts.");
                }
            }
            Via::Daemon if self.changed.is_empty() => {
                print_info("Nothing changed — config.yaml already had that value.");
            }
            Via::Daemon if self.restart_required.is_empty() => {
                print_success("Applied to the running node — takes effect from its next run.");
            }
            Via::Daemon => {
                print_warning(&format!(
                    "Saved. The running node uses it after a restart: {}",
                    self.restart_required.join(", ")
                ));
                print_info("Restart to apply: kwaainet restart");
            }
        }
    }
}

/// Message for a running node that cannot take config changes live.
const OLD_DAEMON: &str = "the running node predates live config changes and config.yaml \
     was left unchanged — stop it first (kwaainet stop), make the change, then start it again";

/// Is a node running on this KWAAINET_HOME?
pub fn node_running() -> bool {
    let mgr = crate::daemon::DaemonManager::new();
    // Taking the lock succeeds only when no node holds it; release it at
    // once so a `start` racing this command is not refused.
    let lock_held = matches!(mgr.acquire_instance_lock(), Ok(None));
    lock_held || mgr.is_running()
}

/// Apply `edit`: through the daemon when one is running, else to the file.
pub async fn write(edit: Edit) -> Result<Written> {
    if node_running() {
        return via_daemon(&edit).await;
    }
    via_file(&edit)
}

/// Apply whatever `mutate` does to the loaded config, as an edit of only
/// the keys it changed. For writers with structured values `config set`
/// has no key for.
pub async fn mutate(mutate: impl FnOnce(&mut KwaaiNetConfig) -> Result<()>) -> Result<Written> {
    let doc = config_edit::read_doc(&crate::config::config_file())?;
    let edit = config_edit::edit_from_mutation(&doc, mutate)?;
    write(edit).await
}

/// Persist `start`'s network-map choice: `model`, `model_dht_prefix` and
/// `model_repository`, and only those of them that changed. Called once
/// `start` knows no node is running, so it edits the file directly — a
/// refused start must never reach here.
pub fn save_map_model(
    model: String,
    dht_prefix: Option<String>,
    repository: Option<String>,
) -> Result<Written> {
    let doc = config_edit::read_doc(&crate::config::config_file())?;
    let edit = config_edit::edit_from_mutation(&doc, |c| {
        c.model = model;
        c.model_dht_prefix = dht_prefix;
        c.model_repository = repository;
        Ok(())
    })?;
    via_file(&edit)
}

/// The file path, for when the caller already knows no node is running.
pub fn via_file(edit: &Edit) -> Result<Written> {
    let guard = crate::config_live::write_lock();
    let applied = config_edit::apply_to_file(&crate::config::config_file(), edit, &guard)?;
    Ok(Written {
        via: Via::File,
        changed: applied.changed,
        restart_required: Vec::new(),
    })
}

async fn via_daemon(edit: &Edit) -> Result<Written> {
    let req = kwaai_rpc::v1::ConfigSetRequest {
        entries: edit
            .entries
            .iter()
            .map(|(key, value)| kwaai_rpc::v1::ConfigEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
        document: match &edit.document {
            Some(doc) => serde_yaml::to_string(doc)?,
            None => String::new(),
        },
        unset: edit.unset.clone(),
    };
    let result = async {
        let mut client = RpcClient::connect().await?;
        client.config_set(req).await
    }
    .await;
    match result {
        Ok(change) => Ok(Written {
            via: Via::Daemon,
            changed: change.changed,
            restart_required: change.restart_required,
        }),
        Err(e) => Err(daemon_error(e)),
    }
}

/// The command's error for a failed `config_set`.
fn daemon_error(e: RpcError) -> anyhow::Error {
    match e {
        // An older daemon drops the unknown oneof arm and sees an empty
        // frame (the client reports that as TooOld); a future one may say
        // UNIMPLEMENTED outright.
        RpcError::TooOld => anyhow::anyhow!(OLD_DAEMON),
        RpcError::Op { code, message }
            if code == Code::Unimplemented
                || (code == Code::InvalidArgument && message.contains("missing body")) =>
        {
            anyhow::anyhow!(OLD_DAEMON)
        }
        RpcError::Op {
            code: Code::InvalidArgument,
            message,
        } => anyhow::anyhow!("invalid config change, config.yaml unchanged: {message}"),
        // A node holds the home but its control surface did not answer:
        // still starting, or wedged. Writing the file now would be the
        // behind-its-back write this module exists to prevent.
        RpcError::NotRunning => anyhow::anyhow!(
            "a node is running on this KWAAINET_HOME but did not answer, and config.yaml \
             was left unchanged — wait for it to finish starting, or stop it first \
             (kwaainet stop)"
        ),
        other => crate::rpc_client::fail(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(code: Code, message: &str) -> RpcError {
        RpcError::Op {
            code,
            message: message.into(),
        }
    }

    /// What a daemon from before these ops answers: prost drops the unknown
    /// oneof arm, so the frame arrives with no body.
    #[test]
    fn an_old_daemon_is_refused_with_stop_it_first() {
        for e in [
            op(Code::InvalidArgument, "ClientFrame missing body"),
            op(Code::Unimplemented, "not here"),
            RpcError::TooOld,
        ] {
            let msg = daemon_error(e).to_string();
            assert!(msg.contains("predates live config changes"), "{msg}");
            assert!(msg.contains("config.yaml was left unchanged"), "{msg}");
            assert!(msg.contains("kwaainet stop"), "{msg}");
        }
    }

    #[test]
    fn a_rejected_value_says_the_file_is_unchanged() {
        let msg = daemon_error(op(
            Code::InvalidArgument,
            "max_connections: max_connections must be at least 8",
        ))
        .to_string();
        assert_eq!(
            msg,
            "invalid config change, config.yaml unchanged: max_connections: max_connections must be at least 8"
        );
    }

    #[test]
    fn a_node_that_does_not_answer_is_not_written_behind() {
        let msg = daemon_error(RpcError::NotRunning).to_string();
        assert!(msg.contains("did not answer"), "{msg}");
        assert!(msg.contains("left unchanged"), "{msg}");
    }

    #[test]
    fn other_failures_pass_through() {
        let msg = daemon_error(op(Code::Internal, "disk full")).to_string();
        assert!(
            msg.contains("INTERNAL") && msg.contains("disk full"),
            "{msg}"
        );
    }
}
