//! Carries gRPC between local programs and the daemon: sockets, token, connections.
//!
//! It knows no domain. Start-up creates each domain, wraps it in that
//! domain's gRPC adapter, and hands the resulting `tonic` service to
//! [`Server`]; a command calls [`connect`] and gives the connection to the
//! domain's generated client.
//!
//! ## Server, inside the daemon
//!
//! ```ignore
//! let handle = kwaai_rpc::Server::new(run_dir)
//!     .tcp_port(port, explicit)
//!     .add_service(SomeDomainServer::new(domain))
//!     .spawn()?;
//! // Serving until `handle` is dropped.
//! ```
//!
//! Every service gets the same token check ([`auth`]). A service or method
//! that was not added answers `UNIMPLEMENTED`.
//!
//! ## Client, a local program
//!
//! ```ignore
//! let conn = kwaai_rpc::connect(&run_dir).await?;      // Error::NotRunning
//! let mut client = SomeDomainClient::new(conn);
//! client.call(req).await.map_err(kwaai_rpc::Error::from)?; // Error::NodeTooOld
//! ```
//!
//! ## The one exception
//!
//! [`v1`] is the old `Session` service from `proto/kwaai.proto`. It stays here
//! because existing clients and `gui-protoc` read the file from this path; the
//! code that answers it lives with the start-up code, in `kwaainet`.

/// Generated protobuf + tonic code for the `kwaai.v1` package, the `Session`
/// service that predates per-domain services.
///
/// Re-exported under `v1` so callers write `kwaai_rpc::v1::ChatMessage`
/// rather than the (longer, less discoverable) `kwaai_rpc::kwaai::v1::…`
/// path that prost would otherwise emit.
pub mod v1 {
    tonic::include_proto!("kwaai.v1");
}

/// Bearer-token auth shared by the daemon and its Rust clients.
pub mod auth;

/// Finding the running node and connecting to it.
pub mod client;

/// Dual-stack binds for the node's own local servers, and serving web routers
/// on them.
pub mod net;

/// Serving the services start-up hands over.
pub mod server;

pub use client::{connect, Connection, Error};
pub use server::{
    port_file, resolve_tcp_port, socket_path, Server, ServerHandle, DEFAULT_TCP_PORT, PORT_ENV,
};

// Re-export tonic so downstream crates don't have to add their own
// dependency on the exact tonic version we generated against. This keeps
// the wire types and the transport pinned together.
pub use tonic;

// And prost, so a caller can measure a message's encoded size on the same line.
pub use prost;
