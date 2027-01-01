//! Commands run with no node: what each prints, its exit code and the files it
//! leaves, from a fresh home, a sealed one and a broken config. Recorded so the
//! CLI/daemon split shows every change of behaviour as a change here. A test
//! marked "pinned, not endorsed" records a bug; fix the bug, then flip the test.

mod support;

use std::time::Duration;

use support::{assert_golden, FakeHttp, Home};

const PEER: &str = "12D3KooWQn6BV54Gb5jRXCG9iSBFKKPAsATTcGnmY368RkFb2ZNk";
const CORRUPT: &str = "port: [unclosed\n";

fn corrupt() -> Home {
    let home = Home::fresh();
    std::fs::write(home.file("config.yaml"), CORRUPT).unwrap();
    home
}

// ── status / stop / start without a node ─────────────────────────────────────

#[test]
fn status_text_and_json_without_a_node_match_the_golden_files() {
    let home = Home::sealed();
    assert_golden("status_stopped.txt", &home.run(&["status"]).ok().stdout);
    assert_golden(
        "status_json_stopped.txt",
        &home.run(&["status", "--json"]).ok().stdout,
    );
}

/// Pinned, not endorsed: the text form loads (and so creates) config.yaml just to
/// decide whether to print a storage line; `--json` does not.
#[test]
fn status_text_on_a_fresh_home_writes_a_default_config() {
    let home = Home::fresh();
    home.run(&["status", "--json"]).ok();
    assert!(!home.file("config.yaml").exists(), "--json wrote a config");
    home.run(&["status"])
        .ok()
        .stdout_has("Status:  Not running");
    assert!(home.file("config.yaml").exists(), "status text wrote none");
}

/// Pinned, not endorsed: a config that does not parse is ignored, not reported.
#[test]
fn status_text_with_a_corrupt_config_succeeds_and_leaves_it() {
    let home = corrupt();
    home.run(&["status"])
        .ok()
        .stdout_has("Status:  Not running");
    assert_eq!(home.read("config.yaml"), CORRUPT);
}

#[test]
fn stop_on_a_fresh_home_fails_and_writes_no_config() {
    let home = Home::fresh();
    home.run(&["stop"])
        .code(1)
        .stdout_has("Stopping KwaaiNet Node")
        .stderr_has("No daemon is running");
    assert!(!home.file("config.yaml").exists());
    assert!(!home.pid_file().exists());
}

#[test]
fn start_with_a_corrupt_config_fails_before_anything_starts() {
    let home = corrupt();
    home.run(&["start", "--daemon"])
        .code(1)
        .stderr_has("parsing");
    assert_eq!(home.read("config.yaml"), CORRUPT);
    assert!(!home.pid_file().exists());
    assert!(!home.file("run/start-args.json").exists());
}

#[test]
fn start_rejects_a_bad_flag_value_as_a_usage_error() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    home.run(&["start", "--daemon", "--blocks", "many"]).code(2);
    assert_eq!(home.read("config.yaml"), before);
    assert!(!home.pid_file().exists());
}

// ── logs ─────────────────────────────────────────────────────────────────────

#[test]
fn logs_without_a_log_file_warns_and_succeeds() {
    for argv in [
        &["logs"][..],
        &["logs", "--shard"],
        &["logs", "--storage"],
        &["logs", "--follow"],
    ] {
        Home::sealed()
            .run(argv)
            .ok()
            .stdout_has("No log file found. Start the node first: kwaainet start --daemon");
    }
}

fn with_log(home: &Home, name: &str, lines: usize) {
    std::fs::create_dir_all(home.file("logs")).unwrap();
    let text: String = (1..=lines).map(|i| format!("{name} line {i}\n")).collect();
    std::fs::write(home.file(&format!("logs/{name}")), text).unwrap();
}

fn printed(out: &support::Output) -> Vec<String> {
    out.stdout.lines().map(String::from).collect()
}

#[test]
fn logs_prints_the_last_lines_of_the_node_log() {
    let home = Home::sealed();
    with_log(&home, "kwaainet.log", 60);
    let all = printed(&home.run(&["logs"]).ok());
    assert_eq!(all.len(), 50, "50 lines by default");
    assert_eq!(all.first().unwrap(), "kwaainet.log line 11");
    assert_eq!(all.last().unwrap(), "kwaainet.log line 60");
    assert_eq!(
        printed(&home.run(&["logs", "-n", "2"]).ok()),
        ["kwaainet.log line 59", "kwaainet.log line 60"]
    );
    assert!(printed(&home.run(&["logs", "--lines", "0"]).ok()).is_empty());
}

/// `--shard` and `--storage` do not conflict; `--shard` wins.
#[test]
fn logs_shard_and_storage_read_their_own_files() {
    let home = Home::sealed();
    with_log(&home, "kwaainet.log", 1);
    with_log(&home, "shard.log", 1);
    with_log(&home, "storage_serve.log", 1);
    let only = |argv: &[&str]| printed(&home.run(argv).ok());
    assert_eq!(only(&["logs", "--shard"]), ["shard.log line 1"]);
    assert_eq!(only(&["logs", "--storage"]), ["storage_serve.log line 1"]);
    assert_eq!(
        only(&["logs", "--shard", "--storage"]),
        ["shard.log line 1"]
    );
}

