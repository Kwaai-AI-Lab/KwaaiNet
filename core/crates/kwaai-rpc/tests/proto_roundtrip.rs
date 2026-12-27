//! Proto round-trip tests for the kwaai.v1 wire types.
//!
//! These exist to catch accidental field renumbering in `proto/kwaai.proto`.
//! Once the GUI and any third-party clients are pinned to a particular
//! ChatMessage / ChatToken encoding, renumbering a field (or repurposing a
//! tag) would silently break the wire. Round-tripping every documented field
//! — including the `optional` ones in both their Some and None states — is
//! the cheapest way to make that breakage loud at CI time.
//!
//! NB: prost emits `Option<T>` for proto3 `optional` fields. The contract we
//! lock down here is:
//!   * a `Some(value)` encodes to a non-empty body and decodes back to the
//!     same `Some(value)` (no value loss);
//!   * a `None` produces a body that omits the tag entirely and decodes back
//!     to `None` (we are NOT silently widening absent-vs-empty).

use kwaai_rpc::v1::{
    client_frame, conversation_cache, server_frame, ChatMessage, ChatToken, ClientFrame,
    ConnectedPeer, ConversationCache, DhtKnownKey, DhtRecord, DhtRecordKind, DhtRecordsReply,
    DhtRecordsRequest, DhtRole, DhtSubkey, DhtValueView, KadStatus, NetworkRequest, NetworkUpdate,
    PeerConnKind, RoutingPeer, SelfStatus, ServerFrame, UpdateReason,
};
use prost::Message;

/// `ChatMessage` with every field set, including `conversation_id`.
///
/// Guards against:
///   - `content` / `role` losing data (tags 1, 2)
///   - `optional string conversation_id` (tag 3) being dropped or remapped.
#[test]
fn chat_message_roundtrip_all_fields_set() {
    let original = ChatMessage {
        content: "Hello, daemon. How many transformer blocks do you serve?".to_string(),
        role: "user".to_string(),
        conversation_id: Some("conv-abc-123".to_string()),
    };

    let bytes = original.encode_to_vec();
    assert!(!bytes.is_empty(), "encoded ChatMessage must not be empty");

    let decoded = ChatMessage::decode(bytes.as_slice()).expect("decode ChatMessage");
    assert_eq!(
        decoded.content, original.content,
        "content survives round-trip"
    );
    assert_eq!(decoded.role, original.role, "role survives round-trip");
    assert_eq!(
        decoded.conversation_id, original.conversation_id,
        "optional conversation_id (tag 3) survives as Some(..)"
    );
    assert_eq!(
        decoded, original,
        "full ChatMessage equality after round-trip"
    );
}

/// `ChatMessage` with `conversation_id = None`. Guards the absent-vs-empty
/// distinction: an unset optional must decode back as `None`, not
/// `Some("".to_string())`.
#[test]
fn chat_message_roundtrip_optional_unset() {
    let original = ChatMessage {
        content: "ping".to_string(),
        role: "system".to_string(),
        conversation_id: None,
    };

    let bytes = original.encode_to_vec();
    let decoded = ChatMessage::decode(bytes.as_slice()).expect("decode ChatMessage");
    assert_eq!(
        decoded.conversation_id, None,
        "absent optional stays absent"
    );
    assert_eq!(decoded, original);
}

/// `ChatToken` mid-stream (typical streaming chunk): non-terminal token, no
/// finish_reason. Covers tags 1, 2 and the `None` state of tag 3.
#[test]
fn chat_token_roundtrip_streaming_chunk() {
    let original = ChatToken {
        text: "Sure, ".to_string(),
        done: false,
        finish_reason: None,
    };

    let bytes = original.encode_to_vec();
    let decoded = ChatToken::decode(bytes.as_slice()).expect("decode ChatToken");
    assert_eq!(decoded.text, original.text);
    assert!(!decoded.done, "done bool stays false");
    assert_eq!(decoded.finish_reason, None, "absent optional stays absent");
    assert_eq!(decoded, original);
}

