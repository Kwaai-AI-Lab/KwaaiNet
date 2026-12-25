//! `StatusReply` gained `peer_id` (9), `pid` (10) and `resources` (11) for
//! `kwaainet status` over gRPC (#316, T2). Old GUI builds still carry the
//! layout before that, and old daemons still send it, so both directions are
//! pinned here against a hand-written copy of the old message.

use kwaai_rpc::v1::{server_frame, ProcessResources, ServerFrame, StatusReply};
use prost::Message;

/// `StatusReply` exactly as it stood before T2 (fields 1-8).
#[derive(Clone, PartialEq, prost::Message)]
struct OldStatusReply {
    #[prost(string, tag = "1")]
    server_time: String,
    #[prost(string, tag = "2")]
    model: String,
    #[prost(bool, tag = "3")]
    shard_ready: bool,
    #[prost(uint32, tag = "4")]
    peer_count: u32,
    #[prost(uint64, tag = "5")]
    uptime_secs: u64,
    #[prost(string, tag = "6")]
    version: String,
    #[prost(uint32, tag = "7")]
    bootstrap_total: u32,
    #[prost(uint32, tag = "8")]
    bootstrap_reachable: u32,
}

/// The part of an old `ServerFrame` a GUI reads a status from: the id and
/// the `status` member of the body oneof (tag 14). A oneof member is encoded
/// exactly like a plain message field, so this decodes real frames.
#[derive(Clone, PartialEq, prost::Message)]
struct OldServerFrame {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(message, optional, tag = "14")]
    status: Option<OldStatusReply>,
}

fn old_fixture() -> OldStatusReply {
    OldStatusReply {
        server_time: "2026-12-24T10:00:00Z".into(),
        model: "llama3.2:3b".into(),
        shard_ready: true,
        peer_count: 12,
        uptime_secs: 3600,
        version: "0.7.7".into(),
        bootstrap_total: 3,
        bootstrap_reachable: 2,
    }
}

fn new_fixture() -> StatusReply {
    let o = old_fixture();
    StatusReply {
        server_time: o.server_time,
        model: o.model,
        shard_ready: o.shard_ready,
        peer_count: o.peer_count,
        uptime_secs: o.uptime_secs,
        version: o.version,
        bootstrap_total: o.bootstrap_total,
        bootstrap_reachable: o.bootstrap_reachable,
        peer_id: "12D3KooWDMCQbZZvLgHiHntG1KwcHoqHPAxL37KvhgibWqFtpqUY".into(),
        pid: 4242,
        resources: Some(ProcessResources {
            cpu_percent: 12.5,
            memory_mb: 512.25,
        }),
    }
}

#[test]
fn an_old_client_decodes_a_new_reply() {
    let bytes = new_fixture().encode_to_vec();
    let old = OldStatusReply::decode(bytes.as_slice()).expect("old layout decodes new bytes");
    assert_eq!(
        old,
        old_fixture(),
        "every old field survives, new ones skipped"
    );
}

#[test]
fn an_old_client_decodes_a_new_server_frame() {
    let frame = ServerFrame {
        id: 7,
        body: Some(server_frame::Body::Status(new_fixture())),
    };
    let old = OldServerFrame::decode(frame.encode_to_vec().as_slice()).expect("decodes");
    assert_eq!(old.id, 7);
    assert_eq!(old.status, Some(old_fixture()));
}

#[test]
fn a_new_client_decodes_an_old_reply_with_defaults() {
    let bytes = old_fixture().encode_to_vec();
    let new = StatusReply::decode(bytes.as_slice()).expect("new layout decodes old bytes");
    assert_eq!(new.model, "llama3.2:3b");
    assert_eq!(new.uptime_secs, 3600);
    assert_eq!(new.bootstrap_reachable, 2);
    // What an old daemon looks like: the documented "unknown" values.
    assert_eq!(new.peer_id, "");
    assert_eq!(new.pid, 0);
    assert_eq!(new.resources, None);
}

#[test]
fn empty_and_default_values_round_trip_both_ways() {
    // All defaults: proto3 writes nothing at all, and both layouts read
    // nothing back as their defaults.
    let empty = StatusReply::default().encode_to_vec();
    assert!(empty.is_empty());
    assert_eq!(
        OldStatusReply::decode(empty.as_slice()).unwrap(),
        OldStatusReply::default()
    );
    assert_eq!(
        StatusReply::decode(OldStatusReply::default().encode_to_vec().as_slice()).unwrap(),
        StatusReply::default()
    );

    // A present-but-zero resources sample is distinguishable from an absent
    // one: the message field carries presence, so 0% CPU is not "unknown".
    let zero = StatusReply {
        resources: Some(ProcessResources::default()),
        ..Default::default()
    };
    let back = StatusReply::decode(zero.encode_to_vec().as_slice()).unwrap();
    assert_eq!(back.resources, Some(ProcessResources::default()));
    assert_eq!(
        OldStatusReply::decode(zero.encode_to_vec().as_slice()).unwrap(),
        OldStatusReply::default()
    );
}

#[test]
fn the_new_fields_take_new_numbers_only() {
    // Each new field alone must encode under its own tag (9, 10, 11) and be
    // invisible to the old layout — a reused or renumbered tag would surface
    // as a changed old field here.
    for (reply, tag) in [
        (
            StatusReply {
                peer_id: "x".into(),
                ..Default::default()
            },
            9u8,
        ),
        (
            StatusReply {
                pid: 1,
                ..Default::default()
            },
            10,
        ),
        (
            StatusReply {
                resources: Some(ProcessResources::default()),
                ..Default::default()
            },
            11,
        ),
    ] {
        let bytes = reply.encode_to_vec();
        assert_eq!(bytes[0] >> 3, tag, "field key {:#x}", bytes[0]);
        assert_eq!(
            OldStatusReply::decode(bytes.as_slice()).unwrap(),
            OldStatusReply::default()
        );
    }
}