#[test]
fn logs_follow_prints_the_tail_then_what_is_appended() {
    use std::io::{BufRead, Write};
    let home = Home::sealed();
    with_log(&home, "kwaainet.log", 5);
    /// Kills `logs --follow`, which never exits by itself, even if the test panics.
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = home
        .cmd(&["logs", "--follow", "-n", "2"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn logs --follow");
    let stdout = child.stdout.take().unwrap();
    let child = Kill(child);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            let _ = tx.send(line);
        }
    });
    let next = || rx.recv_timeout(Duration::from_secs(30));
    let first = (next(), next());
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(home.file("logs/kwaainet.log"))
        .unwrap();
    writeln!(log, "appended while following").unwrap();
    let appended = next();
    drop(child);
    assert_eq!(
        (first.0.as_deref(), first.1.as_deref()),
        (Ok("kwaainet.log line 4"), Ok("kwaainet.log line 5"))
    );
    assert_eq!(appended.as_deref(), Ok("appended while following"));
}

// ── config show / set ────────────────────────────────────────────────────────

#[test]
fn config_show_on_a_fresh_home_writes_and_prints_the_defaults() {
    let home = Home::fresh();
    let out = home
        .run(&["config", "show"])
        .ok()
        .stdout_has("KwaaiNet Configuration")
        .stdout_has("🤖 model:          unsloth/Llama-3.1-8B-Instruct")
        .stdout_has("📋 log_level:      info");
    assert!(!out.stdout.contains("vpk_enabled"), "{}", out.stdout);
    // A fresh config names the node `$USER-os-arch`; the harness clears USER.
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    assert!(
        out.stdout
            .contains(&format!("📋 public_name:  anonymous-{os}-{arch}")),
        "{}",
        out.stdout
    );
    assert!(home.file("config.yaml").exists());
}

/// The login name becomes the node's public name, which `start` announces.
#[test]
fn a_fresh_config_names_the_node_after_the_login() {
    let home = Home::fresh();
    let args = ["config", "--json"];
    let mut cmd = home.cmd(&args);
    cmd.env("USER", "kwaai-test-user");
    let cfg = home.run_cmd(cmd, &args).ok().json();
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    assert_eq!(cfg["public_name"], format!("kwaai-test-user-{os}-{arch}"));
}

#[test]
fn config_show_prints_the_optional_lines_once_set() {
    let home = Home::sealed();
    let cfg = home.read("config.yaml") + "public_name: carol-orin\npublic_ip: 192.0.2.7\n";
    std::fs::write(home.file("config.yaml"), cfg).unwrap();
    home.run(&["vpk", "enable", "--mode", "bob", "--port", "7501"])
        .ok();
    home.run(&["config"])
        .ok()
        .stdout_has("📋 public_name:  carol-orin")
        .stdout_has("📋 public_ip:    192.0.2.7")
        .stdout_has("🔐 vpk_enabled:  true")
        .stdout_has("🔐 vpk_mode:     bob")
        .stdout_has("🔐 vpk_port:     7501 (local health check)");
}

#[test]
fn config_set_on_a_fresh_home_writes_the_key_and_the_defaults() {
    let home = Home::fresh();
    home.run(&["config", "set", "contribute.shards", "false"])
        .ok()
        .stdout_has("Set contribute.shards = false");
    let cfg = home.run(&["config", "--json"]).ok().json();
    assert_eq!(cfg["contribute"]["shards"], false);
    assert_eq!(
        cfg["contribute"]["storage"], true,
        "a sibling keeps its default"
    );
    assert!(home.read("config.yaml").contains("initial_peers"));
}

#[test]
fn config_commands_with_a_corrupt_config_fail_and_leave_it() {
    let home = corrupt();
    for argv in [
        &["config"][..],
        &["config", "--json"],
        &["config", "set", "public_name", "x"],
    ] {
        home.run(argv).code(1).stderr_has("parsing");
        assert_eq!(home.read("config.yaml"), CORRUPT, "{argv:?}");
    }
}

#[test]
fn config_set_needs_both_a_key_and_a_value() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    home.run(&["config", "set", "public_name"]).code(2);
    assert_eq!(home.read("config.yaml"), before);
}

// ── service (no node) ────────────────────────────────────────────────────────

