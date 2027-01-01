//! The `Network` service over gRPC (`proto/network.proto`).
//!
//! Only conversion lives here: each request becomes a call on a
//! [`Network`](super::Network), each result a reply, and each
//! [`NetworkError`] a standard status code with a `google.rpc.ErrorInfo`
//! detail. A client reads the failure from that detail ([`reason`]), never
//! from the message text.
//!
//! This crate does not serve anything itself: start-up wraps the node's
//! [`LocalNetwork`](super::LocalNetwork) with [`service`] and adds it to the
//! process's gRPC server.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tonic::{Code, Request, Response, Status};
use tonic_types::{ErrorDetails, StatusExt};

use super::{
    ConnectTarget, ConnectedView, DhtRecordsQuery, DhtRecordsView, Network, NetworkError, PeerCall,
    PeersView, Reason, RoutingView, SelfView,
};
use crate::dht_records::{DhtKnownKey, DhtRecord, DhtRecordKind, DhtSubkey, DhtValueView};
use crate::peers_view::{ConnKind, DhtRole};

/// The generated messages and stubs.
pub mod pb {
    tonic::include_proto!("kwaai.network.v1");
}

pub use pb::network_client::NetworkClient;
pub use pb::network_server::NetworkServer;

/// The `ErrorInfo.domain` every `Network` error carries.
pub const ERROR_DOMAIN: &str = "network.kwaai";

/// The service, ready to add to a tonic server.
pub fn service(network: Arc<dyn Network>) -> NetworkServer<Adapter> {
    NetworkServer::new(Adapter { network })
}

/// The gRPC face of a [`Network`].
pub struct Adapter {
    network: Arc<dyn Network>,
}

/// The status code each reason travels under; the table in the proto.
pub fn code(reason: Reason) -> Code {
    match reason {
        Reason::NotReady | Reason::Unreachable => Code::Unavailable,
        Reason::InvalidArgument => Code::InvalidArgument,
        Reason::ProtocolRefused | Reason::OwnPeer => Code::PermissionDenied,
        Reason::TooLarge => Code::ResourceExhausted,
        Reason::Timeout => Code::DeadlineExceeded,
        Reason::PeerRefused => Code::FailedPrecondition,
        Reason::PeerError => Code::Aborted,
        Reason::NotFound => Code::NotFound,
    }
}

/// The `ErrorInfo` metadata key that says which way a `TOO_LARGE` message
/// was going: [`DIRECTION_REQUEST`] (nothing was sent) or [`DIRECTION_REPLY`]
/// (the call crossed the network and the peer's reply was dropped). A node
/// that predates the reply cap sends no direction; that is a request.
pub const DIRECTION_KEY: &str = "direction";
pub const DIRECTION_REQUEST: &str = "request";
pub const DIRECTION_REPLY: &str = "reply";

/// A [`NetworkError`] as a status with its `ErrorInfo`.
pub fn status(e: &NetworkError) -> Status {
    let reason = e.reason();
    let mut metadata = HashMap::new();
    let sized = match e {
        NetworkError::TooLarge { len, max } => Some((len, max, DIRECTION_REQUEST)),
        NetworkError::ReplyTooLarge { len, max } => Some((len, max, DIRECTION_REPLY)),
        _ => None,
    };
    if let Some((len, max, direction)) = sized {
        metadata.insert("len".to_string(), len.to_string());
        metadata.insert("max".to_string(), max.to_string());
        metadata.insert(DIRECTION_KEY.to_string(), direction.to_string());
    }
    Status::with_error_details(
        code(reason),
        e.to_string(),
        ErrorDetails::with_error_info(reason.as_str(), ERROR_DOMAIN, metadata),
    )
}

/// The reason a `Network` call failed, from the status's `ErrorInfo`. `None`
/// for a status that did not come from this service (a transport failure, an
/// older node's UNIMPLEMENTED).
pub fn reason(status: &Status) -> Option<Reason> {
    let info = status.get_details_error_info()?;
    (info.domain == ERROR_DOMAIN)
        .then(|| Reason::parse(&info.reason))
        .flatten()
}

