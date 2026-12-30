//! CI guard: nothing the gRPC service runs may dial the control socket.
//!
//! The daemon is the control socket's *server*. Code running inside it that
//! opens a `P2PClient` dials its own socket over loopback, which is the loop
//! [`super`] exists to remove (#316, T1). This scans the source of the gRPC
//! service's call graph and fails if any of it names `P2PClient` or works the
//! socket address out with `daemon_socket()`.
//!
//! Two scopes, because some files are shared with the CLI:
//!
//! - [`DAEMON_FILES`] run only behind the gRPC handlers (or are generic over
//!   [`super::PeerRpc`]): the whole file is checked.
//! - [`DAEMON_FNS`] live in files that also hold CLI commands, which may keep
//!   their own `P2PClient` until T2/T3/T5: only the named functions are.
//!
//! A new callee of a gRPC handler in a shared file has to be added to
//! [`DAEMON_FNS`]. Every name listed must be found, and the scanner must find
//! the `P2PClient::connect` that a CLI command still holds (the positive
//! control), so a rename or a broken scanner fails here rather than passing
//! by matching nothing.
//!
//! `peer_rpc/p2p_client.rs` is deliberately absent: it is the `P2PClient`
//! implementation of the trait, which only out-of-process callers reach.

/// Files whose every line is daemon-side. Paths are relative to `src/`.
const DAEMON_FILES: &[(&str, &str)] = &[
    ("grpc_server.rs", include_str!("../grpc_server.rs")),
    ("peer_rpc/mod.rs", include_str!("mod.rs")),
    ("routing/mod.rs", include_str!("../routing/mod.rs")),
    ("routing/star.rs", include_str!("../routing/star.rs")),
    ("routing/hop.rs", include_str!("../routing/hop.rs")),
    (
        "routing/conversation_cache.rs",
        include_str!("../routing/conversation_cache.rs"),
    ),
    (
        "routing/forward_chain/mod.rs",
        include_str!("../routing/forward_chain/mod.rs"),
    ),
    (
        "routing/forward_chain/wire.rs",
        include_str!("../routing/forward_chain/wire.rs"),
    ),
    ("block_rpc.rs", include_str!("../block_rpc.rs")),
    ("storage_rpc.rs", include_str!("../storage_rpc.rs")),
];

const SHARD_CMD: &str = include_str!("../shard_cmd.rs");
const VPK: &str = include_str!("../vpk.rs");
const RAG_CMD: &str = include_str!("../rag_cmd.rs");
const LLAMA_LOCAL: &str = include_str!("../llama_local.rs");

/// Functions the gRPC handlers reach in files shared with the CLI.
const DAEMON_FNS: &[(&str, &str, &str)] = &[
    // ShardRun
    ("shard_cmd.rs", SHARD_CMD, "run_streaming"),
    ("shard_cmd.rs", SHARD_CMD, "run_streaming_inner"),
    ("shard_cmd.rs", SHARD_CMD, "RouteSource::chain"),
    ("shard_cmd.rs", SHARD_CMD, "RouteSource::circuit"),
    ("shard_cmd.rs", SHARD_CMD, "RouteSource::discover"),
    ("shard_cmd.rs", SHARD_CMD, "dial_entries"),
    ("shard_cmd.rs", SHARD_CMD, "pin_and_dial"),
    ("shard_cmd.rs", SHARD_CMD, "pin_then_dial"),
    ("shard_cmd.rs", SHARD_CMD, "refresh_circuit_addrs"),
    ("shard_cmd.rs", SHARD_CMD, "build_pinned_path_ranked"),
    // BlockCoverage (and ShardRun's discovery)
    ("shard_cmd.rs", SHARD_CMD, "discovery_bootstrap_peers"),
    ("shard_cmd.rs", SHARD_CMD, "discover_chain"),
    ("shard_cmd.rs", SHARD_CMD, "resolve_query_peers"),
    // StorageDiscovery
    ("vpk.rs", VPK, "discover_nodes"),
    // RAG and Generate ops
    ("rag_cmd.rs", RAG_CMD, "load_rag_config_for"),
    ("rag_cmd.rs", RAG_CMD, "prepare_document"),
    ("rag_cmd.rs", RAG_CMD, "open_local_vs"),
    ("rag_cmd.rs", RAG_CMD, "init_kb"),
    ("llama_local.rs", LLAMA_LOCAL, "run_inference_streaming"),
    ("llama_local.rs", LLAMA_LOCAL, "load_model"),
];