/// Terminal `ChatToken` with `done = true` and `finish_reason = Some("stop")`.
/// Pins down the EOS framing the server emits at the end of every Chat reply.
#[test]
fn chat_token_roundtrip_terminal_with_finish_reason() {
    let original = ChatToken {
        text: String::new(),
        done: true,
        finish_reason: Some("stop".to_string()),
    };

    let bytes = original.encode_to_vec();
    let decoded = ChatToken::decode(bytes.as_slice()).expect("decode ChatToken");
    assert!(decoded.done, "done bool stays true");
    assert_eq!(
        decoded.finish_reason.as_deref(),
        Some("stop"),
        "finish_reason value preserved"
    );
    assert_eq!(decoded, original);
}

/// Spot-check that we are encoding a *known wire tag* for `conversation_id`.
/// Proto3 tag 3 + LEN wire type (2) yields a key byte of `(3 << 3) | 2 = 0x1a`.
/// If somebody renumbers `conversation_id` to a different tag, this byte
/// disappears from the encoding and the assertion trips — flagging the
/// breakage even if every other test still passes.
///
/// We only check the prefix: the rest of the encoded message depends on the
/// other fields we set.
#[test]
fn chat_message_conversation_id_wire_tag_is_stable() {
    // Minimal payload: only conversation_id present, so the encoded bytes
    // contain exactly the tag-3 key, the length, and the UTF-8 bytes.
    let msg = ChatMessage {
        content: String::new(),
        role: String::new(),
        conversation_id: Some("x".to_string()),
    };
    let bytes = msg.encode_to_vec();

    // Expected: [0x1a, 0x01, b'x']
    //   0x1a = (tag=3 << 3) | wire_type=2 (LEN)
    //   0x01 = length-prefix of the embedded string ("x")
    //   b'x' = the payload
    assert_eq!(
        bytes.as_slice(),
        &[0x1a, 0x01, b'x'],
        "conversation_id must serialise at proto tag 3 (key byte 0x1a)"
    );
}

/// Same idea for `ChatToken.finish_reason` (proto tag 3) — guards against a
/// silent renumber of the terminal-token reason field.
#[test]
fn chat_token_finish_reason_wire_tag_is_stable() {
    let token = ChatToken {
        text: String::new(),
        done: false,
        finish_reason: Some("y".to_string()),
    };
    let bytes = token.encode_to_vec();

    assert_eq!(
        bytes.as_slice(),
        &[0x1a, 0x01, b'y'],
        "finish_reason must serialise at proto tag 3 (key byte 0x1a)"
    );
}

/// `ConnectedPeer` round-trip with every field populated.
///
/// The three enrichment fields (`protocols`, `rtt_ms`, `agent_version`) fill
/// in from identify and ping *after* a connection establishes, so the empty
/// state is meaningful and is covered separately below.
#[test]
fn connected_peer_roundtrip_all_fields_set() {
    let original = ConnectedPeer {
        peer_id: "12D3KooWExampleBootstrapPeerIdBase58".to_string(),
        addr: "/ip4/198.18.0.10/tcp/8000".to_string(),
        kind: PeerConnKind::Direct as i32,
        direction: "outbound".to_string(),
        is_bootstrap: true,
        is_trusted_relay: false,
        protocols: vec![
            "/ipfs/kad/1.0.0".to_string(),
            "/libp2p/circuit/relay/0.2.0/hop".to_string(),
        ],
        rtt_ms: 42,
        agent_version: "kwaainet/0.5.4".to_string(),
        via: String::new(),
        dcutr: false,
        // Consistent with the kad protocol advertised above: a peer that
        // speaks kad is a DHT server.
        dht_role: DhtRole::Server as i32,
    };

    let decoded = ConnectedPeer::decode(original.encode_to_vec().as_slice())
        .expect("ConnectedPeer must decode from its own encoding");
    assert_eq!(decoded, original);
}