/// Stand-ins for `launchctl` and `systemctl` that log their argv. PATH holds them
/// alone, so a missing stub fails instead of reaching the real service manager.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct ServiceStubs {
    dir: std::path::PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ServiceStubs {
    fn new(home: &Home) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = home.file("stub-bin");
        std::fs::create_dir_all(&dir).unwrap();
        for tool in ["launchctl", "systemctl"] {
            let path = dir.join(tool);
            let log = dir.join("calls.log");
            let ok = dir.join(format!("{tool}.ok"));
            // launchd answers `list` from what is loaded, and restart checks it.
            let state = if tool == "launchctl" {
                format!(
                    "[ -e '{ok}' ] || exit 1\n\
                     case \"$1\" in\n\
                     load) : > '{l}' ;;\n\
                     unload) /bin/rm -f '{l}' ;;\n\
                     list) [ -e '{l}' ] || exit 1; echo '\"PID\" = 99999;' ;;\n\
                     esac\n",
                    ok = ok.display(),
                    l = dir.join("launchctl.loaded").display(),
                )
            } else {
                String::new()
            };
            let script = format!(
                "#!/bin/sh\necho \"{tool} $*\" >> '{log}'\n{state}[ -e '{ok}' ] && exit 0\nexit 1\n",
                log = log.display(),
                ok = ok.display(),
            );
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { dir }
    }

    /// Make every later call to `tool` succeed, with the service loaded and running.
    fn succeed(&self, tool: &str) {
        std::fs::write(self.dir.join(format!("{tool}.ok")), "").unwrap();
        if tool == "launchctl" {
            std::fs::write(self.dir.join("launchctl.loaded"), "").unwrap();
        }
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn run(&self, home: &Home, args: &[&str]) -> support::Output {
        let mut cmd = home.cmd(args);
        cmd.env("PATH", &self.dir);
        home.run_cmd(cmd, args)
    }
}

#[cfg(target_os = "macos")]
const SERVICE_FILE: &str = "Library/LaunchAgents/ai.kwaai.kwaainet.plist";
#[cfg(target_os = "linux")]
const SERVICE_FILE: &str = ".config/systemd/user/kwaainet.service";

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn service_status_when_not_installed() {
    let home = Home::sealed();
    let stubs = ServiceStubs::new(&home);
    stubs
        .run(&home, &["service", "status"])
        .ok()
        .stdout_has("Auto-Start Service Status")
        .stdout_has("Installed: ❌ No")
        .stdout_has("Running:   🔴 No");
    #[cfg(target_os = "macos")]
    assert!(stubs.calls().is_empty(), "{:?}", stubs.calls());
    #[cfg(target_os = "linux")]
    assert_eq!(stubs.calls(), ["systemctl --user is-active kwaainet"]);
}

/// Pinned, not endorsed: the unit carries no KWAAINET_HOME, so a service installed
/// from any home runs the default one; and a failing service manager still
/// reports success.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn service_install_status_restart_uninstall() {
    let home = Home::sealed();
    let stubs = ServiceStubs::new(&home);
    let unit = home.file(SERVICE_FILE);

    stubs
        .run(&home, &["service", "install"])
        .ok()
        .stdout_has("Auto-start service installed. KwaaiNet will start on boot.");
    let text = std::fs::read_to_string(&unit).expect("service file written under HOME");
    assert!(text.contains(env!("CARGO_BIN_EXE_kwaainet")), "{text}");
    assert!(text.contains("run-node"), "{text}");
    let log = home.file("logs").join("kwaainet.log");
    assert!(text.contains(&log.display().to_string()), "{text}");
    assert!(
        !text.contains("KWAAINET_HOME"),
        "pinned: now carries the home"
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        stubs.calls(),
        [format!("launchctl load {}", unit.display())]
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        stubs.calls(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user enable --now kwaainet"
        ]
    );

    let installed = stubs.run(&home, &["service", "status"]).ok();
    assert!(installed.stdout.contains("Installed: ✅ Yes"));
    assert!(installed.stdout.contains("Running:   🔴 No"));
    #[cfg(target_os = "macos")]
    stubs.succeed("launchctl");
    #[cfg(target_os = "linux")]
    stubs.succeed("systemctl");
    stubs
        .run(&home, &["service", "status"])
        .ok()
        .stdout_has("Running:   🟢 Yes");

    let before = stubs.calls().len();
    stubs
        .run(&home, &["service", "restart"])
        .ok()
        .stdout_has("Service restarted.");
    #[cfg(target_os = "macos")]
    assert_eq!(
        stubs.calls()[before..],
        [
            format!("launchctl unload {}", unit.display()),
            "launchctl list ai.kwaai.kwaainet".to_string(),
            format!("launchctl load {}", unit.display()),
            "launchctl list ai.kwaai.kwaainet".to_string(),
        ]
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        stubs.calls()[before..],
        ["systemctl --user restart kwaainet"]
    );

    let before = stubs.calls().len();
    stubs
        .run(&home, &["service", "uninstall"])
        .ok()
        .stdout_has("Auto-start service uninstalled.");
    assert!(!unit.exists());
    #[cfg(target_os = "macos")]
    assert_eq!(
        stubs.calls()[before..],
        [
            "launchctl list ai.kwaai.kwaainet".to_string(),
            format!("launchctl unload {}", unit.display())
        ]
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        stubs.calls()[before..],
        [
            "systemctl --user disable --now kwaainet",
            "systemctl --user daemon-reload"
        ]
    );
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn service_management_is_unsupported_here() {
    let home = Home::sealed();
    home.run(&["service", "status"])
        .ok()
        .stdout_has("Installed: ❌ No");
    home.run(&["service", "install"])
        .code(1)
        .stderr_has("Service management not supported on this platform");
}

// ── reconnect (no node) ──────────────────────────────────────────────────────

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn reconnect_without_a_node_or_service_fails() {
    let home = Home::sealed();
    let stubs = ServiceStubs::new(&home);
    stubs
        .run(&home, &["reconnect"])
        .code(1)
        .stdout_has("P2P Network Reconnection")
        .stderr_has("No running node found. Start it first: kwaainet start --daemon");
    assert!(!home.pid_file().exists());
}

/// With no node of its own, reconnect restarts the installed service instead.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn reconnect_without_a_node_restarts_a_running_service() {
    let home = Home::sealed();
    let stubs = ServiceStubs::new(&home);
    let unit = home.file(SERVICE_FILE);
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, "stub").unwrap();
    #[cfg(target_os = "macos")]
    stubs.succeed("launchctl");
    #[cfg(target_os = "linux")]
    stubs.succeed("systemctl");
    stubs
        .run(&home, &["reconnect"])
        .ok()
        .stdout_has("Service restarted. Node will reconnect on startup.");
    let calls = stubs.calls();
    #[cfg(target_os = "macos")]
    assert_eq!(
        calls
            .iter()
            .rfind(|c| !c.starts_with("launchctl list"))
            .unwrap(),
        &format!("launchctl load {}", unit.display())
    );
    #[cfg(target_os = "linux")]
    assert_eq!(calls.last().unwrap(), "systemctl --user restart kwaainet");
    assert!(!home.pid_file().exists(), "no node of its own was started");
}