/// What daemon-side code must not contain.
const FORBIDDEN: &[&str] = &["P2PClient", "daemon_socket("];

/// `src` with comments removed — prose may name `P2PClient` to explain why
/// the code does not.
fn code_only(src: &str) -> String {
    src.lines()
        .map(|l| match l.find("//") {
            // `://` in a URL inside a string literal is not a comment.
            Some(i) if !l[..i].ends_with(':') => &l[..i],
            _ => l,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The source of the first `fn name` in `src`, signature through closing
/// brace. `Type::name` looks only after `impl Type {`. `None` if there is no
/// such function.
fn fn_source<'a>(src: &'a str, name: &str) -> Option<&'a str> {
    let (mut from, name) = match name.split_once("::") {
        Some((ty, f)) => (src.find(&format!("impl {ty} {{"))?, f),
        None => (0, name),
    };
    let needle = format!("fn {name}");
    let start = loop {
        let at = from + src[from..].find(&needle)?;
        let next = src[at + needle.len()..].chars().next();
        // `fn chain` must not match `fn chain_len`.
        if matches!(next, Some('(') | Some('<')) {
            break at;
        }
        from = at + needle.len();
    };
    let open = start + src[start..].find('{')?;
    let mut depth = 0usize;
    for (i, c) in src[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&src[start..=open + i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn offences(code: &str) -> Vec<String> {
    code.lines()
        .filter(|l| FORBIDDEN.iter().any(|f| l.contains(f)))
        .map(|l| l.trim().to_string())
        .collect()
}

#[test]
fn the_grpc_call_graph_never_opens_a_control_socket_client() {
    let mut found = Vec::new();

    for (path, src) in DAEMON_FILES {
        for line in offences(&code_only(src)) {
            found.push(format!("{path}: {line}"));
        }
    }

    for (path, src, name) in DAEMON_FNS {
        let code = code_only(src);
        let body = fn_source(&code, name)
            .unwrap_or_else(|| panic!("guard lists `{name}` in {path}, which has no such fn"));
        for line in offences(body) {
            found.push(format!("{path} → {name}: {line}"));
        }
    }

    assert!(
        found.is_empty(),
        "daemon-side code dials the control socket; pass the node's \
         NetworkHandle through PeerRpc instead:\n  {}",
        found.join("\n  ")
    );
}

/// Positive control: the scanner does see a `P2PClient::connect` where one
/// still is, so the test above passing means "absent", not "not looked for".
#[test]
fn the_guard_sees_a_cli_command_that_still_dials_the_socket() {
    let code = code_only(SHARD_CMD);
    // `shard serve` registers its handlers over the socket. (`shard chain`
    // was the control until it moved to gRPC in T3.)
    let body = fn_source(&code, "cmd_shard_serve").expect("cmd_shard_serve exists");
    assert!(
        !offences(body).is_empty(),
        "the guard no longer detects P2PClient in a CLI command — if \
         `shard serve` has moved off the socket, point this control at another \
         command that still uses it"
    );
    // And the comment stripper does not hide code: an offence on a line with
    // a trailing comment still counts.
    assert_eq!(
        offences(&code_only("let c = P2PClient::connect(a); // fine?")).len(),
        1
    );
    assert!(offences(&code_only("/// P2PClient in prose")).is_empty());
}

#[test]
fn fn_source_matches_whole_names_only() {
    let src = "fn chain_len() { 1 }\nfn chain<P>(p: P) { let x = { 2 }; }\n";
    assert_eq!(
        fn_source(src, "chain"),
        Some("fn chain<P>(p: P) { let x = { 2 }; }")
    );
    assert_eq!(fn_source(src, "missing"), None);
    let src = "impl A { fn f() { 1 } }\nimpl B { fn f() { 2 } }\n";
    assert_eq!(fn_source(src, "B::f"), Some("fn f() { 2 }"));
    assert_eq!(fn_source(src, "C::f"), None);
}
