//! Commands that need no node, through the real binary: output, exit code, files left.
//! None touches the network, so an unsealed fresh home is fine here.

mod support;

use support::Home;

#[test]
fn version_is_the_crate_version() {
    Home::fresh()
        .run(&["--version"])
        .ok()
        .stdout_has(&format!("kwaainet {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn an_unknown_command_is_a_usage_error() {
    Home::fresh().run(&["no-such-command"]).code(2);
}

#[test]
fn config_on_a_fresh_home_writes_the_defaults() {
    let home = Home::fresh();
    let cfg = home.run(&["config", "--json"]).ok().json();
    assert_eq!(cfg["announce_self"], true, "a fresh node announces: {cfg}");
    assert!(cfg["initial_peers"]
        .as_array()
        .is_some_and(|p| !p.is_empty()));
    assert!(
        home.file("config.yaml").exists(),
        "a fresh home gets a config.yaml"
    );
}

#[test]
fn config_show_is_the_default_action() {
    let home = Home::sealed();
    let bare = home
        .run(&["config"])
        .ok()
        .stdout_has("KwaaiNet Configuration");
    let show = home.run(&["config", "show"]).ok();
    assert_eq!(bare.stdout, show.stdout);
}

#[test]
fn config_set_persists_and_reads_back() {
    let home = Home::sealed();
    home.run(&["config", "set", "public_name", "alice-m4"])
        .ok()
        .stdout_has("Set public_name = alice-m4");
    assert!(home.read("config.yaml").contains("alice-m4"));
    let cfg = home.run(&["config", "--json"]).ok().json();
    assert_eq!(cfg["public_name"], "alice-m4");
}

#[test]
fn config_set_rejects_an_unknown_key_and_writes_nothing() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    home.run(&["config", "set", "no_such_key", "1"])
        .code(1)
        .stderr_has("Unknown config key 'no_such_key'");
    assert_eq!(home.read("config.yaml"), before);
}

#[test]
fn config_set_rejects_a_bad_value_and_writes_nothing() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    home.run(&["config", "set", "use_gpu", "maybe"])
        .code(1)
        .stderr_has("Expected true/false, got maybe");
    assert_eq!(home.read("config.yaml"), before);
}

#[test]
fn status_json_without_a_node() {
    let status = Home::sealed().run(&["status", "--json"]).ok().json();
    assert_eq!(status["running"], false);
    assert!(status["pid"].is_null());
    assert_eq!(status["shard_running"], false);
}

#[test]
fn status_text_without_a_node() {
    Home::sealed()
        .run(&["status"])
        .ok()
        .stdout_has("Status:  Not running")
        .stdout_has("Shard:   Not running");
}

#[test]
fn stop_without_a_node_fails_and_forgets_the_start_flags() {
    let home = Home::sealed();
    std::fs::create_dir_all(home.file("run")).unwrap();
    std::fs::write(home.file("run/start-args.json"), r#"{"shard": true}"#).unwrap();
    home.run(&["stop"])
        .code(1)
        .stderr_has("No daemon is running");
    assert!(
        !home.file("run/start-args.json").exists(),
        "stop discards the recorded flags even with no daemon"
    );
}

/// Above every platform's PID range, so no live process can own it.
fn with_stale_pid_file() -> Home {
    let home = Home::sealed();
    std::fs::create_dir_all(home.file("run")).unwrap();
    std::fs::write(home.pid_file(), "2000000000").unwrap();
    home
}

#[test]
fn status_reports_a_stale_pid_file_as_not_running_and_removes_it() {
    let home = with_stale_pid_file();
    let status = home.run(&["status", "--json"]).ok().json();
    assert_eq!(status["running"], false);
    assert!(status["pid"].is_null(), "a dead PID is not reported");
    assert!(!home.pid_file().exists());
}

#[test]
fn stop_with_a_stale_pid_file_reports_success_and_clears_it() {
    // Current behaviour, pinned rather than endorsed: nothing was running, yet
    // `stop` signals the dead PID and says it stopped a daemon.
    let home = with_stale_pid_file();
    home.run(&["stop"])
        .ok()
        .stdout_has("KwaaiNet daemon stopped");
    assert!(!home.pid_file().exists());
}

fn with_config_line(from: &str, to: &str) -> Home {
    let home = Home::sealed();
    let cfg = support::SEALED_CONFIG.replace(from, to);
    assert_ne!(cfg, support::SEALED_CONFIG, "SEALED_CONFIG lost {from:?}");
    std::fs::write(home.file("config.yaml"), cfg).unwrap();
    home
}

#[test]
#[should_panic(expected = "unsealed: map endpoint")]
fn the_seal_check_rejects_a_map_host_behind_userinfo() {
    with_config_line("http://127.0.0.1:1/", "http://127.0.0.1:1@map.kwaai.ai/").assert_sealed();
}

#[test]
#[should_panic(expected = "unsealed: ollama_port")]
fn the_seal_check_rejects_the_default_ollama_port() {
    with_config_line("ollama_port: 1\n", "").assert_sealed();
}
