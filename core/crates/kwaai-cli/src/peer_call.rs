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

/// Whether the daemon may send this call at all: the protocol is on the list
/// and the target is not the daemon itself. `Err` carries the code and message
/// the op ends with; nothing has been sent.
pub fn admit(
    protocol: &str,
    peer: &libp2p::PeerId,
    own: &libp2p::PeerId,
) -> Result<(), (ErrorCode, String)> {
    if !is_allowed(protocol) {
        return Err((ErrorCode::PermissionDenied, refusal(protocol)));
    }
    if peer == own {
        return Err((
            ErrorCode::PermissionDenied,
            "peer_call does not call this node's own peer id".to_string(),
        ));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use kwaai_p2p::P2PError;
    use std::time::Duration;

    fn pid() -> libp2p::PeerId {
        libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id()
    }

    /// Every protocol a migrated command sends must stay reachable, or that
    /// command breaks with PERMISSION_DENIED.
    #[test]
    fn every_protocol_a_migrated_command_sends_is_allowed() {
        for p in [
            STORAGE_PROTO,          // vpk tenant, vpk bench, rag → Eve
            OLLAMA_PROXY_PROTO,     // p2p:// inference
            SHARD_PROXY_PROTO,      // p2p:// inference, shard API
            CAPACITY_LEASE_PROTO,   // p2p:// admission
            HELLO_PROTO,            // peers send default
            PROBE_PROTO,            // probe default
            "DHTProtocol.rpc_find", // p2p://auto discovery
            "DHTProtocol.rpc_ping",
        ] {
            assert!(is_allowed(p), "{p} must be allowed");
        }
        assert_eq!(
            ALLOWED_PROTOCOLS.len(),
            8,
            "a new entry needs a reason in the module docs"
        );
    }

    /// The protocols whose checks live on this side, and near-misses of the
    /// allowed ones: the match is exact, so a suffix, a prefix, a case change
    /// or a different version is a different protocol and is refused.
    #[test]
    fn protocols_with_daemon_side_checks_and_near_misses_are_refused() {
        for p in [
            "DHTProtocol.rpc_store",
            crate::block_rpc::INFERENCE_PROTO,
            crate::routing::forward_chain::wire::CHAIN_PROTO,
            crate::inference_mux::MUX_PROTO,
            "/kwaai/storage/1.0.0/",
            "/kwaai/storage/",
            "/kwaai/storage/2.0.0",
            "/KWAAI/storage/1.0.0",
            " /kwaai/storage/1.0.0",
            "/kwaai/p2p/hello/1.0.0\0",
            "DHTProtocol.rpc_",
            "",
        ] {
            assert!(!is_allowed(p), "{p:?} must be refused");
            let (code, msg) = admit(p, &pid(), &pid()).unwrap_err();
            assert_eq!(code, ErrorCode::PermissionDenied, "{p:?}");
            assert!(
                msg.contains(&format!("{p:?}")),
                "names what was refused: {msg}"
            );
        }
    }

    #[test]
    fn the_refusal_lists_what_is_allowed() {
        let msg = refusal("DHTProtocol.rpc_store");
        for p in ALLOWED_PROTOCOLS {
            assert!(msg.contains(p), "{p} missing from: {msg}");
        }
    }

    #[test]
    fn a_call_to_the_daemons_own_id_is_refused_even_on_an_allowed_protocol() {
        let own = pid();
        for p in ALLOWED_PROTOCOLS {
            let (code, msg) = admit(p, &own, &own).unwrap_err();
            assert_eq!(code, ErrorCode::PermissionDenied);
            assert!(msg.contains("own peer id"), "{msg}");
        }
        // A different peer on the same protocol is fine.
        assert!(admit(HELLO_PROTO, &pid(), &own).is_ok());
    }

    /// The protocol is judged before the target: an unlisted protocol aimed at
    /// ourselves reports the protocol, which is the decision that matters.
    #[test]
    fn the_protocol_is_checked_before_the_target() {
        let own = pid();
        let (_, msg) = admit("DHTProtocol.rpc_store", &own, &own).unwrap_err();
        assert!(msg.contains("rpc_store"), "{msg}");
    }

    #[test]
    fn a_zero_timeout_takes_the_default_and_a_large_one_is_capped() {
        let d = Duration::from_secs(7);
        assert_eq!(budget(0, d), d);
        assert_eq!(budget(1, d), Duration::from_millis(1));
        assert_eq!(budget(1500, d), Duration::from_millis(1500));
        assert_eq!(
            budget(MAX_TIMEOUT_MS, d),
            Duration::from_millis(MAX_TIMEOUT_MS as u64)
        );
        assert_eq!(
            budget(MAX_TIMEOUT_MS + 1, d),
            Duration::from_millis(MAX_TIMEOUT_MS as u64)
        );
        assert_eq!(
            budget(u32::MAX, d),
            Duration::from_millis(MAX_TIMEOUT_MS as u64)
        );
    }

    /// Each transport failure lands on the code the proto documents, so a
    /// client can branch on the code rather than the text.
    #[test]
    fn transport_errors_map_to_the_documented_codes() {
        let cases = [
            (P2PError::Timeout(60_000), ErrorCode::DeadlineExceeded),
            (
                P2PError::Protocol("remote does not support protocol /x".into()),
                ErrorCode::FailedPrecondition,
            ),
            (
                P2PError::Protocol("remote handler error (/x): boom".into()),
                ErrorCode::FailedPrecondition,
            ),
            (
                P2PError::InvalidAddress("bad".into()),
                ErrorCode::InvalidArgument,
            ),
            (
                P2PError::DialFailed("no route".into()),
                ErrorCode::Unavailable,
            ),
            (
                P2PError::ConnectionFailed("reset".into()),
                ErrorCode::Unavailable,
            ),
            (P2PError::PeerNotFound("x".into()), ErrorCode::Unavailable),
            (P2PError::Transport("eof".into()), ErrorCode::Unavailable),
        ];
        for (e, code) in cases {
            assert_eq!(error_code(&e), code, "{e}");
        }
    }

    #[cfg(feature = "storage")]
    #[test]
    fn the_storage_protocol_matches_the_one_storage_rpc_sends() {
        assert_eq!(STORAGE_PROTO, crate::storage_rpc::STORAGE_PROTO);
    }

    /// The probe protocol must never be served by this node: its refusal is
    /// the measurement.
    #[test]
    fn nothing_in_the_crate_serves_the_probe_protocol() {
        for (name, src) in [
            ("node_native.rs", include_str!("node_native.rs")),
            ("shard_cmd.rs", include_str!("shard_cmd.rs")),
            ("storage.rs", include_str!("storage.rs")),
        ] {
            assert!(
                !src.contains("PROBE_PROTO") && !src.contains("probe-unrouted"),
                "{name} names the probe protocol"
            );
        }
    }
}
