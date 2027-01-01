//! Node commands run with no node, and local-state commands whose writer moves into
//! the daemon. Pinned, not endorsed: the CLI/daemon split replaces these answers.

mod support;

use support::Home;

const PEER: &str = "12D3KooWQn6BV54Gb5jRXCG9iSBFKKPAsATTcGnmY368RkFb2ZNk";

/// Unix only: on Windows these dial a fixed 127.0.0.1:5005, whatever node is there.
#[cfg(unix)]
#[test]
fn daemon_commands_without_a_node() {
    const NOT_RUNNING: &str = "Cannot connect to the KwaaiNet node — is it running?";
    let addr = format!("/ip4/127.0.0.1/tcp/1/p2p/{PEER}");
    let cases: &[(&[&str], i32, &str)] = &[
        (&["p2p", "info"], 0, NOT_RUNNING),
        (&["p2p", "peers", "list"], 0, NOT_RUNNING),
        (&["p2p", "peers", "find", PEER], 0, NOT_RUNNING),
        (
            &["p2p", "peers", "connect", "--addr", &addr],
            0,
            NOT_RUNNING,
        ),
        (&["vpk", "discover"], 0, NOT_RUNNING),
        (&["shard", "chain"], 1, "KwaaiNet node is not running"),
        (
            &["shard", "gap"],
            1,
            "Cannot connect to node — start it first",
        ),
        (
            &["vpk", "tenant", "list", "--eve-peer-id", PEER],
            1,
            "connect to p2pd — is 'kwaainet start --daemon' running?",
        ),
    ];
    for (argv, code, needle) in cases {
        Home::sealed().run(argv).code(*code).stderr_has(needle);
    }
}

#[test]
fn node_health_without_a_node_reports_and_succeeds() {
    Home::sealed()
        .run(&["node-health"])
        .ok()
        .stdout_has("kwaainet daemon : ❌ stopped")
        .stdout_has("p2p node        : ❌ unreachable");
}

fn with_reputation() -> Home {
    let home = Home::sealed();
    let obs: Vec<_> = (0..6)
        .map(|i| serde_json::json!({"timestamp_secs": 1_700_000_000 + i, "latency_ms": 40.0, "success": true}))
        .collect();
    let store = serde_json::json!({
        "peers": {PEER: {
            "peer_id_b58": PEER,
            "public_name": "carol-orin",
            "observations": obs,
            "first_seen_secs": 1_700_000_000u64,
            "last_seen_secs": 1_700_000_005u64,
        }},
        "max_observations": 100,
    });
    std::fs::write(home.file("reputation.json"), store.to_string()).unwrap();
    home
}

#[test]
fn reputation_list_and_show_read_the_file() {
    let home = with_reputation();
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("carol-orin")
        .stdout_has("1 peer(s) observed.");
    home.run(&["reputation", "show", &PEER[..16]])
        .ok()
        .stdout_has(&format!("ID:           {PEER}"))
        .stdout_has("Samples:      6");
}

#[test]
fn reputation_reset_by_prefix_removes_the_peer_from_the_file() {
    let home = with_reputation();
    home.run(&["reputation", "reset", &PEER[..16]])
        .ok()
        .stdout_has(&format!("Cleared reputation data for: {PEER}"));
    assert!(!home.read("reputation.json").contains(PEER));
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("No peer observations recorded yet.");
}

#[test]
fn reputation_reset_of_an_unknown_peer_warns_and_writes_nothing() {
    let home = with_reputation();
    let before = home.read("reputation.json");
    home.run(&["reputation", "reset", "12D3KooWnobody"])
        .ok()
        .stdout_has("No reputation data for peer: 12D3KooWnobody");
    assert_eq!(home.read("reputation.json"), before);
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("carol-orin");
}

fn shown_peer(home: &Home) -> String {
    let id = home.run(&["identity", "--json", "show"]).ok().json();
    id["peer_id"].as_str().unwrap().to_string()
}

#[test]
fn identity_show_on_a_fresh_home_mints_a_key() {
    let home = Home::sealed();
    assert!(!home.file("identity.key").exists());
    let peer = shown_peer(&home);
    assert!(home.file("identity.key").exists(), "show created the key");
    assert_eq!(shown_peer(&home), peer, "and reads it back next time");
}

/// The node loads `identity_key` and refuses to mint one there; `show` ignores it.
#[test]
fn identity_show_ignores_the_configured_identity_key() {
    let home = Home::sealed();
    let configured = shown_peer(&home);
    let key = home.file("elsewhere.key");
    std::fs::rename(home.file("identity.key"), &key).unwrap();
    let cfg = home.read("config.yaml") + &format!("identity_key: {}\n", key.display());
    std::fs::write(home.file("config.yaml"), cfg).unwrap();

    let shown = shown_peer(&home);
    assert_ne!(shown, configured, "show reports a different identity");
    assert!(home.file("identity.key").exists(), "minted a second key");
}

#[test]
fn node_health_reports_a_running_ollama() {
    let ollama = support::FakeHttp::serve(vec![(
        "/api/tags",
        r#"{"models":[{"name":"llama3.1:8b"},{"name":"qwen2.5:7b"}]}"#.into(),
    )]);
    let home = Home::sealed_with(&ollama, "");
    home.run(&["node-health"]).ok().stdout_has(&format!(
        "Ollama (:{})    : ✅ running (2 model(s) loaded)",
        ollama.port
    ));
    assert!(ollama.hit("/api/tags"));
}

#[cfg(feature = "storage")]
#[test]
fn status_shows_configured_storage_as_not_running() {
    let home = Home::sealed();
    let bare = home.run(&["status"]).ok();
    assert!(!bare.stdout.contains("Storage:"), "{}", bare.stdout);
    let store = home.file("store");
    let dir = store.to_str().unwrap();
    home.run(&["storage", "init", "--data-dir", dir, "--capacity-gb", "1"])
        .ok();
    home.run(&["status"])
        .ok()
        .stdout_has("Storage: Not running");
}