// ── shard (no node) ──────────────────────────────────────────────────────────

/// Pinned, not endorsed: the hint names `config --set`, a flag that does not exist.
#[test]
fn shard_status_prints_the_configured_range() {
    let home = Home::sealed();
    let cfg = home.read("config.yaml") + "start_block: 4\nblocks: 6\n";
    std::fs::write(home.file("config.yaml"), cfg).unwrap();
    home.run(&["shard", "status"])
        .ok()
        .stdout_has("KwaaiNet Shard Status")
        .stdout_has("Model:        unsloth/Llama-3.1-8B-Instruct")
        .stdout_has("Start block:  4")
        .stdout_has("Blocks:       6")
        .stdout_has("Range:        [4, 10)")
        .stdout_has("DHT prefix:   Llama-3-1-8B-Instruct")
        .stdout_has("To change range:     kwaainet config --set start_block 4");
}

#[test]
fn shard_status_with_a_corrupt_config_fails() {
    corrupt()
        .run(&["shard", "status"])
        .code(1)
        .stderr_has("parsing");
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn circuit(id: &str, last_used: u64) -> serde_json::Value {
    let hop = |start: usize, end: usize, name: &str| serde_json::json!({"peer_id_b58": PEER, "start_block": start, "end_block": end, "public_name": name});
    let path = vec![hop(0, 16, "alpha/x"), hop(16, 32, "bravo")];
    serde_json::json!({
        "id": id, "pinned_path": path, "chain": path, "total_blocks": 32,
        "ttl_secs": 1800, "created_epoch": last_used, "last_used_epoch": last_used,
    })
}

fn with_circuits(circuits: Vec<serde_json::Value>) -> Home {
    let home = Home::sealed();
    std::fs::create_dir_all(home.file("run")).unwrap();
    std::fs::write(
        home.file("run/circuits.json"),
        serde_json::Value::from(circuits).to_string(),
    )
    .unwrap();
    home
}

fn circuit_ids(home: &Home) -> Vec<String> {
    let all: serde_json::Value = serde_json::from_str(&home.read("run/circuits.json")).unwrap();
    all.as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect()
}

/// Pinned, not endorsed: listing writes the file, even when there is nothing to list.
#[test]
fn shard_circuit_list_with_none_writes_an_empty_file() {
    let home = Home::sealed();
    home.run(&["shard", "circuit", "list"])
        .ok()
        .stdout_has("No active circuits.")
        .stdout_has("Create one: kwaainet shard circuit create");
    assert_eq!(home.read("run/circuits.json"), "[]");
}

#[test]
fn shard_circuit_list_shows_live_circuits_and_drops_expired_ones() {
    let now = now_secs();
    let home = with_circuits(vec![
        circuit("c0ffee01", now),
        circuit("dead0001", now - 7200),
    ]);
    let out = home
        .run(&["shard", "circuit", "list"])
        .ok()
        .stdout_has("Active Circuits")
        .stdout_has("c0ffee01  2 hop(s)  alpha → bravo  created 0m ago");
    assert!(!out.stdout.contains("dead0001"), "{}", out.stdout);
    assert_eq!(
        circuit_ids(&home),
        ["c0ffee01"],
        "the expired one is pruned"
    );
}

#[test]
fn shard_circuit_close_by_id_prefix() {
    let now = now_secs();
    let home = with_circuits(vec![circuit("c0ffee01", now), circuit("beef0002", now)]);
    home.run(&["shard", "circuit", "close", "c0ff"])
        .ok()
        .stdout_has("Circuit c0ff closed");
    assert_eq!(circuit_ids(&home), ["beef0002"]);
}

/// Pinned, not endorsed: an unknown id is a warning with exit 0.
#[test]
fn shard_circuit_close_of_an_unknown_id_succeeds() {
    let home = with_circuits(vec![circuit("c0ffee01", now_secs())]);
    home.run(&["shard", "circuit", "close", "nope"])
        .ok()
        .stdout_has("Circuit 'nope' not found");
    assert_eq!(circuit_ids(&home), ["c0ffee01"]);
}

/// Pinned, not endorsed: every id starts with "", so closing "" closes them all.
#[test]
fn shard_circuit_close_of_an_empty_id_closes_every_circuit() {
    let now = now_secs();
    let home = with_circuits(vec![circuit("c0ffee01", now), circuit("beef0002", now)]);
    home.run(&["shard", "circuit", "close", ""])
        .ok()
        .stdout_has("Circuit  closed");
    assert!(circuit_ids(&home).is_empty());
}

/// Ask through a proxy that records the CONNECT and refuses it: proof that the
/// request was made, and that it went nowhere.
fn via_refusing_proxy(home: &Home, args: &[&str]) -> (support::Output, FakeHttp) {
    let proxy = FakeHttp::serve(vec![]);
    let mut cmd = home.cmd(args);
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
    ] {
        cmd.env(key, proxy.url(""));
    }
    (home.run_cmd(cmd, args), proxy)
}

