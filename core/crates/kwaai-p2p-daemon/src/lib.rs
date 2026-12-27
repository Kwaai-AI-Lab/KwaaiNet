//! The p2pd control protocol — both halves.
//!
//! This crate speaks the go-libp2p-daemon protobuf control protocol, in two
//! directions:
//!
//! - **Client** ([`P2PClient`], [`persistent`]) — what the node's supervised
//!   workers, `shard serve` and `storage serve`, use to serve traffic under the
//!   node's identity: identify, connect, list_peers and the
//!   persistent-connection unary sub-protocol; plus stream open / stream
//!   handlers for the parked `mux://` design.
//! - **Server** ([`ControlServer`]) — the node's own implementation of that same
//!   protocol, translating it into `kwaai_p2p::NetworkHandle` calls.
//!
//! This is a private worker protocol. Every other process talks to the node
//! over gRPC (`kwaai-rpc`).
//!
//! ## Architecture
//!
//! The control socket is IPC:
//! - **Windows**: TCP on loopback
//! - **Linux/macOS**: Unix domain sockets (`/tmp/name.sock`)
//!
//! ## Usage
//!
//! ```rust,no_run
//! use kwaai_p2p_daemon::{daemon_socket, P2PClient};
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Attach to the socket a running node serves.
//!     let mut client = P2PClient::connect(&daemon_socket()).await?;
//!
//!     let peer_id = client.identify().await?;
//!     println!("Our peer ID: {}", peer_id);
//!     Ok(())
//! }
//! ```

pub mod client;
pub mod error;
pub mod hello;
pub mod persistent;
pub mod protocol;
pub mod server;
pub mod stream;

pub use client::{P2PClient, P2PStream};
pub use error::{Error, Result};
pub use server::{daemon_socket, default_socket_addr, ControlServer};

// Re-export commonly used types
pub use protocol::p2pd;

/// Default socket name for IPC
#[cfg(windows)]
pub const DEFAULT_SOCKET_NAME: &str = "kwaai-p2pd";

#[cfg(unix)]
pub const DEFAULT_SOCKET_NAME: &str = "/tmp/kwaai-p2pd.sock";
