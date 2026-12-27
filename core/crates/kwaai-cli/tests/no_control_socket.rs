//! The commands moved onto gRPC in #316 T2 — `status`, `node-health`,
//! `p2p info`, `p2p peers list`, `p2p peers connect` and `vpk discover` —
//! must not reach for the control-socket client again.
//!
//! A source check rather than a runtime one: what is forbidden is the
//! dependency, and a test that only exercised the happy path would not see a
//! fallback branch quietly dialling the socket.
//!
//! `peers connect` included: `--addr` is `ConnectRequest.addr` and
//! `--message` is the `PeerHello` op.
//!
//! #316 T5 added `p2p peers find/send`, `p2p probe`, `vpk tenant *`,
//! `vpk bench`, the rag→Eve storage RPCs, `rag_api`, the `p2p://` unary
//! ollama-proxy / shard-proxy / capacity-lease client paths and
//! `reputation`. Where a file still *serves* a protocol through the control
//! socket (the handler halves of `ollama_proxy.rs`, `capacity_lease.rs`,
//! `shard_cmd.rs`), only the client functions are checked.

use std::path::PathBuf;

/// What using the control socket looks like in source.
const FORBIDDEN: &[&str] = &[
    "kwaai_p2p_daemon",
    "P2PClient",
    "daemon_socket",
    "default_socket_addr",
    "connect_node(",
    "KWAAINET_SOCKET",
];

fn src(file: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The body of `fn <name>` in `source`, braces included. Panics when the
/// function is missing, so a rename cannot turn the check into a no-op.
fn fn_body<'a>(source: &'a str, name: &str) -> &'a str {
    // `fn name(` or, for a generic function, `fn name<`.
    let start = [format!("fn {name}("), format!("fn {name}<")]
        .iter()
        .find_map(|needle| source.find(needle.as_str()))
        .unwrap_or_else(|| panic!("fn {name} not found — update this check"));
    let open = start + source[start..].find('{').expect("a body");
    let mut depth = 0usize;
    for (i, c) in source[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[start..open + i + 1];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces in fn {name}");
}

fn violations(text: &str) -> Vec<&'static str> {
    FORBIDDEN
        .iter()
        .copied()
        .filter(|f| text.contains(f))
        .collect()
}

#[track_caller]
fn assert_clean(what: &str, text: &str) {
    let v = violations(text);
    assert!(v.is_empty(), "{what} uses the control socket: {v:?}");
}

#[test]
fn status_and_node_health_use_grpc_only() {
    // The whole module: both commands live there and nothing else does.
    assert_clean("status_cmd.rs", &src("status_cmd.rs"));
    let main = src("main.rs");
    for arm in ["Command::Status(args) =>", "Command::NodeHealth =>"] {
        let at = main.find(arm).unwrap_or_else(|| panic!("{arm} not found"));
        let arm_text = &main[at..at + main[at..].find("\n        }\n").expect("arm end")];
        assert_clean(arm, arm_text);
        assert!(
            arm_text.contains("status_cmd::"),
            "{arm} dispatches to status_cmd"
        );
    }
}

#[test]
fn p2p_info_and_peers_list_use_grpc_only() {
    let p2p = src("p2p_cmd.rs");
    for f in [
        "info",
        "info_view_from_network",
        "peers_list",
        "rows_from_network",
        "render_info",
        "render_peers_list",
    ] {
        assert_clean(&format!("p2p_cmd::{f}"), fn_body(&p2p, f));
    }
}

#[test]
fn peers_connect_uses_grpc_only() {
    let p2p = src("p2p_cmd.rs");
    let body = fn_body(&p2p, "peers_connect");
    assert_clean("p2p_cmd::peers_connect", body);
    assert_clean("p2p_cmd::dialled_addr", fn_body(&p2p, "dialled_addr"));
    assert_clean("p2p_cmd::render_connect", fn_body(&p2p, "render_connect"));
    // Each step goes over gRPC: --peer, --addr and --message.
    for call in [
        "connect_peer(&dest.to_base58(), None)",
        "connect_peer(&dest.to_base58(), Some(&multiaddr))",
        "peer_hello(",
    ] {
        assert!(body.contains(call), "peers_connect no longer calls {call}");
    }
    // And no side door back to the socket.
    assert!(!body.contains("control_socket"), "{body}");
    assert!(!p2p.contains("mod control_socket"));
}

