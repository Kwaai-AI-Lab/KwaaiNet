//! The `Trust` service over gRPC (`proto/trust.proto`).
//!
//! Only conversion lives here: each request becomes a call on a
//! [`Trust`](crate::service::Trust), each result a reply, and each
//! [`TrustError`] a standard status code with a `google.rpc.ErrorInfo`
//! detail. A client reads the failure from that detail ([`reason`]), never
//! from the message text.
//!
//! This crate does not serve anything itself: start-up wraps the node's
//! [`LocalTrust`](crate::service::LocalTrust) with [`service`] and adds it to
//! the process's gRPC server.

use std::collections::HashMap;
use std::sync::Arc;

use tonic::{Code, Request, Response, Status};
use tonic_types::{ErrorDetails, StatusExt};

use crate::reputation::{PeerReputation, PeerSelector, TrustTier};
use crate::service::{Reason, Trust, TrustError};

/// The generated messages and stubs.
pub mod pb {
    tonic::include_proto!("kwaai.trust.v1");
}

pub use pb::trust_client::TrustClient;
pub use pb::trust_server::TrustServer;

/// The `ErrorInfo.domain` every `Trust` error carries.
pub const ERROR_DOMAIN: &str = "trust.kwaai";

/// The service, ready to add to a tonic server.
pub fn service(trust: Arc<dyn Trust>) -> TrustServer<Adapter> {
    TrustServer::new(Adapter { trust })
}

/// The gRPC face of a [`Trust`].
pub struct Adapter {
    trust: Arc<dyn Trust>,
}

/// The status code each reason travels under; the table in the proto.
pub fn code(reason: Reason) -> Code {
    match reason {
        Reason::InvalidArgument => Code::InvalidArgument,
    }
}

/// A [`TrustError`] as a status with its `ErrorInfo`.
pub fn status(e: &TrustError) -> Status {
    let reason = e.reason();
    Status::with_error_details(
        code(reason),
        e.to_string(),
        ErrorDetails::with_error_info(reason.as_str(), ERROR_DOMAIN, HashMap::new()),
    )
}

/// The reason a `Trust` call failed, from the status's `ErrorInfo`. `None`
/// for a status that did not come from this service (a transport failure, an
/// older node's UNIMPLEMENTED).
pub fn reason(status: &Status) -> Option<Reason> {
    let info = status.get_details_error_info()?;
    (info.domain == ERROR_DOMAIN)
        .then(|| Reason::parse(&info.reason))
        .flatten()
}

/// The selector a request carries. Absent, or with neither field set, it
/// names nobody, which is refused rather than read as "all".
fn selector(peers: Option<pb::PeerSelector>) -> Result<PeerSelector, TrustError> {
    use pb::peer_selector::Target;
    match peers.and_then(|p| p.target) {
        Some(Target::All(true)) => Ok(PeerSelector::All),
        Some(Target::PeerId(id)) => Ok(PeerSelector::Peer(id)),
        Some(Target::All(false)) | None => Err(TrustError::InvalidArgument(
            "the request names no peers; set `all` or `peer_id`".into(),
        )),
    }
}

/// A [`PeerSelector`] as the request field, for clients.
pub fn peers(selector: &PeerSelector) -> Option<pb::PeerSelector> {
    use pb::peer_selector::Target;
    Some(pb::PeerSelector {
        target: Some(match selector {
            PeerSelector::All => Target::All(true),
            PeerSelector::Peer(id) => Target::PeerId(id.clone()),
        }),
    })
}

#[tonic::async_trait]
impl pb::trust_server::Trust for Adapter {
    async fn list_reputation(
        &self,
        request: Request<pb::ListReputationRequest>,
    ) -> Result<Response<pb::ListReputationReply>, Status> {
        let peers = selector(request.into_inner().peers).map_err(|e| status(&e))?;
        let rows = self.trust.list_reputation(&peers).map_err(|e| status(&e))?;
        Ok(Response::new(pb::ListReputationReply {
            peers: rows.into_iter().map(Into::into).collect(),
        }))
    }

    async fn reset_reputation(
        &self,
        request: Request<pb::ResetReputationRequest>,
    ) -> Result<Response<pb::ResetReputationReply>, Status> {
        let peers = selector(request.into_inner().peers).map_err(|e| status(&e))?;
        let removed = self
            .trust
            .reset_reputation(&peers)
            .map_err(|e| status(&e))?;
        Ok(Response::new(pb::ResetReputationReply { removed }))
    }
}

// ── Conversions ──────────────────────────────────────────────────────────

impl From<TrustTier> for pb::TrustTier {
    fn from(t: TrustTier) -> Self {
        match t {
            TrustTier::Unknown => Self::Unknown,
            TrustTier::Known => Self::Known,
            TrustTier::Verified => Self::Verified,
            TrustTier::Trusted => Self::Trusted,
        }
    }
}

impl From<pb::TrustTier> for TrustTier {
    fn from(t: pb::TrustTier) -> Self {
        match t {
            pb::TrustTier::Unknown => Self::Unknown,
            pb::TrustTier::Known => Self::Known,
            pb::TrustTier::Verified => Self::Verified,
            pb::TrustTier::Trusted => Self::Trusted,
        }
    }
}