/// A freshly established connection: identify and ping have not completed, so
/// the enrichment fields are empty/zero.
///
/// This pins the "not yet known" encoding. `rtt_ms == 0` must mean "no ping has
/// completed", never "zero latency", and an empty `protocols` must not be
/// confused with "speaks nothing" — a client rendering these needs the
/// distinction to survive the wire.
#[test]
fn connected_peer_roundtrip_before_identify() {
    let original = ConnectedPeer {
        peer_id: "12D3KooWExampleFreshlyConnectedPeer".to_string(),
        addr: "/ip4/192.168.1.10/tcp/4001".to_string(),
        kind: PeerConnKind::Relay as i32,
        direction: "inbound".to_string(),
        is_bootstrap: false,
        is_trusted_relay: false,
        protocols: vec![],
        rtt_ms: 0,
        agent_version: String::new(),
        via: String::new(),
        dcutr: false,
        // Identify has not run, so the role is genuinely not known yet —
        // the same "not yet known" state this test exists to pin.
        dht_role: DhtRole::Unknown as i32,
    };

    let decoded = ConnectedPeer::decode(original.encode_to_vec().as_slice())
        .expect("ConnectedPeer must decode from its own encoding");
    assert_eq!(decoded, original);
    assert!(decoded.protocols.is_empty());
    assert_eq!(decoded.rtt_ms, 0);
}

/// `NetworkUpdate` carrying all three sections.
///
/// Guards the section tags against renumbering: `self_status` (3),
/// `connected` (4) and `routing` (5) are what the GUI's Network page binds to.
#[test]
fn network_update_roundtrip_all_sections() {
    let original = NetworkUpdate {
        server_time: "2026-08-01T12:00:00Z".to_string(),
        reason: UpdateReason::Reachability as i32,
        self_status: Some(SelfStatus {
            peer_id: "12D3KooWExampleSelfPeerId".to_string(),
            reachability: "private".to_string(),
            reachability_source: "autonat".to_string(),
            using_relay: true,
            announceable: true,
            listen_addrs: vec!["/ip4/0.0.0.0/tcp/4001".to_string()],
            observed_addrs: vec!["/ip4/203.0.113.7/tcp/4001".to_string()],
            relay_addrs: vec!["/ip4/198.18.0.50/tcp/4001/p2p-circuit".to_string()],
            local_protocols: vec![
                "/ipfs/kad/1.0.0".to_string(),
                "/kwaai/inference/1.0.0".to_string(),
            ],
            // A node can be private on v4 and listening on v6 at once.
            ipv6: "active".to_string(),
        }),
        connected: vec![ConnectedPeer {
            peer_id: "12D3KooWExamplePeerA".to_string(),
            addr: "/ip4/198.18.0.10/tcp/8000".to_string(),
            kind: PeerConnKind::Direct as i32,
            direction: "outbound".to_string(),
            is_bootstrap: true,
            is_trusted_relay: false,
            protocols: vec!["/ipfs/kad/1.0.0".to_string()],
            rtt_ms: 7,
            agent_version: "kwaainet/0.5.4".to_string(),
            via: String::new(),
            dcutr: false,
            dht_role: DhtRole::Server as i32,
        }],
        routing: vec![
            RoutingPeer {
                peer_id: "12D3KooWExamplePeerA".to_string(),
                connected: true,
                is_bootstrap: false,
                addrs: vec!["/ip4/198.18.0.10/tcp/8000".to_string()],
                ..Default::default()
            },
            RoutingPeer {
                peer_id: "12D3KooWExampleKnownButOffline".to_string(),
                connected: false,
                is_bootstrap: false,
                // A routing entry keeps its addresses after the connection
                // drops — that is what makes it dialable again later.
                addrs: vec!["/ip4/198.18.0.99/tcp/8000".to_string()],
                ..Default::default()
            },
        ],
        bootstrap_total: 2,
        bootstrap_reachable: 1,
    };

    let decoded = NetworkUpdate::decode(original.encode_to_vec().as_slice())
        .expect("NetworkUpdate must decode from its own encoding");
    assert_eq!(decoded, original);
}