/// Whether a `TOO_LARGE` status is about the peer's reply, so the call did
/// cross the network. `false` for any other status, and for a `TOO_LARGE`
/// with no direction (a request, from a node older than the reply cap).
pub fn reply_too_large(status: &Status) -> bool {
    reason(status) == Some(Reason::TooLarge)
        && status
            .get_details_error_info()
            .and_then(|info| info.metadata.get(DIRECTION_KEY).cloned())
            .is_some_and(|d| d == DIRECTION_REPLY)
}

fn fail(e: NetworkError) -> Status {
    status(&e)
}

#[tonic::async_trait]
impl pb::network_server::Network for Adapter {
    async fn peers(
        &self,
        _request: Request<pb::PeersRequest>,
    ) -> Result<Response<pb::PeersReply>, Status> {
        let view = self.network.peers().await.map_err(fail)?;
        Ok(Response::new(view.into()))
    }

    async fn connect(
        &self,
        request: Request<pb::ConnectRequest>,
    ) -> Result<Response<pb::ConnectReply>, Status> {
        let r = request.into_inner();
        self.network
            .connect(ConnectTarget {
                peer_id: r.peer_id,
                addr: r.addr,
                addrs: r.addrs,
            })
            .await
            .map_err(fail)?;
        Ok(Response::new(pb::ConnectReply {}))
    }

    async fn peer_hello(
        &self,
        request: Request<pb::PeerHelloRequest>,
    ) -> Result<Response<pb::PeerHelloReply>, Status> {
        let r = request.into_inner();
        let response = self
            .network
            .peer_hello(&r.peer_id, r.message)
            .await
            .map_err(fail)?;
        Ok(Response::new(pb::PeerHelloReply { response }))
    }

    async fn peer_call(
        &self,
        request: Request<pb::PeerCallRequest>,
    ) -> Result<Response<pb::PeerCallReply>, Status> {
        let r = request.into_inner();
        let response = self
            .network
            .peer_call(PeerCall {
                peer_id: r.peer_id,
                protocol: r.protocol,
                payload: r.payload,
                timeout_ms: r.timeout_ms,
            })
            .await
            .map_err(fail)?;
        Ok(Response::new(pb::PeerCallReply { response }))
    }

    async fn dht_lookup(
        &self,
        request: Request<pb::DhtLookupRequest>,
    ) -> Result<Response<pb::DhtLookupReply>, Status> {
        let r = request.into_inner();
        let addrs = self
            .network
            .dht_lookup(&r.peer_id, Duration::from_secs(r.timeout_secs.into()))
            .await
            .map_err(fail)?;
        Ok(Response::new(pb::DhtLookupReply {
            addrs: addrs.iter().map(|a| a.to_string()).collect(),
        }))
    }

    async fn dht_records(
        &self,
        request: Request<pb::DhtRecordsRequest>,
    ) -> Result<Response<pb::DhtRecordsReply>, Status> {
        let r = request.into_inner();
        let view = self
            .network
            .dht_records(DhtRecordsQuery {
                key_ids: r.key_ids,
                include_values: r.include_values,
                limit: r.limit,
            })
            .await
            .map_err(fail)?;
        Ok(Response::new(view.into()))
    }
}

// ── Conversions ──────────────────────────────────────────────────────────

impl From<PeersView> for pb::PeersReply {
    fn from(v: PeersView) -> Self {
        Self {
            self_status: Some(v.self_status.into()),
            connected: v.connected.into_iter().map(Into::into).collect(),
            routing: v.routing.into_iter().map(Into::into).collect(),
            bootstrap_total: v.bootstrap_total,
            bootstrap_reachable: v.bootstrap_reachable,
        }
    }
}

impl From<SelfView> for pb::SelfStatus {
    fn from(s: SelfView) -> Self {
        Self {
            peer_id: s.peer_id,
            reachability: s.reachability,
            reachability_source: s.reachability_source,
            using_relay: s.using_relay,
            announceable: s.announceable,
            listen_addrs: s.listen_addrs,
            observed_addrs: s.observed_addrs,
            relay_addrs: s.relay_addrs,
            local_protocols: s.local_protocols,
            ipv6: s.ipv6,
        }
    }
}