#[test]
fn shard_download_reports_an_unreachable_hub() {
    let home = Home::sealed();
    let (out, proxy) = via_refusing_proxy(&home, &["shard", "download"]);
    let out = out
        .code(1)
        .stdout_has("Downloading HuggingFace Model")
        .stdout_has("Model: unsloth/Llama-3.1-8B-Instruct")
        .stderr_has("Failed to reach HuggingFace Hub");
    assert!(!out.stdout.contains("Saved to"), "{}", out.stdout);
    assert!(
        proxy.hit("huggingface.co:443"),
        "no request reached the proxy"
    );
}

/// Pinned, not endorsed: the block count is the configured model's (32), not the
/// requested model's, which is never asked for its size.
#[test]
fn shard_download_of_a_block_range_names_the_range_first() {
    let home = Home::sealed();
    let (out, proxy) = via_refusing_proxy(
        &home,
        &[
            "shard",
            "download",
            "kwaai-test/no-such-model",
            "--start-block",
            "30",
            "--blocks",
            "8",
        ],
    );
    out.code(1)
        .stdout_has("Model: kwaai-test/no-such-model")
        .stdout_has("Blocks: [30, 32) of 32 (selective download)");
    assert!(
        proxy.hit("huggingface.co:443"),
        "no request reached the proxy"
    );
}

#[test]
fn shard_download_rejects_a_bad_block_count() {
    Home::sealed()
        .run(&["shard", "download", "--blocks", "-1"])
        .code(2);
}

#[test]
fn shard_run_argument_errors() {
    let home = Home::sealed();
    home.run(&["shard", "run"]).code(2);
    home.run(&["shard", "run", "hi", "--route", "ring"])
        .code(2)
        .stderr_has("[possible values: star, chain]");
    home.run(&["shard", "run", "hi", "--inference-url", "mux://not-a-peer"])
        .code(1)
        .stderr_has("invalid PeerId in mux:// URL: mux://not-a-peer");
    home.run(&["shard", "chain", "--total-blocks", "x"]).code(2);
    home.run(&["shard", "gap", "extra"]).code(2);
}

#[test]
fn shard_run_local_without_weights_fails_to_load() {
    let home = Home::sealed();
    let missing = home.file("no-weights");
    home.run(&[
        "shard",
        "run",
        "hello",
        "--local",
        "--model-path",
        missing.to_str().unwrap(),
    ])
    .code(1)
    .stdout_has("KwaaiNet Local Inference")
    .stdout_has("Prompt: \"hello\"")
    .stderr_has("Failed to load tokenizer");
}

// ── storage (no node) ────────────────────────────────────────────────────────

#[cfg(feature = "storage")]
#[test]
fn storage_commands_before_init() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    let cases: &[(&[&str], &str)] = &[
        (
            &["storage", "status"],
            "Storage not initialized. Run: kwaainet storage init",
        ),
        (
            &["storage", "start"],
            "Storage not initialized. Run: kwaainet storage init",
        ),
        (
            &["storage", "stop"],
            "Storage not initialized — nothing to stop.",
        ),
        // Pinned, not endorsed: a supervised `storage serve` with nothing to
        // serve exits 0, which reads as a clean stop.
        (
            &["storage", "serve"],
            "Storage not initialized. Run: kwaainet storage init",
        ),
        (
            &["storage", "destroy", "--yes"],
            "Storage not initialized — nothing to destroy.",
        ),
    ];
    for (argv, needle) in cases {
        home.run(argv).ok().stdout_has(needle);
    }
    assert_eq!(home.read("config.yaml"), before);
    assert!(!home.file("identity.key").exists());
}

/// A port nothing listens on: bound, then released.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[cfg(feature = "storage")]
fn with_storage(port: u16) -> Home {
    let home = Home::sealed();
    let store = home.file("store");
    home.run(&[
        "storage",
        "init",
        "--data-dir",
        store.to_str().unwrap(),
        "--capacity-gb",
        "1",
        "--port",
        &port.to_string(),
    ])
    .ok();
    home
}

#[cfg(feature = "storage")]
#[test]
fn storage_on_a_fresh_home_init_writes_a_config() {
    let home = Home::fresh();
    let store = home.file("store");
    home.run(&[
        "storage",
        "init",
        "--data-dir",
        store.to_str().unwrap(),
        "--capacity-gb",
        "2",
        "--port",
        &closed_port().to_string(),
    ])
    .ok()
    .stdout_has("Storage fabric initialized");
    assert!(store.join("metadata.db").exists());
    let cfg = home.run(&["config", "--json"]).ok().json();
    assert_eq!(cfg["storage"]["capacity_gb"], 2.0);
    assert_eq!(cfg["vpk_enabled"], true);
}

#[cfg(feature = "storage")]
#[test]
fn storage_status_with_the_api_down_opens_the_store() {
    let home = with_storage(closed_port());
    let store = home.file("store");
    home.run(&["storage", "status"])
        .ok()
        .stdout_has(&format!("Store:       {}", store.display()))
        .stdout_has("Capacity:    1.0 GB")
        .stdout_has("Embedded store: reachable (API not running)")
        .stdout_has("Tenants:     0 (vector tables)")
        .stdout_has("Vectors:     0");
}