/// The routing table legitimately holds peers we are not connected to, and a
/// young node has connections but an empty table. Neither set contains the
/// other, so both edges must survive the wire.
#[test]
fn network_update_roundtrip_disjoint_peer_sets() {
    // Connections established, kad still in client mode: empty routing table.
    let young = NetworkUpdate {
        server_time: "2026-08-01T12:00:00Z".to_string(),
        reason: UpdateReason::Tick as i32,
        self_status: Some(SelfStatus {
            reachability: "unknown".to_string(),
            announceable: false,
            ..Default::default()
        }),
        connected: vec![ConnectedPeer {
            peer_id: "12D3KooWExamplePeerA".to_string(),
            ..Default::default()
        }],
        routing: vec![],
        ..Default::default()
    };
    let decoded = NetworkUpdate::decode(young.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded, young);
    assert!(decoded.routing.is_empty());
    assert_eq!(decoded.connected.len(), 1);

    // The converse: a routing entry for a peer we hold no connection to.
    let known_not_connected = NetworkUpdate {
        server_time: "2026-08-01T12:00:00Z".to_string(),
        reason: UpdateReason::Peers as i32,
        self_status: None,
        connected: vec![],
        routing: vec![RoutingPeer {
            peer_id: "12D3KooWExampleKnownButOffline".to_string(),
            connected: false,
            is_bootstrap: false,
            // Deliberately empty: a routing entry carrying no address is
            // the degenerate case a client has to be able to distinguish,
            // and an empty list must survive the wire as one.
            addrs: vec![],
            ..Default::default()
        }],
        ..Default::default()
    };
    let decoded =
        NetworkUpdate::decode(known_not_connected.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded, known_not_connected);
}

/// The k-bucket detail the DHT-entry dialog renders.
///
/// `last_contact_secs` is `optional`, and absent is a real state — a routing
/// entry seeded from a configured address before any dial succeeded. Proto3
/// erases a zero-valued scalar, so without the `optional` keyword "never
/// connected" and "connected this very second" would arrive identical.
#[test]
fn routing_peer_roundtrip_kad_detail() {
    let never_dialed = RoutingPeer {
        peer_id: "12D3KooWExampleSeeded".to_string(),
        connected: false,
        kad_status: KadStatus::Disconnected as i32,
        bucket: 255,
        bucket_entries: 20,
        bucket_capacity: 20,
        bucket_pending: true,
        distance: "f".repeat(64),
        last_contact_secs: None,
        ..Default::default()
    };
    let decoded = RoutingPeer::decode(never_dialed.encode_to_vec().as_slice())
        .expect("RoutingPeer must decode from its own encoding");
    assert_eq!(decoded, never_dialed);
    assert_eq!(decoded.last_contact_secs, None);

    let just_now = RoutingPeer {
        last_contact_secs: Some(0),
        ..never_dialed.clone()
    };
    let decoded = RoutingPeer::decode(just_now.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded.last_contact_secs, Some(0));
}

/// `UpdateReason::Tick` is the proto3 zero value, so it occupies no bytes on
/// the wire. That is deliberate — but it means a client cannot distinguish
/// "reason was TICK" from "sender predates the field". Pin the two facts that
/// matter: TICK is the default, and every other reason survives the round trip.
#[test]
fn update_reason_tick_is_the_zero_value() {
    let tick = NetworkUpdate {
        reason: UpdateReason::Tick as i32,
        ..Default::default()
    };
    assert!(
        tick.encode_to_vec().is_empty(),
        "an otherwise-empty NetworkUpdate with reason=TICK must encode to zero bytes"
    );

    for reason in [
        UpdateReason::Reachability,
        UpdateReason::Peers,
        UpdateReason::Heartbeat,
    ] {
        let msg = NetworkUpdate {
            reason: reason as i32,
            ..Default::default()
        };
        let decoded = NetworkUpdate::decode(msg.encode_to_vec().as_slice()).expect("must decode");
        assert_eq!(
            decoded.reason, reason as i32,
            "{reason:?} must survive the round trip"
        );
    }
}