impl From<ConnectedView> for pb::ConnectedPeer {
    fn from(c: ConnectedView) -> Self {
        Self {
            peer_id: c.peer_id,
            addr: c.addr,
            kind: match c.kind {
                ConnKind::Direct => pb::ConnKind::Direct,
                ConnKind::Relay => pb::ConnKind::Relay,
            } as i32,
            direction: c.direction,
            is_bootstrap: c.is_bootstrap,
            is_trusted_relay: c.is_trusted_relay,
            protocols: c.protocols,
            rtt_ms: c.rtt_ms,
            agent_version: c.agent_version,
            dcutr: c.dcutr,
            via: c.via,
            dht_role: match c.dht_role {
                DhtRole::Server => pb::DhtRole::Server,
                DhtRole::Client => pb::DhtRole::Client,
                DhtRole::Unknown => pb::DhtRole::Unknown,
            } as i32,
        }
    }
}

impl From<RoutingView> for pb::RoutingPeer {
    fn from(r: RoutingView) -> Self {
        Self {
            peer_id: r.peer_id,
            connected: r.connected,
            is_bootstrap: r.is_bootstrap,
            addrs: r.addrs,
            kad_status: if r.kad_connected {
                pb::KadStatus::Connected
            } else {
                pb::KadStatus::Disconnected
            } as i32,
            bucket: r.bucket,
            bucket_entries: r.bucket_entries,
            bucket_capacity: r.bucket_capacity,
            bucket_pending: r.bucket_pending,
            distance: r.distance,
            last_contact_secs: r.last_contact_secs,
        }
    }
}

impl From<DhtRecordsView> for pb::DhtRecordsReply {
    fn from(v: DhtRecordsView) -> Self {
        Self {
            records: v.records.into_iter().map(Into::into).collect(),
            known_keys: v.known_keys.into_iter().map(Into::into).collect(),
            total_records: v.total_records,
            values_truncated: v.values_truncated,
        }
    }
}

impl From<DhtKnownKey> for pb::DhtKnownKey {
    fn from(k: DhtKnownKey) -> Self {
        Self {
            key_id: k.key_id,
            name: k.name,
        }
    }
}

impl From<DhtRecord> for pb::DhtRecord {
    fn from(r: DhtRecord) -> Self {
        Self {
            key_id: r.key_id,
            key_name: r.key_name,
            kind: match r.kind {
                DhtRecordKind::Regular => pb::DhtRecordKind::Regular,
                DhtRecordKind::Dictionary => pb::DhtRecordKind::Dictionary,
            } as i32,
            in_cache: r.in_cache,
            subkey_count: r.subkey_count,
            value_bytes: r.value_bytes,
            expiration: r.expiration,
            expires_in_secs: r.expires_in_secs,
            latest_expiration: r.latest_expiration,
            dict_maxsize: r.dict_maxsize,
            value: r.value.map(Into::into),
            subkeys: r.subkeys.into_iter().map(Into::into).collect(),
            values_truncated: r.values_truncated,
        }
    }
}

impl From<DhtSubkey> for pb::DhtSubkey {
    fn from(s: DhtSubkey) -> Self {
        Self {
            subkey: s.subkey,
            expiration: s.expiration,
            expires_in_secs: s.expires_in_secs,
            value_bytes: s.value_bytes,
            value: s.value.map(Into::into),
        }
    }
}