#[cfg(feature = "storage")]
#[test]
fn storage_status_with_the_api_up_asks_it() {
    let api = FakeHttp::serve(vec![(
        "/api/health",
        r#"{"status":"ok","tenant_count":3,"total_vectors":1200,"capacity_gb_available":0.5}"#
            .into(),
    )]);
    let home = with_storage(api.port);
    let out = home
        .run(&["storage", "status"])
        .ok()
        .stdout_has(&format!("Storage API: ok (port {})", api.port))
        .stdout_has("Tenants:     3")
        .stdout_has("Vectors:     1200")
        .stdout_has("Available:   0.5 GB");
    assert!(!out.stdout.contains("Embedded store"), "{}", out.stdout);
    assert!(api.hit("/api/health"));
}

#[cfg(feature = "storage")]
#[test]
fn storage_start_and_stop_after_init_only_advise() {
    let home = with_storage(closed_port());
    let before = home.read("config.yaml");
    home.run(&["storage", "start"]).ok().stdout_has(
        "Use 'kwaainet start --daemon' to start all services including the storage API.",
    );
    home.run(&["storage", "stop"])
        .ok()
        .stdout_has("Use 'kwaainet stop' to stop all services including the storage API.");
    assert_eq!(home.read("config.yaml"), before);
    assert!(!home.file("run/storage_serve.pid").exists());
}

/// Without `--yes` destroy asks on stdin; an empty answer aborts.
#[cfg(feature = "storage")]
#[test]
fn storage_destroy_without_confirmation_aborts() {
    let home = with_storage(closed_port());
    let before = home.read("config.yaml");
    home.run(&["storage", "destroy"])
        .ok()
        .stdout_has("Type 'yes' to confirm:")
        .stdout_has("Aborted.");
    assert!(home.file("store/metadata.db").exists());
    assert_eq!(home.read("config.yaml"), before);
}

#[cfg(feature = "storage")]
#[test]
fn storage_status_with_a_corrupt_config_fails() {
    corrupt()
        .run(&["storage", "status"])
        .code(1)
        .stderr_has("parsing");
}

// ── vpk (no node) ────────────────────────────────────────────────────────────

#[test]
fn vpk_status_follows_enable_and_disable() {
    let home = Home::sealed();
    home.run(&["vpk", "status"])
        .ok()
        .stdout_has("VPK:      Disabled")
        .stdout_has("Enable with: kwaainet vpk enable --mode both");
    let port = closed_port().to_string();
    home.run(&["vpk", "enable", "--mode", "both", "--port", &port])
        .ok();
    home.run(&["vpk", "status"])
        .ok()
        .stdout_has("VPK:      Enabled")
        .stdout_has("Mode:     both")
        .stdout_has(&format!("Port:     {port} (local health check)"))
        .stdout_has("Local VPK: 🔴 unreachable")
        .stdout_has(&format!("VPK not responding on port {port}"));
    home.run(&["vpk", "disable"]).ok();
    home.run(&["vpk", "status"])
        .ok()
        .stdout_has("VPK:      Disabled");
}

#[test]
fn vpk_shard_and_resolve_are_not_implemented_and_succeed() {
    let home = Home::sealed();
    home.run(&["vpk", "shard", "--kb-id", "kb1", "--eve-count", "3"])
        .ok()
        .stdout_has("KB ID:     kb1")
        .stdout_has("Eve nodes: 3")
        .stdout_has("Sharding is not yet implemented as a single command.");
    home.run(&["vpk", "resolve", "--kb-id", "kb1"])
        .ok()
        .stdout_has("KB ID: kb1")
        .stdout_has("KB resolution from DHT is not yet implemented.");
    home.run(&["vpk", "resolve"]).code(2);
}

/// The tenant id is checked before the node is dialled, so this holds on every platform.
#[test]
fn vpk_tenant_rejects_a_bad_uuid_before_dialling() {
    let home = Home::sealed();
    for action in ["info", "delete"] {
        home.run(&["vpk", "tenant", action, "t1", "--eve-peer-id", PEER])
            .code(1)
            .stderr_has("invalid tenant UUID: t1");
    }
    home.run(&["vpk", "tenant", "list"]).code(2);
}

// ── reputation (no file) ─────────────────────────────────────────────────────

#[test]
fn reputation_with_no_file() {
    let home = Home::sealed();
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("No peer observations recorded yet.");
    // Pinned, not endorsed: an unknown peer is an error message with exit 0.
    home.run(&["reputation", "show", PEER])
        .ok()
        .stderr_has(&format!("No reputation data for peer: {PEER}"));
    // The running node holds the store, so with none running reset says to
    // start it, and writes nothing.
    home.run(&["reputation", "reset", PEER])
        .fails()
        .stderr_has("no node is running")
        .stderr_has("kwaainet start --daemon");
    assert!(!home.file("reputation.json").exists());
}