/// The Session envelope slot. `NetworkRequest` rides at oneof tag 17 on
/// ClientFrame and `NetworkUpdate` at tag 17 on ServerFrame; the GUI dispatches
/// on exactly those, and tags 10-16 are already spoken for by other operations.
#[test]
fn network_frames_occupy_oneof_tag_17() {
    let req = ClientFrame {
        id: 1,
        body: Some(client_frame::Body::Network(NetworkRequest {
            subscribe: true,
            interval_secs: 5,
        })),
    };
    let decoded =
        ClientFrame::decode(req.encode_to_vec().as_slice()).expect("ClientFrame must decode");
    assert!(
        matches!(decoded.body, Some(client_frame::Body::Network(_))),
        "NetworkRequest must ride in the ClientFrame.network oneof arm"
    );

    // Tag 17, wire type 2 (LEN) => (17 << 3) | 2 = 138 => varint [0x8a, 0x01].
    let body_only = ClientFrame {
        id: 0,
        body: Some(client_frame::Body::Network(NetworkRequest::default())),
    };
    assert_eq!(
        body_only.encode_to_vec().as_slice(),
        &[0x8a, 0x01, 0x00],
        "ClientFrame.network must serialise at proto tag 17"
    );

    let update = ServerFrame {
        id: 1,
        body: Some(server_frame::Body::Network(NetworkUpdate::default())),
    };
    assert_eq!(
        update.encode_to_vec().as_slice(),
        &[0x08, 0x01, 0x8a, 0x01, 0x00],
        "ServerFrame.network must serialise at proto tag 17"
    );
}

/// A dictionary record with its subkey breakdown — the shape every per-block
/// key really has. The `optional` fields would lose meaning if widened to
/// 0/empty: an unbounded dictionary would read as capped at zero.
#[test]
fn dht_record_roundtrip_dictionary_with_subkeys() {
    let original = DhtRecord {
        key_id: "5b7a1c0f".repeat(5),
        key_name: "Qwen3-8B.0".to_string(),
        kind: DhtRecordKind::Dictionary as i32,
        in_cache: false,
        // Three held, two returned: the third was withheld from the reply.
        subkey_count: 3,
        value_bytes: 413,
        expiration: 1_788_000_000.5,
        expires_in_secs: 317.25,
        latest_expiration: Some(1_788_000_090.0),
        dict_maxsize: Some(1_048_576),
        value: None,
        subkeys: vec![
            DhtSubkey {
                subkey: "\"12D3KooWExampleA\"".to_string(),
                expiration: 1_788_000_000.5,
                expires_in_secs: 317.25,
                value_bytes: 206,
                value: Some(DhtValueView {
                    msgpack_type: "ext".to_string(),
                    rendered: r#"{"$ext":64,"value":[2,1.5,{"start_block":0}]}"#.to_string(),
                    raw_bytes: 206,
                    ext_code: Some(64),
                    decoded: true,
                }),
            },
            DhtSubkey {
                // Independent expiration: a subkey outliving its record is
                // normal, and the countdown must be able to go negative.
                subkey: "\"12D3KooWExampleB\"".to_string(),
                expiration: 1_787_999_900.0,
                expires_in_secs: -82.75,
                value_bytes: 1,
                value: Some(DhtValueView {
                    msgpack_type: "undecodable".to_string(),
                    rendered: "c1".to_string(),
                    raw_bytes: 1,
                    ext_code: None,
                    decoded: false,
                }),
            },
        ],
        values_truncated: true,
    };

    let decoded = DhtRecord::decode(original.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded, original);
    assert!(decoded.values_truncated);
    assert_eq!(decoded.subkeys[1].expires_in_secs, -82.75);
    assert_eq!(
        decoded.subkeys[0].value.as_ref().unwrap().ext_code,
        Some(64)
    );
}

