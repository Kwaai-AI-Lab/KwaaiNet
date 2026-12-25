//! The commands moved onto gRPC in #316 T2 — `status`, `node-health`,
//! `p2p info`, `p2p peers list`, `p2p peers connect` and `vpk discover` —
//! must not reach for the control-socket client again.
//!
//! A source check rather than a runtime one: what is forbidden is the
//! dependency, and a test that only exercised the happy path would not see a
//! fallback branch quietly dialling the socket.
//!
//! One documented exception: `peers connect --addr` and `--message` have no
//! gRPC operation (`Connect` takes only a peer id; nothing calls a peer's
//! unary handler), so they stay on the control socket through the two
//! functions of `p2p_cmd::control_socket`. That surface is pinned here so it
//! cannot grow without this file changing.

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
    let needle = format!("fn {name}(");
    let start = source
        .find(&needle)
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
fn peers_connect_uses_grpc_but_for_its_two_documented_steps() {
    let p2p = src("p2p_cmd.rs");
    let body = fn_body(&p2p, "peers_connect");
    assert_clean("p2p_cmd::peers_connect", body);
    assert!(
        body.contains("connect_peer(&dest.to_base58())"),
        "--peer dials over gRPC"
    );

    // The only control-socket calls left are the two that gRPC cannot make.
    let calls: Vec<&str> = body
        .match_indices("control_socket::")
        .map(|(i, _)| {
            let rest = &body[i + "control_socket::".len()..];
            &rest[..rest.find('(').unwrap()]
        })
        .collect();
    assert_eq!(calls, ["dial_addr", "send_hello"], "{body}");

    // And that module offers nothing else.
    let module = &p2p[p2p
        .find("mod control_socket {")
        .expect("control_socket module")..];
    let module = fn_body_like_block(module);
    let public: Vec<&str> = module
        .match_indices("pub(super) async fn ")
        .map(|(i, m)| {
            let rest = &module[i + m.len()..];
            &rest[..rest.find('(').unwrap()]
        })
        .collect();
    assert_eq!(public, ["dial_addr", "send_hello"]);
}

/// The `{ … }` block that starts at the first brace of `text`.
fn fn_body_like_block(text: &str) -> &str {
    let open = text.find('{').unwrap();
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &text[..open + i + 1];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced block");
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
}