#[test]
fn vpk_discover_uses_grpc_only() {
    let vpk = src("vpk.rs");
    for f in [
        "discover",
        "entry_from_wire",
        "probed_from_wire",
        "render_discover",
        "render_discover_json",
    ] {
        assert_clean(&format!("vpk::{f}"), fn_body(&vpk, f));
    }
}

#[test]
fn peers_find_send_and_probe_use_grpc_only() {
    let p2p = src("p2p_cmd.rs");
    for f in ["peers_find", "peers_send", "timed_call", "probe"] {
        assert_clean(&format!("p2p_cmd::{f}"), fn_body(&p2p, f));
    }
    // Each reaches the peer through the daemon's Session ops.
    assert!(fn_body(&p2p, "peers_find").contains("dht_find_peer("));
    assert!(fn_body(&p2p, "peers_send").contains("peer_call("));
    assert!(fn_body(&p2p, "timed_call").contains("peer_call("));
    // The whole module: nothing in p2p_cmd.rs dials the socket any more.
    assert_clean("p2p_cmd.rs", &p2p);
}

#[test]
fn vpk_tenant_and_bench_use_grpc_only() {
    let vpk = src("vpk.rs");
    for f in [
        "tenant",
        "p2p_connect",
        "tenant_create",
        "tenant_list",
        "tenant_info",
        "tenant_delete",
    ] {
        assert_clean(&format!("vpk::{f}"), fn_body(&vpk, f));
    }
    assert!(fn_body(&vpk, "p2p_connect").contains("GrpcPeer::connect"));
    assert_clean("vpk.rs", &vpk);
    assert_clean("vpk_bench.rs", &src("vpk_bench.rs"));
}

#[test]
fn rag_storage_rpcs_and_rag_api_use_grpc_only() {
    let rag = src("rag_cmd.rs");
    assert_clean("rag_cmd.rs", &rag);
    assert!(
        rag.contains("GrpcPeer::connect"),
        "rag reaches Eves via GrpcPeer"
    );
    assert_clean("rag_api.rs", &src("rag_api.rs"));
}

#[test]
fn p2p_url_client_paths_use_grpc_only() {
    // These files still register handlers with the control socket, so the
    // check is per client function.
    let proxy = src("ollama_proxy.rs");
    for f in [
        "resolve_inference_urls",
        "start_proxy_with_proto",
        "renegotiate",
        "handle_connection",
        "probe_shard_proxy",
    ] {
        assert_clean(&format!("ollama_proxy::{f}"), fn_body(&proxy, f));
    }
    let lease = src("capacity_lease.rs");
    let negotiate = fn_body(&lease, "negotiate_lease_unary");
    assert_clean("capacity_lease::negotiate_lease_unary", negotiate);
    assert!(negotiate.contains("GrpcPeer"));
    let shard = src("shard_cmd.rs");
    assert_clean(
        "shard_cmd::discover_inference_peer",
        fn_body(&shard, "discover_inference_peer"),
    );
    // The peer handle itself.
    assert_clean("peer_rpc/grpc.rs", &src("peer_rpc/grpc.rs"));
}

#[test]
fn reputation_uses_grpc_only() {
    let rep = src("reputation_cmd.rs");
    assert_clean("reputation_cmd.rs", &rep);
    for call in ["reputation_list(", "reputation_reset("] {
        assert!(rep.contains(call), "reputation_cmd no longer calls {call}");
    }
}

#[test]
fn the_check_catches_a_control_socket_call() {
    // Positive control: the same check, on source that does use the socket.
    let bad = "async fn info() -> Result<()> {\n    let c = P2PClient::connect(&daemon_socket()).await?;\n}\n";
    assert_eq!(
        violations(fn_body(bad, "info")),
        ["P2PClient", "daemon_socket"]
    );
    let caught = std::panic::catch_unwind(|| assert_clean("bad", fn_body(bad, "info")));
    assert!(caught.is_err());
    // A function that is not there is a failure, not a pass.
    assert!(std::panic::catch_unwind(|| fn_body(bad, "peers_list").len()).is_err());
    // A generic function is found too.
    let generic = "fn find<P: PeerRpc>(p: P) {\n    P2PClient::x();\n}\n";
    assert_eq!(violations(fn_body(generic, "find")), ["P2PClient"]);
}