/// A regular record must be distinguishable from a one-entry dictionary: the
/// value lives on the record and the dictionary-only fields are absent.
#[test]
fn dht_record_roundtrip_regular_value_absent_optionals() {
    let original = DhtRecord {
        key_id: "00".repeat(20),
        // Unnamed is the normal case for a record replicated onto us: the id
        // is a hash and there is nothing to invert.
        key_name: String::new(),
        kind: DhtRecordKind::Regular as i32,
        in_cache: true,
        subkey_count: 0,
        // msgpack bin8 of two non-UTF-8 bytes: c4 02 ff fe.
        value_bytes: 4,
        expiration: 1_788_000_000.0,
        expires_in_secs: 5.0,
        latest_expiration: None,
        dict_maxsize: None,
        value: Some(DhtValueView {
            msgpack_type: "bin".to_string(),
            rendered: r#"{"$hex":"fffe"}"#.to_string(),
            raw_bytes: 4,
            ext_code: None,
            decoded: true,
        }),
        subkeys: vec![],
        values_truncated: false,
    };

    let decoded = DhtRecord::decode(original.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded, original);
    assert!(decoded.latest_expiration.is_none());
    assert!(decoded.dict_maxsize.is_none());
    assert!(decoded.subkeys.is_empty());
}

/// The new body must serialise at tag 26, asserted as wire bytes:
/// a decode-back-into-the-same-variant check passes for any tag protoc
/// accepts, so only the bytes catch a renumbering.
#[test]
fn dht_frames_occupy_oneof_tag_26() {
    // Tag 26, wire type 2 (LEN) => (26 << 3) | 2 = 210 => varint [0xd2, 0x01].
    let records_req = ClientFrame {
        id: 0,
        body: Some(client_frame::Body::DhtRecords(DhtRecordsRequest::default())),
    };
    assert_eq!(
        records_req.encode_to_vec().as_slice(),
        &[0xd2, 0x01, 0x00],
        "ClientFrame.dht_records must serialise at proto tag 26"
    );

    let records_reply = ServerFrame {
        id: 1,
        body: Some(server_frame::Body::DhtRecords(DhtRecordsReply::default())),
    };
    assert_eq!(
        records_reply.encode_to_vec().as_slice(),
        &[0x08, 0x01, 0xd2, 0x01, 0x00],
        "ServerFrame.dht_records must serialise at proto tag 26"
    );
}

/// `limit` bounds a listing and `total_records` says when it was cut short.
#[test]
fn dht_records_roundtrip_carries_the_listing_bounds() {
    let req = ClientFrame {
        id: 26,
        body: Some(client_frame::Body::DhtRecords(DhtRecordsRequest {
            include_values: true,
            key_ids: vec!["ab".repeat(20)],
            limit: 250,
        })),
    };
    let decoded = ClientFrame::decode(req.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded, req);

    let reply = ServerFrame {
        id: 26,
        body: Some(server_frame::Body::DhtRecords(DhtRecordsReply {
            server_time: "2026-09-03T12:00:00.000Z".to_string(),
            records: vec![DhtRecord {
                key_id: "cd".repeat(20),
                ..Default::default()
            }],
            known_keys: vec![DhtKnownKey {
                name: "_petals.models".to_string(),
                key_id: "ab".repeat(20),
            }],
            // One row returned out of many matched: the truncation signal.
            total_records: 12_043,
            values_truncated: true,
        })),
    };
    let decoded = ServerFrame::decode(reply.encode_to_vec().as_slice()).expect("must decode");
    assert_eq!(decoded, reply);
    let Some(server_frame::Body::DhtRecords(r)) = decoded.body else {
        panic!("wrong arm");
    };
    assert!(r.records.len() < r.total_records as usize);
}

/// Tag 29 asserted as bytes, like tag 26 above; 27 and 28 are held by parked branches.
#[test]
fn conversation_cache_occupies_oneof_tag_29() {
    // (29 << 3) | 2 = 234 => varint [0xea, 0x01].
    let frame = ServerFrame {
        id: 1,
        body: Some(server_frame::Body::ConversationCache(
            ConversationCache::default(),
        )),
    };
    assert_eq!(
        frame.encode_to_vec().as_slice(),
        &[0x08, 0x01, 0xea, 0x01, 0x00]
    );
}