/// Matches the old stack's golden file: two peers, sorted by score, names and IDs cut.
#[test]
fn reputation_list_matches_the_golden_file() {
    let home = Home::sealed();
    let alpha = "12D3KooWH3uVF6wv47WnArKHk5p6cvgCJEb74UTmxztmQDc298L3";
    let long = "12D3KooWQYhTNQdmr3ArTeUHRYzFg94BKyTkoWBDWez9kSCVe2Xo";
    // 0.5 × 1.0 + 0.3 × 0.4775 + 0.2 × e^(−85/500) = 0.812
    let obs: Vec<_> = (0..12)
        .map(|i| {
            serde_json::json!({"timestamp_secs": 1_700_000_000 + i, "latency_ms": 85.0,
            "success": true, "observed_tps": 47.75, "claimed_tps": 100.0})
        })
        .collect();
    let record = |id: &str, name: &str, obs: Vec<serde_json::Value>| {
        serde_json::json!({"peer_id_b58": id, "public_name": name, "observations": obs,
            "first_seen_secs": 1_700_000_000u64, "last_seen_secs": 1_700_000_011u64})
    };
    let store = serde_json::json!({
        "peers": {
            alpha: record(alpha, "alpha-node", obs),
            long: record(long, "a-very-long-peer-name-indeed", vec![]),
        },
        "max_observations": 100,
    });
    std::fs::write(home.file("reputation.json"), store.to_string()).unwrap();
    assert_golden(
        "reputation_list.txt",
        &home.run(&["reputation", "list"]).ok().stdout,
    );
}

// ── identity ─────────────────────────────────────────────────────────────────

/// Unix only: the credential store is under the profile directory, which Windows
/// finds without reading HOME, so this would open the developer's real one.
#[cfg(unix)]
#[test]
fn identity_show_text_and_json_agree() {
    let home = Home::sealed();
    let json = home.run(&["identity", "--json", "show"]).ok().json();
    let peer = json["peer_id"].as_str().unwrap();
    assert_eq!(json["did"], format!("did:peer:{peer}"));
    assert_eq!(json["trust_tier"], "Unknown");
    assert_eq!(json["credential_count"], 0);
    let key = home.file("identity.key");
    home.run(&["identity", "show"])
        .ok()
        .stdout_has(&format!("Peer ID:    {peer}"))
        .stdout_has(&format!("Key file:   {}", key.display()))
        .stdout_has("Valid credentials: 0");
}

#[test]
fn identity_without_a_subcommand_is_a_usage_error() {
    let home = Home::sealed();
    home.run(&["identity"]).code(2);
    assert!(!home.file("identity.key").exists());
}

#[test]
fn identity_vc_commands_report_a_missing_file() {
    let home = Home::sealed();
    let missing = home.file("missing.json");
    let path = missing.to_str().unwrap();
    home.run(&["identity", "import-vc", path])
        .code(1)
        .stderr_has("reading credential file");
    home.run(&["identity", "verify-vc", path])
        .code(1)
        .stderr_has("reading VC file");
}

/// Unix only: the credential store is under the profile directory, which Windows
/// finds without reading HOME, so this would open the developer's real one.
#[cfg(unix)]
#[test]
fn identity_vc_commands_reject_a_file_that_is_not_a_credential() {
    let home = Home::sealed();
    let bad = home.file("bad.json");
    std::fs::write(&bad, "{\"not\": \"a credential\"}").unwrap();
    let path = bad.to_str().unwrap();
    home.run(&["identity", "import-vc", path]).code(1);
    home.run(&["identity", "verify-vc", path]).code(1);
    let listed = home.run(&["identity", "list-vcs"]).ok();
    assert!(
        listed.stdout.contains("No credentials stored."),
        "{}",
        listed.stdout
    );
}

/// sign-binding never mints a key: run against the wrong home it would bind a
/// fresh identity instead of the node's.
#[test]
fn identity_sign_binding_needs_an_existing_key() {
    let home = Home::sealed();
    home.run(&["identity", "sign-binding", "AAAA"])
        .code(1)
        .stderr_has("No node identity at");
    assert!(!home.file("identity.key").exists());
}

/// Unix only: the credential store is under the profile directory, which Windows
/// finds without reading HOME, so this would open the developer's real one.
#[cfg(unix)]
#[test]
fn identity_sign_binding_signs_a_summit_request() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use kwaai_trust::node_binding::{verify, BindingRequest};
    let home = Home::sealed();
    let did = home.run(&["identity", "--json", "show"]).ok().json()["did"]
        .as_str()
        .unwrap()
        .to_string();
    let account = "did:key:z6MkhaXgBZDvotDkL5257faiztiGiC2QtKLGpbnnEGta2doK";
    let request = BindingRequest::new([7u8; 32], account).unwrap();
    let encoded = URL_SAFE_NO_PAD.encode(request.to_bytes());

    let out = home
        .run(&["identity", "sign-binding", &encoded])
        .ok()
        .stdout_has(&format!("Node DID:   {did}"))
        .stdout_has(&format!("Account:    {account}"));
    let sig_line = out
        .stdout
        .lines()
        .skip_while(|l| !l.contains("Paste this signature"))
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.contains("Paste this signature"))
        .expect("a signature line");
    let sig = URL_SAFE_NO_PAD.decode(sig_line).expect("base64 signature");
    verify(&did, &request, &sig).expect("the node's key signed the request");

    home.run(&["identity", "sign-binding", "notbase64!!"])
        .code(1)
        .stderr_has("The binding request must be the exact string the summit web UI displays");
    let short = URL_SAFE_NO_PAD.encode([1u8; 8]);
    home.run(&["identity", "sign-binding", &short])
        .code(1)
        .stderr_has("Not a summit binding request");
}

