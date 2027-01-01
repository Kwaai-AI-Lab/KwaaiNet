//! Runs the node as a background process: start, stop, reload, update, and its worker processes.
//!
//! It knows no domain. Which workers a node runs, and what each one needs,
//! is the start-up code's to decide; this crate starts, watches and stops
//! them, and owns the node's own process: its PID file and instance lock,
//! its flags, its auto-start service and its updates.

// `new()` constructors here read the environment (`DaemonManager::new`
// creates the run directory) and should not gain a `Default` that does the
// same behind a trait.
#![allow(clippy::new_without_default)]

pub mod auto_update;
pub mod control;
pub mod daemon;
pub mod grpc;
pub mod service;
pub mod start_args;
pub mod supervisor;
pub mod updater;

pub use control::{Control, DaemonApi};
pub use start_args::StartOverrides;