/// Both optionals survive as set and as absent.
#[test]
fn conversation_cache_roundtrip() {
    for (expires, reason) in [
        (Some(1_765_000_000_000), Some("KV_MISS".to_string())),
        (None, None),
    ] {
        let frame = ServerFrame {
            id: 4,
            body: Some(server_frame::Body::ConversationCache(ConversationCache {
                conversation_id: "c-1".into(),
                state: conversation_cache::State::Partial as i32,
                cached_tokens: 900,
                reused_tokens: 850,
                prefill_tokens: 40,
                expires_at_unix_ms: expires,
                miss_reason: reason,
            })),
        };
        let decoded = ServerFrame::decode(frame.encode_to_vec().as_slice()).expect("must decode");
        assert_eq!(decoded, frame);
    }
}

// ---------------------------------------------------------------------------
// Config ops (#316 T4): ClientFrame 40-42, ServerFrame 40-41
// ---------------------------------------------------------------------------

/// Each config op rides its own oneof tag, asserted as wire bytes (a
/// decode-back check passes for any tag protoc accepts).
/// (tag << 3) | 2 as a varint: 40 => [0xc2, 0x02], 41 => [0xca, 0x02],
/// 42 => [0xd2, 0x02].
#[test]
fn config_frames_occupy_oneof_tags_40_to_42() {
    use kwaai_rpc::v1::{
        ConfigChange, ConfigGetReply, ConfigGetRequest, ConfigReloadRequest, ConfigSetRequest,
    };
    let client = |body| {
        ClientFrame {
            id: 0,
            body: Some(body),
        }
        .encode_to_vec()
    };
    assert_eq!(
        client(client_frame::Body::ConfigGet(ConfigGetRequest::default())),
        vec![0xc2, 0x02, 0x00],
        "ClientFrame.config_get must serialise at proto tag 40"
    );
    assert_eq!(
        client(client_frame::Body::ConfigSet(ConfigSetRequest::default())),
        vec![0xca, 0x02, 0x00],
        "ClientFrame.config_set must serialise at proto tag 41"
    );
    assert_eq!(
        client(client_frame::Body::ConfigReload(
            ConfigReloadRequest::default()
        )),
        vec![0xd2, 0x02, 0x00],
        "ClientFrame.config_reload must serialise at proto tag 42"
    );

    let server = |body| {
        ServerFrame {
            id: 1,
            body: Some(body),
        }
        .encode_to_vec()
    };
    assert_eq!(
        server(server_frame::Body::ConfigGet(ConfigGetReply::default())),
        vec![0x08, 0x01, 0xc2, 0x02, 0x00],
        "ServerFrame.config_get must serialise at proto tag 40"
    );
    assert_eq!(
        server(server_frame::Body::ConfigChange(ConfigChange::default())),
        vec![0x08, 0x01, 0xca, 0x02, 0x00],
        "ServerFrame.config_change must serialise at proto tag 41"
    );
}

#[test]
fn config_set_request_roundtrip_all_forms() {
    use kwaai_rpc::v1::{ConfigEntry, ConfigSetRequest};
    let original = ConfigSetRequest {
        entries: vec![
            ConfigEntry {
                key: "shard.max_tokens".into(),
                value: "99".into(),
            },
            ConfigEntry {
                key: "blocks".into(),
                value: "3".into(),
            },
        ],
        document: "shard:\n  max_tokens: null\n".into(),
        unset: vec!["public_name".into()],
    };
    let frame = ClientFrame {
        id: 9,
        body: Some(client_frame::Body::ConfigSet(original.clone())),
    };
    let decoded = ClientFrame::decode(frame.encode_to_vec().as_slice()).expect("decode");
    assert_eq!(decoded.id, 9);
    match decoded.body {
        Some(client_frame::Body::ConfigSet(got)) => assert_eq!(got, original),
        other => panic!("expected config_set, got {other:?}"),
    }
}