impl From<PeerReputation> for pb::PeerReputation {
    fn from(r: PeerReputation) -> Self {
        Self {
            peer_id: r.peer_id,
            public_name: r.public_name,
            score: r.score,
            tier: pb::TrustTier::from(r.tier) as i32,
            sample_count: u32::try_from(r.sample_count).unwrap_or(u32::MAX),
            avg_latency_ms: r.avg_latency_ms,
            availability: r.availability,
            throughput_ratio: r.throughput_ratio,
            first_seen_secs: r.first_seen_secs,
            last_seen_secs: r.last_seen_secs,
        }
    }
}

impl From<pb::PeerReputation> for PeerReputation {
    /// A tier this build does not know (a newer node's) reads as unknown.
    fn from(r: pb::PeerReputation) -> Self {
        Self {
            peer_id: r.peer_id,
            public_name: r.public_name,
            score: r.score,
            tier: pb::TrustTier::try_from(r.tier)
                .unwrap_or(pb::TrustTier::Unknown)
                .into(),
            sample_count: r.sample_count as usize,
            avg_latency_ms: r.avg_latency_ms,
            availability: r.availability,
            throughput_ratio: r.throughput_ratio,
            first_seen_secs: r.first_seen_secs,
            last_seen_secs: r.last_seen_secs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pb::trust_server::Trust as _;
    use super::*;
    use crate::reputation::PeerObservation;
    use crate::service::LocalTrust;

    fn adapter() -> (tempfile::TempDir, Arc<LocalTrust>, Adapter) {
        let dir = tempfile::tempdir().unwrap();
        let trust = Arc::new(LocalTrust::open(crate::reputation::reputation_file(
            dir.path(),
        )));
        let adapter = Adapter {
            trust: trust.clone(),
        };
        (dir, trust, adapter)
    }

    fn obs(tps: Option<(f64, f64)>) -> PeerObservation {
        PeerObservation {
            timestamp_secs: 7,
            latency_ms: 30.0,
            success: true,
            observed_tps: tps.map(|t| t.0),
            claimed_tps: tps.map(|t| t.1),
            lease_outcome: None,
        }
    }

    #[test]
    fn every_reason_survives_the_status_round_trip() {
        let errors = [TrustError::InvalidArgument("x".into())];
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
        seen.dedup();
        assert_eq!(seen.len(), Reason::ALL.len(), "every reason is exercised");
    }

    #[test]
    fn a_foreign_status_has_no_reason() {
        assert_eq!(reason(&Status::unimplemented("old node")), None);
        let other = Status::with_error_details(
            Code::InvalidArgument,
            "x",
            ErrorDetails::with_error_info("INVALID_ARGUMENT", "network.kwaai", HashMap::new()),
        );
        assert_eq!(reason(&other), None);
    }

    #[test]
    fn a_row_survives_the_wire() {
        let (_dir, trust, _) = adapter();
        for _ in 0..6 {
            trust.record("peerA", "alpha", obs(Some((5.0, 10.0))));
        }
        trust.record("peerB", "beta", obs(None));
        for row in trust.list_reputation(&PeerSelector::All).unwrap() {
            let back = PeerReputation::from(pb::PeerReputation::from(row.clone()));
            assert_eq!(back, row);
        }
    }

    #[tokio::test]
    async fn a_request_without_a_selector_is_refused() {
        let (_dir, trust, adapter) = adapter();
        trust.record("peerA", "alpha", obs(None));
        for peers in [
            None,
            Some(pb::PeerSelector { target: None }),
            Some(pb::PeerSelector {
                target: Some(pb::peer_selector::Target::All(false)),
            }),
        ] {
            let s = adapter
                .reset_reputation(Request::new(pb::ResetReputationRequest {
                    peers: peers.clone(),
                }))
                .await
                .unwrap_err();
            assert_eq!(s.code(), Code::InvalidArgument);
            assert_eq!(reason(&s), Some(Reason::InvalidArgument));
            let s = adapter
                .list_reputation(Request::new(pb::ListReputationRequest { peers }))
                .await
                .unwrap_err();
            assert_eq!(reason(&s), Some(Reason::InvalidArgument));
        }
        assert_eq!(trust.list_reputation(&PeerSelector::All).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn list_and_reset_reach_the_live_store() {
        let (_dir, trust, adapter) = adapter();
        trust.record("peerA", "alpha", obs(None));
        let listed = adapter
            .list_reputation(Request::new(pb::ListReputationRequest {
                peers: peers(&PeerSelector::All),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.peers.len(), 1);
        assert_eq!(listed.peers[0].peer_id, "peerA");

        let reset = adapter
            .reset_reputation(Request::new(pb::ResetReputationRequest {
                peers: peers(&PeerSelector::Peer("peerA".into())),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(reset.removed, vec!["peerA".to_string()]);
        assert!(trust
            .list_reputation(&PeerSelector::All)
            .unwrap()
            .is_empty());
    }
}