impl From<DhtValueView> for pb::DhtValueView {
    fn from(v: DhtValueView) -> Self {
        Self {
            msgpack_type: v.msgpack_type,
            rendered: v.rendered,
            raw_bytes: v.raw_bytes,
            ext_code: v.ext_code,
            decoded: v.decoded,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pb::network_server::Network as _;
    use super::*;
    use crate::network::{peer_call, LocalNetwork, HELLO_PROTO};
    use libp2p::PeerId;

    fn adapter() -> Adapter {
        Adapter {
            network: Arc::new(LocalNetwork::new(Arc::new(Vec::new), Default::default())),
        }
    }

    fn call(protocol: &str, payload: Vec<u8>) -> Request<pb::PeerCallRequest> {
        Request::new(pb::PeerCallRequest {
            peer_id: PeerId::random().to_base58(),
            protocol: protocol.into(),
            payload,
            timeout_ms: 0,
        })
    }

    #[test]
    fn every_reason_survives_the_status_round_trip() {
        let errors = [
            NetworkError::NotReady,
            NetworkError::InvalidArgument("x".into()),
            NetworkError::ProtocolRefused("x".into()),
            NetworkError::OwnPeer,
            NetworkError::TooLarge { len: 2, max: 1 },
            NetworkError::ReplyTooLarge { len: 2, max: 1 },
            NetworkError::Timeout(Duration::from_secs(1)),
            NetworkError::NotFound("x".into()),
            NetworkError::Unsupported("x".into()),
            NetworkError::Remote("x".into()),
            NetworkError::Peer(crate::P2PError::Protocol("x".into())),
            NetworkError::Peer(crate::P2PError::DialFailed("x".into())),
        ];
        let mut seen: Vec<Reason> = errors
            .iter()
            .map(|e| {
                let s = status(e);
                assert_eq!(s.code(), code(e.reason()));
                let r = reason(&s).expect("ErrorInfo carries the reason");
                assert_eq!(r, e.reason());
                r
            })
            .collect();
        seen.sort_by_key(|r| r.as_str());
        seen.dedup();
        assert_eq!(seen.len(), Reason::ALL.len(), "every reason is exercised");
    }

    /// The two sides of `TOO_LARGE` stay apart on the wire, and one without a
    /// direction (an older node's) reads as a request.
    #[test]
    fn too_large_says_which_way_the_message_was_going() {
        let req = status(&NetworkError::TooLarge { len: 2, max: 1 });
        let rep = status(&NetworkError::ReplyTooLarge { len: 2, max: 1 });
        assert_eq!(reason(&req), Some(Reason::TooLarge));
        assert_eq!(reason(&rep), Some(Reason::TooLarge));
        assert!(!reply_too_large(&req));
        assert!(reply_too_large(&rep));
        let old = Status::with_error_details(
            Code::ResourceExhausted,
            "x",
            ErrorDetails::with_error_info("TOO_LARGE", ERROR_DOMAIN, HashMap::new()),
        );
        assert!(!reply_too_large(&old));
        assert!(!reply_too_large(&status(&NetworkError::OwnPeer)));
    }

    /// A status from elsewhere carries no reason, rather than a guessed one.
    #[test]
    fn a_foreign_status_has_no_reason() {
        assert_eq!(reason(&Status::unimplemented("old node")), None);
        let other = Status::with_error_details(
            Code::PermissionDenied,
            "x",
            ErrorDetails::with_error_info("PROTOCOL_REFUSED", "other.domain", HashMap::new()),
        );
        assert_eq!(reason(&other), None);
    }

    #[tokio::test]
    async fn peer_call_refuses_an_unlisted_protocol_as_permission_denied() {
        // A worker protocol: exactly what the allow-list exists to keep out.
        let s = adapter()
            .peer_call(call("/kwaai/storage/1.0.0", vec![]))
            .await
            .unwrap_err();
        assert_eq!(s.code(), Code::PermissionDenied);
        assert_eq!(reason(&s), Some(Reason::ProtocolRefused));
    }

    #[tokio::test]
    async fn peer_call_refuses_an_oversized_payload_as_resource_exhausted() {
        let big = vec![0; peer_call::MAX_PAYLOAD_BYTES + 1];
        let s = adapter()
            .peer_call(call(HELLO_PROTO, big))
            .await
            .unwrap_err();
        assert_eq!(s.code(), Code::ResourceExhausted);
        assert_eq!(reason(&s), Some(Reason::TooLarge));
        let info = s.get_details_error_info().unwrap();
        assert_eq!(
            info.metadata.get("max").map(String::as_str),
            Some(peer_call::MAX_PAYLOAD_BYTES.to_string().as_str())
        );
    }

    /// Positive control for the two refusals: a listed protocol at the limit
    /// gets past the policy and fails only because there is no node.
    #[tokio::test]
    async fn a_listed_protocol_at_the_limit_passes_the_policy() {
        let s = adapter()
            .peer_call(call(HELLO_PROTO, vec![0; peer_call::MAX_PAYLOAD_BYTES]))
            .await
            .unwrap_err();
        assert_eq!(reason(&s), Some(Reason::NotReady));
    }

    #[tokio::test]
    async fn before_the_node_starts_peers_is_unavailable() {
        let s = adapter()
            .peers(Request::new(pb::PeersRequest {}))
            .await
            .unwrap_err();
        assert_eq!(s.code(), Code::Unavailable);
        assert_eq!(reason(&s), Some(Reason::NotReady));
    }
}