#[test]
fn config_change_roundtrip() {
    use kwaai_rpc::v1::ConfigChange;
    let original = ConfigChange {
        changed: vec!["blocks".into(), "shard.max_tokens".into()],
        restart_required: vec!["blocks".into()],
        restart_pending: vec!["blocks".into(), "model".into()],
    };
    let decoded = ConfigChange::decode(original.encode_to_vec().as_slice()).expect("decode");
    assert_eq!(decoded, original);
    // An empty change (nothing changed) is an empty body, not an error.
    assert!(ConfigChange::default().encode_to_vec().is_empty());
}

/// `file_value` / `effective_value` are proto3 `optional`: absent means the
/// key is unset, and must not widen to `Some("")`.
#[test]
fn config_get_reply_keeps_absent_values_absent() {
    use kwaai_rpc::v1::{ConfigGetReply, ConfigGetRequest};
    let set = ConfigGetReply {
        file_yaml: "blocks: 3\n".into(),
        effective_yaml: "blocks: 4\n".into(),
        restart_pending: vec!["blocks".into()],
        key: "blocks".into(),
        file_value: Some("3".into()),
        effective_value: Some("4".into()),
    };
    assert_eq!(
        ConfigGetReply::decode(set.encode_to_vec().as_slice()).unwrap(),
        set
    );
    let unset = ConfigGetReply {
        key: "port".into(),
        effective_value: Some("8080".into()),
        file_value: None,
        ..Default::default()
    };
    let back = ConfigGetReply::decode(unset.encode_to_vec().as_slice()).unwrap();
    assert_eq!(back.file_value, None, "an unset key stays absent");
    assert_eq!(back.effective_value.as_deref(), Some("8080"));
    // Empty is distinct from absent.
    let empty = ConfigGetReply {
        file_value: Some(String::new()),
        ..Default::default()
    };
    assert_eq!(
        ConfigGetReply::decode(empty.encode_to_vec().as_slice())
            .unwrap()
            .file_value,
        Some(String::new())
    );
    let req = ConfigGetRequest {
        key: "shard.max_tokens".into(),
    };
    assert_eq!(
        ConfigGetRequest::decode(req.encode_to_vec().as_slice()).unwrap(),
        req
    );
}

/// What an older daemon sees: its ClientFrame has no arm at 40-42, so prost
/// drops the field and the frame decodes with no body. That is why the CLI
/// treats INVALID_ARGUMENT "ClientFrame missing body" as "this node predates
/// the config ops". Modelled with a frame that knows only `ping`.
#[test]
fn an_older_daemon_decodes_a_config_frame_as_a_missing_body() {
    #[derive(Clone, PartialEq, prost::Message)]
    struct OldClientFrame {
        #[prost(uint64, tag = "1")]
        id: u64,
        #[prost(oneof = "old::Body", tags = "10")]
        body: Option<old::Body>,
    }
    mod old {
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Body {
            #[prost(message, tag = "10")]
            Ping(kwaai_rpc::v1::PingRequest),
        }
    }

    for body in [
        client_frame::Body::ConfigGet(Default::default()),
        client_frame::Body::ConfigSet(kwaai_rpc::v1::ConfigSetRequest {
            entries: vec![kwaai_rpc::v1::ConfigEntry {
                key: "blocks".into(),
                value: "3".into(),
            }],
            ..Default::default()
        }),
        client_frame::Body::ConfigReload(Default::default()),
    ] {
        let bytes = ClientFrame {
            id: 5,
            body: Some(body),
        }
        .encode_to_vec();
        let old = OldClientFrame::decode(bytes.as_slice()).expect("an old daemon still decodes it");
        assert_eq!(
            old.id, 5,
            "the id survives, so the error reaches the caller"
        );
        assert_eq!(old.body, None, "the unknown arm is dropped");
    }

    // Positive control: the old frame does decode an arm it knows.
    let ping = ClientFrame {
        id: 6,
        body: Some(client_frame::Body::Ping(
            kwaai_rpc::v1::PingRequest::default(),
        )),
    }
    .encode_to_vec();
    let old = OldClientFrame::decode(ping.as_slice()).unwrap();
    assert!(matches!(old.body, Some(old::Body::Ping(_))));
}
