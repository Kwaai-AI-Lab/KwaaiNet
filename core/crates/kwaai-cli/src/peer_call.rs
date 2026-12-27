//! What the gRPC `peer_call` op may do on a client's behalf (#316, T5).
//!
//! `peer_call` lets a local client have the daemon send one unary request to a
//! remote peer. The call leaves with the node's identity and through the
//! node's own dialing, so it must not become a way around checks the daemon
//! applies to what it sends. The rule is an allowlist, not a denylist: a
//! protocol is reachable only once someone has decided it is safe to send with
//! arbitrary client-chosen bytes.
//!
//! # What may be targeted
//!
//! | protocol | used by | why it is safe |
//! | --- | --- | --- |
//! | [`STORAGE_PROTO`] | `vpk tenant`, `vpk bench`, rag → Eve | the Eve authorises every op itself (tenant ownership by caller id) |
//! | [`OLLAMA_PROXY_PROTO`], [`SHARD_PROXY_PROTO`] | `p2p://` inference URLs | the serving peer applies its own lease and admission checks |
//! | [`CAPACITY_LEASE_PROTO`] | `p2p://` inference admission | a request for a slot the peer grants or refuses |
//! | [`HELLO_PROTO`] | `p2p peers send` (default) | logged by the peer, nothing else |
//! | [`PROBE_PROTO`] | `p2p probe` (default) | implemented nowhere; the refusal is the measurement |
//! | `DHTProtocol.rpc_ping`, `DHTProtocol.rpc_find` | `p2p://auto` discovery | read-only hivemind queries |
//!
//! # What may not, and why
//!
//! - `DHTProtocol.rpc_store` — publishes records under the node's identity,
//!   bypassing the announce path that decides what this node claims.
//! - `/kwaai/inference/1.0.0`, `/kwaai/inference-chain/1.0.0` — carry hop and
//!   session state that `ShardRun` builds and checks; a hand-made step would
//!   arrive at the next hop vouched for by this node.
//! - `/kwaai/inference-mux/1.0.0` — a raw stream, not a unary call, and parked
//!   with the Ollama design.
//! - Anything else, including protocols added later: they stay unreachable
//!   until they are listed here.
//!
//! A call addressed to the daemon's own peer id is refused as well: its
//! handlers would see the node calling itself.

use kwaai_rpc::v1::error::Code as ErrorCode;

use crate::capacity_lease::CAPACITY_LEASE_PROTO;
use crate::ollama_proxy::{OLLAMA_PROXY_PROTO, SHARD_PROXY_PROTO};
use kwaai_p2p_daemon::hello::HELLO_PROTO;

/// `storage_rpc::STORAGE_PROTO`, named here because that module only exists in
/// builds with the `storage` feature, and the policy must not change with it.
pub const STORAGE_PROTO: &str = "/kwaai/storage/1.0.0";

/// The protocol `kwaainet p2p probe` uses by default. This project undertakes
/// never to implement it: any libp2p node refuses it during multistream-select,
/// and that refusal is a full round trip. Implementing it anywhere would turn
/// every probe into a measurement of the handler instead of the path.
pub const PROBE_PROTO: &str = "/kwaai/probe-unrouted/1.0.0";

/// Every protocol a `peer_call` may open. See the module docs for the reasons.
pub const ALLOWED_PROTOCOLS: &[&str] = &[
    STORAGE_PROTO,
    OLLAMA_PROXY_PROTO,
    SHARD_PROXY_PROTO,
    CAPACITY_LEASE_PROTO,
    HELLO_PROTO,
    PROBE_PROTO,
    "DHTProtocol.rpc_ping",
    "DHTProtocol.rpc_find",
];

/// Ceiling on a client's `timeout_ms`: long enough for a slow inference reply
/// through a relay, short enough that a forgotten call does not pin a task.
pub const MAX_TIMEOUT_MS: u32 = 600_000;

/// Whether `protocol` may be targeted. Exact match: a prefix or a version
/// wildcard would let a new protocol in without anyone deciding to.
pub fn is_allowed(protocol: &str) -> bool {
    ALLOWED_PROTOCOLS.contains(&protocol)
}

/// The message a refused protocol gets, naming what is allowed so the caller
/// can see the rule rather than guess at it.
pub fn refusal(protocol: &str) -> String {
    format!(
        "peer_call does not send on {protocol:?}: the daemon only calls {} on a \
         client's behalf",
        ALLOWED_PROTOCOLS.join(", ")
    )
}

/// The budget the daemon applies: the client's, capped; or `default` for 0.
pub fn budget(timeout_ms: u32, default: std::time::Duration) -> std::time::Duration {
    if timeout_ms == 0 {
        default
    } else {
        std::time::Duration::from_millis(timeout_ms.min(MAX_TIMEOUT_MS) as u64)
    }
}

/// The `Error` code a failed call ends with. The message keeps the
/// transport's own text, which is what a client matches a refusal on.
pub fn error_code(e: &kwaai_p2p::P2PError) -> ErrorCode {
    use kwaai_p2p::P2PError as E;
    match e {
        E::Timeout(_) => ErrorCode::DeadlineExceeded,
        // A refused protocol and a remote handler error: the peer answered.
        E::Protocol(_) => ErrorCode::FailedPrecondition,
        E::InvalidAddress(_) => ErrorCode::InvalidArgument,
        _ => ErrorCode::Unavailable,
    }
}
