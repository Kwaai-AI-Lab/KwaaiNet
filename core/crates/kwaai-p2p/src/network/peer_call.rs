//! What `Network.PeerCall` may send on a client's behalf.
//!
//! The call leaves with the node's identity and through the node's own
//! dialing, so it must not become a way around checks the node applies to
//! what it sends. The rule is an allow-list, not a deny-list: a protocol is
//! reachable only once someone has decided it is safe to send with arbitrary
//! client-chosen bytes.
//!
//! | protocol | used by | why it is safe |
//! | --- | --- | --- |
//! | [`HELLO_PROTO`] | `p2p peers send` (default) | logged by the peer, nothing else |
//! | [`PROBE_PROTO`] | `p2p probe` (default) | implemented nowhere; the refusal is the measurement |
//! | `DHTProtocol.rpc_ping`, `DHTProtocol.rpc_find` | diagnostics | read-only hivemind queries |
//!
//! Not on it, and why:
//!
//! - the workers' protocols — `/kwaai/storage/1.0.0` (`storage serve`),
//!   `/kwaai/inference/1.0.0` and `/kwaai/inference-chain/1.0.0`
//!   (`shard serve`), `/kwaai/inference-mux/1.0.0` — carry tenant, hop and
//!   session state that the node's own code builds and checks;
//! - `DHTProtocol.rpc_store` — publishes records under the node's identity,
//!   bypassing the announce path that decides what this node claims;
//! - anything else, including protocols added later: they stay unreachable
//!   until they are listed here.
//!
//! A call addressed to the node's own peer id is refused as well: its
//! handlers would see the node calling itself.

use std::time::Duration;

use super::{NetworkError, HELLO_PROTO};

/// The protocol `kwaainet p2p probe` uses by default. This project undertakes
/// never to implement it: any libp2p node refuses it during multistream-select,
/// and that refusal is a full round trip.
pub const PROBE_PROTO: &str = "/kwaai/probe-unrouted/1.0.0";

/// Every protocol a `PeerCall` may open. See the module docs for the reasons.
pub const ALLOWED_PROTOCOLS: &[&str] = &[
    HELLO_PROTO,
    PROBE_PROTO,
    crate::hivemind::PROTOCOL_PING,
    crate::hivemind::PROTOCOL_FIND,
];

/// The largest payload a `PeerCall` sends. Every listed protocol's requests
/// are small; this keeps the node from forwarding a client's bulk.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// The largest reply a `PeerCall` or `PeerHello` hands back. A peer may send
/// up to the unary frame (10 MiB), which the client's gRPC decoder would
/// refuse with an untyped status; this turns that into a typed `TOO_LARGE`
/// well under it. Every listed protocol's replies are far smaller.
pub const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Ceiling on a client's `timeout_ms`.
pub const MAX_TIMEOUT_MS: u32 = 600_000;

/// Whether `protocol` may be targeted. Exact match: a prefix or a version
/// wildcard would let a new protocol in without anyone deciding to.
pub fn is_allowed(protocol: &str) -> bool {
    ALLOWED_PROTOCOLS.contains(&protocol)
}

/// The message a refused protocol gets, naming what is allowed.
pub fn refusal(protocol: &str) -> String {
    format!(
        "peer_call does not send on {protocol:?}: the node only calls {} on a client's behalf",
        ALLOWED_PROTOCOLS.join(", ")
    )
}

/// The checks that need nothing but the request: the protocol is listed and
/// the payload within the limit. Protocol first.
pub fn admit_request(protocol: &str, payload_len: usize) -> Result<(), NetworkError> {
    if !is_allowed(protocol) {
        return Err(NetworkError::ProtocolRefused(protocol.to_string()));
    }
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(NetworkError::TooLarge {
            len: payload_len,
            max: MAX_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

/// Refuses a peer's reply over [`MAX_REPLY_BYTES`].
pub fn admit_reply(reply: Vec<u8>) -> Result<Vec<u8>, NetworkError> {
    if reply.len() > MAX_REPLY_BYTES {
        return Err(NetworkError::ReplyTooLarge {
            len: reply.len(),
            max: MAX_REPLY_BYTES,
        });
    }
    Ok(reply)
}

/// The budget the node applies: the client's, capped; or `default` for 0.
pub fn budget(timeout_ms: u32, default: Duration) -> Duration {
    if timeout_ms == 0 {
        default
    } else {
        Duration::from_millis(timeout_ms.min(MAX_TIMEOUT_MS) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list is exactly the four diagnostics protocols; growing it needs a
    /// reason in the module docs.
    #[test]
    fn the_list_is_the_diagnostics_protocols() {
        for p in [
            HELLO_PROTO,
            PROBE_PROTO,
            "DHTProtocol.rpc_ping",
            "DHTProtocol.rpc_find",
        ] {
            assert!(is_allowed(p), "{p} must be allowed");
        }
        assert_eq!(ALLOWED_PROTOCOLS.len(), 4);
    }

    /// The workers' protocols, a DHT write, and near-misses of the allowed
    /// ones: the match is exact.
    #[test]
    fn worker_protocols_writes_and_near_misses_are_refused() {
        for p in [
            "/kwaai/storage/1.0.0",
            "/kwaai/inference/1.0.0",
            "/kwaai/inference-chain/1.0.0",
            "/kwaai/inference-mux/1.0.0",
            "/kwaai/ollama-proxy/1.0.0",
            "/kwaai/shard-proxy/1.0.0",
            "/kwaai/capacity-lease/1.0.0",
            "DHTProtocol.rpc_store",
            "/kwaai/p2p/hello/1.0.0/",
            "/KWAAI/p2p/hello/1.0.0",
            " /kwaai/p2p/hello/1.0.0",
            "/kwaai/p2p/hello/2.0.0",
            "DHTProtocol.rpc_",
            "",
        ] {
            assert!(!is_allowed(p), "{p:?} must be refused");
            match admit_request(p, 0) {
                Err(NetworkError::ProtocolRefused(got)) => assert_eq!(got, p),
                other => panic!("{p:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_refusal_lists_what_is_allowed() {
        let msg = refusal("DHTProtocol.rpc_store");
        assert!(msg.contains("\"DHTProtocol.rpc_store\""), "{msg}");
        for p in ALLOWED_PROTOCOLS {
            assert!(msg.contains(p), "{p} missing from: {msg}");
        }
    }

    #[test]
    fn an_oversized_payload_is_refused_at_one_byte_over() {
        assert!(admit_request(HELLO_PROTO, MAX_PAYLOAD_BYTES).is_ok());
        match admit_request(HELLO_PROTO, MAX_PAYLOAD_BYTES + 1) {
            Err(NetworkError::TooLarge { len, max }) => {
                assert_eq!((len, max), (MAX_PAYLOAD_BYTES + 1, MAX_PAYLOAD_BYTES))
            }
            other => panic!("{other:?}"),
        }
    }

    /// An unlisted protocol is reported as such even when it is also oversized.
    #[test]
    fn the_protocol_is_checked_before_the_size() {
        assert!(matches!(
            admit_request("DHTProtocol.rpc_store", MAX_PAYLOAD_BYTES + 1),
            Err(NetworkError::ProtocolRefused(_))
        ));
    }

    #[test]
    fn a_zero_timeout_takes_the_default_and_a_large_one_is_capped() {
        let d = Duration::from_secs(7);
        assert_eq!(budget(0, d), d);
        assert_eq!(budget(1500, d), Duration::from_millis(1500));
        assert_eq!(
            budget(u32::MAX, d),
            Duration::from_millis(MAX_TIMEOUT_MS as u64)
        );
    }
}