/// Pinned, not endorsed: the credential store follows HOME, not KWAAINET_HOME,
/// so two nodes on one account share it. Unix only: Windows finds the profile
/// directory without reading HOME.
#[cfg(unix)]
#[test]
fn identity_credential_store_ignores_kwaainet_home() {
    let home = Home::sealed();
    let user = home.file("user-home");
    std::fs::create_dir_all(&user).unwrap();
    let args = ["identity", "show"];
    let mut cmd = home.cmd(&args);
    cmd.env("HOME", &user);
    let store = user.join(".kwaainet/credentials");
    home.run_cmd(cmd, &args)
        .ok()
        .stdout_has(&format!("Cred store: {}", store.display()));
    assert!(
        home.file("identity.key").exists(),
        "the key follows KWAAINET_HOME"
    );
    assert!(!user.join(".kwaainet/identity.key").exists());
}

/// Pinned, not endorsed: `--json` is accepted for every subcommand but only `show`
/// uses it. Unix only, as the credential-store tests above.
#[cfg(unix)]
#[test]
fn identity_list_vcs_ignores_json() {
    let home = Home::sealed();
    let out = home.run(&["identity", "--json", "list-vcs"]).ok();
    assert!(serde_json::from_str::<serde_json::Value>(&out.stdout).is_err());
    assert!(
        out.stdout.contains("Verifiable Credentials"),
        "{}",
        out.stdout
    );
}

// ── commands that dial the node, with none running ───────────────────────────

/// Unix only: on Windows these dial a fixed 127.0.0.1:5005, whatever node is there.
/// Pinned, not endorsed: the p2p commands report the failure and exit 0.
#[cfg(unix)]
#[test]
fn more_daemon_commands_without_a_node() {
    const NOT_RUNNING: &str = "Cannot connect to the KwaaiNet node — is it running?";
    let cases: &[(&[&str], i32, &str, &str)] = &[
        (
            &["p2p", "peers", "send", "--peer", PEER, "--message", "hi"],
            0,
            NOT_RUNNING,
            "",
        ),
        (&["p2p", "probe", "--peer", PEER], 0, NOT_RUNNING, ""),
        (&["vpk", "discover", "--json"], 0, NOT_RUNNING, ""),
        (
            &["shard", "run", "hello"],
            1,
            "KwaaiNet node is not running",
            "Total blocks: 32",
        ),
        (
            &["shard", "run", "hello", "--model", "kwaai-test/Tiny.v1"],
            1,
            "KwaaiNet node is not running",
            "DHT prefix:   Tiny-v1",
        ),
        // The node is dialled before the circuit is looked up.
        (
            &["shard", "run", "hello", "--circuit", "nope"],
            1,
            "KwaaiNet node is not running",
            "Prompt:       \"hello\"",
        ),
        (
            &[
                "shard",
                "chain",
                "--dht-prefix",
                "Tiny-v1",
                "--total-blocks",
                "4",
            ],
            1,
            "KwaaiNet node is not running",
            "Querying 4 blocks from DHT",
        ),
        (
            &["shard", "circuit", "create"],
            1,
            "Cannot connect to node — is it running?",
            "Total blocks: 32",
        ),
        (
            &["vpk", "tenant", "create", "--eve-peer-id", PEER],
            1,
            "connect to p2pd — is 'kwaainet start --daemon' running?",
            "",
        ),
        (
            &[
                "vpk",
                "tenant",
                "info",
                "00000000-0000-0000-0000-000000000001",
                "--eve-peer-id",
                PEER,
            ],
            1,
            "connect to p2pd — is 'kwaainet start --daemon' running?",
            "",
        ),
        (
            &[
                "vpk",
                "bench",
                "--eve-peer-ids",
                PEER,
                "--qdrant-url",
                "http://127.0.0.1:1",
            ],
            1,
            "connect to p2pd — is 'kwaainet start --daemon' running?",
            "VPK Shard Benchmark",
        ),
    ];
    for (argv, code, err, out) in cases {
        let home = Home::sealed();
        home.run(argv).code(*code).stderr_has(err).stdout_has(out);
        assert!(!home.file("run/circuits.json").exists(), "{argv:?}");
    }
}

/// Clap's checks come first; `connect` dials the node before it parses `--addr`
/// or `--peer`. Pinned, not endorsed: so a bad address reads as "no node", exit 0.
#[cfg(unix)]
#[test]
fn p2p_connect_argument_errors() {
    let home = Home::sealed();
    home.run(&["p2p", "peers", "connect"]).code(2);
    home.run(&["p2p", "peers", "connect", "--addr", "x", "--peer", PEER])
        .code(2);
    // The payload is checked before the node is dialled, and refused with exit 0.
    home.run(&["p2p", "peers", "send", "--peer", PEER])
        .ok()
        .stderr_has(
            "no payload — pass exactly one of --message, --payload-hex, --payload-bin, or --stdin",
        );
    home.run(&[
        "p2p",
        "peers",
        "send",
        "--peer",
        PEER,
        "--message",
        "a",
        "--stdin",
    ])
    .code(2);
    for bad in [&["--addr", "notamultiaddr"][..], &["--peer", "bad"]] {
        let mut argv = vec!["p2p", "peers", "connect"];
        argv.extend(bad);
        home.run(&argv)
            .ok()
            .stderr_has("Cannot connect to the KwaaiNet node — is it running?");
    }
}
