//! The node lifecycle through the real binary, from sealed homes only.
//! Unix only: Windows stops a node with `taskkill /F` and needs a TCP control socket.
#![cfg(unix)]

mod support;

use std::process::Child;
use std::time::Duration;

use support::{wait_for, Home};

const STARTUP: Duration = Duration::from_secs(60);
const SHUTDOWN: Duration = Duration::from_secs(20);

/// As the product decides it: an unreaped zombie is not alive.
fn alive(pid: u32) -> bool {
    let mut sys = sysinfo::System::new();
    let pid = sysinfo::Pid::from_u32(pid);
    sys.refresh_process(pid);
    sys.process(pid)
        .is_some_and(|p| p.status() != sysinfo::ProcessStatus::Zombie)
}

/// The arguments a running process was started with, as the OS reports them.
fn cmdline(pid: u32) -> Vec<String> {
    let mut sys = sysinfo::System::new();
    let pid = sysinfo::Pid::from_u32(pid);
    sys.refresh_process_specifics(
        pid,
        sysinfo::ProcessRefreshKind::new().with_cmd(sysinfo::UpdateKind::Always),
    );
    let cmd = sys
        .process(pid)
        .map(|p| p.cmd().to_vec())
        .unwrap_or_default();
    assert!(!cmd.is_empty(), "no argv readable for {pid}");
    cmd
}

/// SIGKILLs whatever node a test left running, even when it panicked.
struct Reaper<'a> {
    home: &'a Home,
    child: Option<Child>,
    /// Daemons not yet seen to exit; drop one once it has, so its PID cannot be reused.
    pids: Vec<u32>,
    /// A `start` ran: its daemon may exist before anything learned its PID.
    detached: bool,
    /// The child, once waited on: its PID is free for reuse, so never signal it.
    reaped: Option<u32>,
}

impl Reaper<'_> {
    fn exited(&mut self, pid: u32) {
        self.pids.retain(|&p| p != pid);
    }
}

impl Drop for Reaper<'_> {
    fn drop(&mut self) {
        // A test that panicked may have spawned a daemon it never learned the PID of.
        if self.detached && std::thread::panicking() {
            wait_for(Duration::from_secs(5), || {
                self.home.recorded_pid().is_some()
            });
        }
        let recorded = self.home.recorded_pid().filter(|&p| Some(p) != self.reaped);
        for pid in self.pids.iter().copied().chain(recorded) {
            if alive(pid) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Logged just before the node's event loop, which is where SIGTERM is first
/// handled: a signal any earlier kills it outright, with no cleanup.
const RUNNING: &str = "KwaaiNet node running";

/// Files a running node holds in its home; a node binding elsewhere never comes up.
const RUN_FILES: [&str; 3] = ["run/kwaainet.grpc", "run/kwaai.sock", "ctl.sock"];

/// Wait for the `nth` node started on this home's log to reach its event loop.
fn wait_until_running(home: &Home, pid: u32, nth: usize) {
    let up = wait_for(STARTUP, || {
        home.recorded_pid() == Some(pid)
            && RUN_FILES.iter().all(|f| home.file(f).exists())
            && home.read("logs/kwaainet.log").matches(RUNNING).count() >= nth
    });
    assert!(
        up,
        "node {pid} never came up; log:\n{}",
        home.read("logs/kwaainet.log")
    );
    // The first poll of the shutdown arm follows the log line by microseconds;
    // a signal before it gets the default action. Known flake source on a loaded box.
    std::thread::sleep(Duration::from_millis(500));
}

fn spawn_run_node(home: &Home) -> Child {
    home.assert_sealed();
    std::fs::create_dir_all(home.file("logs")).unwrap();
    let log = std::fs::File::create(home.file("logs/kwaainet.log")).unwrap();
    // Its own process group, so a group signal never reaches the test harness.
    use std::os::unix::process::CommandExt;
    home.cmd(&["run-node", "--no-contribute"])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0)
        .spawn()
        .expect("spawn run-node")
}

#[test]
fn run_node_holds_the_home_until_stop() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    let status = home.run(&["status", "--json"]).ok().json();
    assert_eq!(status["running"], true);
    assert_eq!(status["pid"], pid);

    // A second node on the same home is refused before it touches anything.
    home.assert_sealed();
    home.run(&["run-node", "--no-contribute"])
        .fails()
        .stderr_has("another KwaaiNet node is running");
    assert_eq!(
        home.recorded_pid(),
        Some(pid),
        "the refused node left the PID file alone"
    );

    // A config edit is written, and the running node reloads it and names
    // what waits for a restart.
    home.run(&["config", "set", "public_name", "bob"])
        .ok()
        .stdout_has("Needs a restart to take effect: public_name");
    assert!(home.read("config.yaml").contains("bob"));

    home.run(&["stop"])
        .ok()
        .stdout_has("KwaaiNet daemon stopped");
    let mut child = reaper.child.take().unwrap();
    let exited = wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some());
    assert!(exited, "run-node outlived stop");
    reaper.reaped = Some(pid);
    assert!(child.wait().unwrap().success(), "SIGTERM is a clean exit");
    assert!(!home.pid_file().exists());
    assert!(
        !home.file("run/kwaainet.grpc").exists(),
        "the gRPC port file goes with the node"
    );
    assert_eq!(
        home.run(&["status", "--json"]).ok().json()["running"],
        false
    );
}

/// `start --daemon` prints the child's PID; this is the number it printed.
fn started_pid(stdout: &str) -> u32 {
    let tail = stdout
        .split("(PID ")
        .nth(1)
        .expect("start prints the daemon PID");
    tail.split(')')
        .next()
        .unwrap()
        .trim()
        .parse()
        .expect("a numeric PID")
}

#[test]
fn start_daemon_restart_and_stop() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: None,
        pids: vec![],
        detached: true,
        reaped: None,
    };
    // `--model` skips start's read of the network map.
    let flags = [
        "--model",
        "kwaai-test/no-such-model",
        "--no-contribute",
        "--grpc-port",
        "0",
    ];

    home.assert_sealed();
    let mut argv = vec!["start", "--daemon"];
    argv.extend(flags);
    let out = home.run(&argv).ok().stdout_has("KwaaiNet daemon started");
    let first = started_pid(&out.stdout);
    reaper.pids.push(first);
    wait_until_running(&home, first, 1);

    // The flags are remembered beside the PID file, never in config.yaml.
    let recorded: serde_json::Value =
        serde_json::from_str(&home.read("run/start-args.json")).expect("start-args.json");
    assert_eq!(recorded["model"], "kwaai-test/no-such-model");
    assert_eq!(recorded["no_contribute"], true);
    assert!(!home.read("config.yaml").contains("no-such-model"));
    // What the node was actually given, not just what was written down.
    let node_flags = |pid| cmdline(pid).into_iter().skip(1).collect::<Vec<_>>();
    let given = node_flags(first);
    assert_eq!(given.first().map(String::as_str), Some("run-node"));
    for flag in flags {
        assert!(
            given.iter().any(|a| a == flag),
            "run-node lacks {flag}: {given:?}"
        );
    }

    // A second start is refused while the first runs.
    home.run(&argv).code(1).stdout_has("already running");

    // Restart relaunches the same instance under a new PID.
    home.assert_sealed();
    let out = home
        .run(&["restart"])
        .ok()
        .stdout_has("KwaaiNet daemon restarted");
    let second = started_pid(&out.stdout);
    reaper.pids.push(second);
    assert_ne!(first, second);
    assert!(
        wait_for(SHUTDOWN, || !alive(first)),
        "the old daemon outlived restart"
    );
    reaper.exited(first);
    wait_until_running(&home, second, 2);
    let after: serde_json::Value = serde_json::from_str(&home.read("run/start-args.json")).unwrap();
    assert_eq!(after, recorded, "restart keeps the recorded flags");
    // start-args.json is rewritten from what restart read back, so it alone
    // cannot show the new node got the flags; its own argv can.
    assert_eq!(node_flags(second), given, "restart passes the same flags");

    home.run(&["stop"])
        .ok()
        .stdout_has("KwaaiNet daemon stopped");
    assert!(
        wait_for(SHUTDOWN, || !alive(second)),
        "the daemon outlived stop"
    );
    reaper.exited(second);
    assert!(!home.pid_file().exists());
    assert!(
        !home.file("run/start-args.json").exists(),
        "stop forgets the flags"
    );
}

/// `kill <pid>` signals the node alone; Ctrl-C signals its whole process group.
#[test]
fn a_node_stopped_by_signal_cleans_up_its_run_files() {
    use nix::sys::signal::{kill, killpg, Signal};
    use nix::unistd::Pid;
    for (how, group, signal) in [
        ("SIGTERM to the process", false, Signal::SIGTERM),
        ("SIGINT to the group", true, Signal::SIGINT),
    ] {
        let home = Home::sealed();
        let mut reaper = Reaper {
            home: &home,
            child: Some(spawn_run_node(&home)),
            pids: vec![],
            detached: false,
            reaped: None,
        };
        let pid = reaper.child.as_ref().unwrap().id();
        wait_until_running(&home, pid, 1);

        let target = Pid::from_raw(pid as i32);
        if group {
            killpg(target, signal).unwrap();
        } else {
            kill(target, signal).unwrap();
        }
        let mut child = reaper.child.take().unwrap();
        assert!(
            wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some()),
            "{how}: the node outlived the signal"
        );
        reaper.reaped = Some(pid);
        assert!(child.wait().unwrap().success(), "{how}: a clean exit");
        assert!(!home.pid_file().exists(), "{how}: PID file left behind");
        assert!(
            !home.file("run/kwaainet.grpc").exists(),
            "{how}: gRPC port file left behind"
        );
    }
}

fn sighup(pid: u32) {
    use nix::sys::signal::{kill, Signal};
    kill(nix::unistd::Pid::from_raw(pid as i32), Signal::SIGHUP).unwrap();
}

fn logged(home: &Home, line: &str) -> bool {
    wait_for(SHUTDOWN, || home.read("logs/kwaainet.log").contains(line))
}

/// `shard serve` rewrites the block range and SIGHUPs the node to re-announce it.
#[test]
fn sighup_rereads_the_block_range_and_the_node_stays_up() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    let cfg = home.read("config.yaml") + "start_block: 4\nblocks: 8\n";
    std::fs::write(home.file("config.yaml"), cfg).unwrap();
    home.assert_sealed();
    sighup(pid);
    assert!(
        logged(&home, "→ [4–12)"),
        "no block range update; log:\n{}",
        home.read("logs/kwaainet.log")
    );
    assert!(alive(pid), "SIGHUP killed the node");
    assert_eq!(home.run(&["status", "--json"]).ok().json()["pid"], pid);

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);
    assert!(child.wait().unwrap().success());
}

const CORRUPT: &str = "port: [unclosed\n";

fn write_sealed_range(home: &Home, start: u32) {
    let cfg = format!(
        "{}start_block: {start}\nblocks: 8\n",
        support::SEALED_CONFIG
    );
    std::fs::write(home.file("config.yaml"), cfg).unwrap();
    home.assert_sealed();
}

/// The node read its config at start-up; a broken file afterwards must not reach it.
#[test]
fn a_corrupt_config_does_not_reach_a_running_node() {
    let home = Home::sealed();
    write_sealed_range(&home, 4);
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    std::fs::write(home.file("config.yaml"), CORRUPT).unwrap();
    sighup(pid);
    assert!(logged(&home, "SIGHUP received — re-reading config"));
    // It says why it kept the running config, naming the file.
    assert!(
        logged(
            &home,
            "config reload refused, the node keeps its running config"
        ),
        "log:\n{}",
        home.read("logs/kwaainet.log")
    );
    assert_eq!(
        home.read("config.yaml"),
        CORRUPT,
        "the node rewrote the file"
    );
    assert_eq!(home.run(&["status", "--json"]).ok().json()["pid"], pid);

    // The next valid reload starts from [4–12): the corrupt one changed nothing.
    write_sealed_range(&home, 6);
    sighup(pid);
    assert!(
        logged(&home, "[4–12) → [6–14)"),
        "log:\n{}",
        home.read("logs/kwaainet.log")
    );
    assert!(alive(pid));

    home.run(&["stop"])
        .ok()
        .stdout_has("KwaaiNet daemon stopped");
    let mut child = reaper.child.take().unwrap();
    assert!(
        wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some()),
        "stop needs no config, yet the node outlived it"
    );
    reaper.reaped = Some(pid);
    assert!(child.wait().unwrap().success());
}

/// A config that does not parse is refused before the running node is touched.
#[test]
fn restart_with_a_corrupt_config_leaves_the_node_running() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: true,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    std::fs::write(home.file("config.yaml"), CORRUPT).unwrap();
    home.run(&["restart"]).code(1).stderr_has("parsing");
    assert_eq!(
        home.read("config.yaml"),
        CORRUPT,
        "restart rewrote the file"
    );
    assert!(alive(pid), "a refused restart stopped the node");
    assert_eq!(home.recorded_pid(), Some(pid));

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    let exited = wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some());
    assert!(exited, "the node outlived stop");
    reaper.reaped = Some(pid);
}

#[test]
fn restart_with_a_corrupt_config_and_no_node_starts_none() {
    let home = Home::sealed();
    let _reaper = Reaper {
        home: &home,
        child: None,
        pids: vec![],
        detached: true,
        reaped: None,
    };
    std::fs::write(home.file("config.yaml"), CORRUPT).unwrap();
    home.run(&["restart"]).code(1).stderr_has("parsing");
    assert!(!home.pid_file().exists());
}

#[test]
fn status_and_node_health_report_a_running_node() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    let json = home.run(&["status", "--json"]).ok().json();
    assert_eq!(json["running"], true);
    assert!(json["uptime_secs"].is_u64(), "{json}");
    assert!(json["memory_mb"].is_f64(), "{json}");
    assert_eq!(json["shard_running"], false);
    home.run(&["status"])
        .ok()
        .stdout_has("Status:  Running")
        .stdout_has(&format!("PID:     {pid}"))
        .stdout_has(" MB")
        .stdout_has("shard serve:    off");

    home.run(&["node-health"])
        .ok()
        .stdout_has("kwaainet daemon : ✅ running")
        .stdout_has("p2p node        : ✅ running")
        .stdout_has("connected peers : 0")
        .stdout_has("Ollama (:1)    : ❌ unreachable");

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);
}

const MAP_REPO: &str = "https://huggingface.co/unsloth/Llama-3.1-8B-Instruct";

/// Ollama has llama3.1:8b; the map serves Llama-3.1-8B-Instruct on two servers.
fn ollama_and_map() -> support::FakeHttp {
    let report = serde_json::json!({"model_reports": [{
        "short_name": "Llama-3.1-8B-Instruct",
        "dht_prefix": "Llama-3-1-8B-Instruct-hf",
        "repository": MAP_REPO,
        "num_blocks": 32,
        "server_rows": [{}, {}],
    }]});
    support::FakeHttp::serve(vec![
        ("/api/tags", r#"{"models":[{"name":"llama3.1:8b"}]}"#.into()),
        ("/api/v1/state", report.to_string()),
    ])
}

fn yaml(home: &Home) -> serde_yaml::Value {
    serde_yaml::from_str(&home.read("config.yaml")).unwrap()
}

/// Without `--model`, start swaps an Ollama ref for the best map match and writes
/// the model fields to config.yaml; nothing else in the file changes.
#[test]
fn start_switches_to_the_map_model_and_persists_only_the_model_fields() {
    let http = ollama_and_map();
    let home = Home::sealed_with(&http, "model: qwen2.5:7b\n");
    let mut reaper = Reaper {
        home: &home,
        child: None,
        pids: vec![],
        detached: true,
        reaped: None,
    };
    let model_keys = ["model", "model_dht_prefix", "model_repository"];
    let without_model = |v: serde_yaml::Value| {
        let mut m = v.as_mapping().unwrap().clone();
        for k in model_keys {
            m.remove(k);
        }
        m
    };
    let before = home.run(&["config", "--json"]).ok().json();

    let out = home
        .run(&["start", "--daemon", "--no-contribute", "--grpc-port", "0"])
        .ok()
        .stdout_has("Switching model  qwen2.5:7b  →  llama3.1:8b")
        .stdout_has("KwaaiNet daemon started");
    assert!(http.hit("/api/tags") && http.hit("/api/v1/state"));
    let pid = started_pid(&out.stdout);
    reaper.pids.push(pid);
    wait_until_running(&home, pid, 1);

    let cfg = yaml(&home);
    assert_eq!(cfg["model"], "llama3.1:8b");
    assert_eq!(cfg["model_dht_prefix"], "Llama-3-1-8B-Instruct-hf");
    assert_eq!(cfg["model_repository"], MAP_REPO);
    let after = home.run(&["config", "--json"]).ok().json();
    let before: serde_yaml::Value = serde_json::from_value(before).unwrap();
    let after: serde_yaml::Value = serde_json::from_value(after).unwrap();
    assert_eq!(without_model(after), without_model(before));

    home.run(&["stop"]).ok();
    assert!(
        wait_for(SHUTDOWN, || !alive(pid)),
        "the daemon outlived stop"
    );
    reaper.exited(pid);
}

/// Pinned, not endorsed: start reads the map and writes config.yaml before it
/// checks for a running node, so a refused start still changes the model.
#[test]
fn a_refused_start_still_applies_the_map_model() {
    let http = ollama_and_map();
    let home = Home::sealed_with(&http, "model: qwen2.5:7b\n");
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: true,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    home.run(&["start", "--daemon", "--no-contribute"])
        .code(1)
        .stdout_has("already running");
    assert!(http.hit("/api/v1/state"));
    assert_eq!(yaml(&home)["model"], "llama3.1:8b", "refused, yet written");
    assert_eq!(home.recorded_pid(), Some(pid));

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);
}

/// A map with no usable answer leaves the configured model alone and config.yaml unwritten.
#[test]
fn start_without_a_usable_map_keeps_the_configured_model() {
    let ollama = support::FakeHttp::serve(vec![(
        "/api/tags",
        r#"{"models":[{"name":"llama3.1:8b"}]}"#.into(),
    )]);
    let home = Home::sealed_with(&ollama, "model: qwen2.5:7b\n");
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: true,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);
    let before = home.read("config.yaml");

    home.run(&["start", "--daemon", "--no-contribute"])
        .code(1)
        .stdout_has("Could not reach network map");
    assert!(ollama.hit("/api/tags"), "start never asked Ollama");
    assert_eq!(home.read("config.yaml"), before);

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);
}

/// Stop the node `pid` through the CLI and wait for it to go.
fn stop_and_wait(home: &Home, reaper: &mut Reaper, pid: u32) {
    home.run(&["stop"])
        .ok()
        .stdout_has("KwaaiNet daemon stopped");
    assert!(
        wait_for(SHUTDOWN, || !alive(pid)),
        "the daemon outlived stop"
    );
    reaper.exited(pid);
}

/// Foreground `start` runs the node in its own process; Ctrl-C reaches its group.
#[test]
fn start_in_the_foreground_stops_cleanly_on_a_signal() {
    use nix::sys::signal::{kill, killpg, Signal};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt;
    for (how, group, signal) in [
        ("SIGINT to the group", true, Signal::SIGINT),
        ("SIGTERM to the process", false, Signal::SIGTERM),
    ] {
        let home = Home::sealed();
        let before = home.read("config.yaml");
        std::fs::create_dir_all(home.file("logs")).unwrap();
        let log = std::fs::File::create(home.file("logs/kwaainet.log")).unwrap();
        home.assert_sealed();
        let child = home
            .cmd(&[
                "start",
                "--model",
                "kwaai-test/no-such-model",
                "--no-contribute",
                "--grpc-port",
                "0",
            ])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .process_group(0)
            .spawn()
            .expect("spawn start");
        let mut reaper = Reaper {
            home: &home,
            child: Some(child),
            pids: vec![],
            detached: false,
            reaped: None,
        };
        let pid = reaper.child.as_ref().unwrap().id();
        wait_until_running(&home, pid, 1);
        assert!(
            home.read("logs/kwaainet.log")
                .contains("Starting KwaaiNet Node"),
            "{how}: start printed no header"
        );
        assert!(
            !home.file("run/start-args.json").exists(),
            "{how}: a foreground start records no relaunch flags"
        );

        let target = Pid::from_raw(pid as i32);
        if group {
            killpg(target, signal).unwrap();
        } else {
            kill(target, signal).unwrap();
        }
        let mut child = reaper.child.take().unwrap();
        assert!(
            wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some()),
            "{how}: the node outlived the signal"
        );
        reaper.reaped = Some(pid);
        assert!(child.wait().unwrap().success(), "{how}: a clean exit");
        assert!(!home.pid_file().exists(), "{how}: PID file left behind");
        assert!(!home.file("run/kwaainet.grpc").exists(), "{how}");
        assert_eq!(home.read("config.yaml"), before, "{how}: config rewritten");
    }
}

/// A PID file naming a dead process does not block a start; the flags given to
/// start reach the node and never config.yaml.
#[test]
fn start_daemon_over_a_stale_pid_file_and_never_saves_its_flags() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: None,
        pids: vec![],
        detached: true,
        reaped: None,
    };
    std::fs::create_dir_all(home.file("run")).unwrap();
    std::fs::write(home.pid_file(), "2000000000").unwrap();
    let before = home.read("config.yaml");

    home.assert_sealed();
    let out = home
        .run(&[
            "start",
            "--daemon",
            "--model",
            "kwaai-test/no-such-model",
            "--no-contribute",
            "--grpc-port",
            "0",
            "--public-name",
            "kwaai-test-flag",
            "--blocks",
            "3",
        ])
        .ok()
        .stdout_has("Name:    kwaai-test-flag")
        .stdout_has("Blocks:  3")
        .stdout_has("KwaaiNet daemon started");
    let pid = started_pid(&out.stdout);
    reaper.pids.push(pid);
    wait_until_running(&home, pid, 1);

    assert_eq!(home.read("config.yaml"), before, "start saved a flag");
    let recorded: serde_json::Value =
        serde_json::from_str(&home.read("run/start-args.json")).unwrap();
    assert_eq!(recorded["public_name"], "kwaai-test-flag");
    assert_eq!(recorded["blocks"], 3);
    assert_eq!(home.run(&["config", "--json"]).ok().json()["blocks"], 8);

    // The node is up and logging where `logs` looks.
    home.run(&["logs", "-n", "500"]).ok().stdout_has(RUNNING);

    stop_and_wait(&home, &mut reaper, pid);
    assert_eq!(home.read("config.yaml"), before, "stop saved a flag");
}

#[test]
fn restart_with_no_node_and_no_start_args_starts_a_bare_daemon() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: None,
        pids: vec![],
        detached: true,
        reaped: None,
    };
    let before = home.read("config.yaml");
    home.assert_sealed();
    let out = home
        .run(&["restart"])
        .ok()
        .stdout_has("Restarting KwaaiNet Node")
        .stdout_has("KwaaiNet daemon restarted");
    let pid = started_pid(&out.stdout);
    reaper.pids.push(pid);
    wait_until_running(&home, pid, 1);

    let argv: Vec<String> = cmdline(pid).into_iter().skip(1).collect();
    assert_eq!(
        argv,
        ["run-node"],
        "a relaunch with nothing recorded is bare"
    );
    let recorded: serde_json::Value =
        serde_json::from_str(&home.read("run/start-args.json")).expect("start-args.json");
    assert_eq!(recorded["no_contribute"], false);
    assert!(recorded["model"].is_null());
    assert_eq!(home.read("config.yaml"), before);

    stop_and_wait(&home, &mut reaper, pid);
}

/// Pinned, not endorsed: a node started without `start --daemon` has no
/// start-args.json, so restart and reconnect relaunch it without its flags.
#[test]
fn a_relaunch_of_a_node_without_start_args_drops_its_flags() {
    for verb in ["restart", "reconnect"] {
        let home = Home::sealed();
        let mut reaper = Reaper {
            home: &home,
            child: Some(spawn_run_node(&home)),
            pids: vec![],
            detached: true,
            reaped: None,
        };
        let first = reaper.child.as_ref().unwrap().id();
        wait_until_running(&home, first, 1);
        assert!(cmdline(first).iter().any(|a| a == "--no-contribute"));
        assert!(!home.file("run/start-args.json").exists());

        home.assert_sealed();
        // No PATH: had the node died, reconnect would restart a real installed service.
        let mut cmd = home.cmd(&[verb]);
        cmd.env("PATH", home.file("no-tools"));
        let out = home.run_cmd(cmd, &[verb]).ok();
        let second = started_pid(&out.stdout);
        reaper.pids.push(second);
        let mut child = reaper.child.take().unwrap();
        assert!(
            wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some()),
            "{verb}: the old node outlived it"
        );
        reaper.reaped = Some(first);
        wait_until_running(&home, second, 2);
        let argv: Vec<String> = cmdline(second).into_iter().skip(1).collect();
        assert_eq!(argv, ["run-node"], "{verb} kept the flags: update this pin");

        stop_and_wait(&home, &mut reaper, second);
    }
}

/// Reconnect is a restart that keeps the recorded flags and leaves them recorded.
#[test]
fn reconnect_relaunches_a_running_node_with_its_recorded_flags() {
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: None,
        pids: vec![],
        detached: true,
        reaped: None,
    };
    let flags = [
        "--model",
        "kwaai-test/no-such-model",
        "--no-contribute",
        "--grpc-port",
        "0",
    ];
    let mut argv = vec!["start", "--daemon"];
    argv.extend(flags);
    home.assert_sealed();
    let first = started_pid(&home.run(&argv).ok().stdout);
    reaper.pids.push(first);
    wait_until_running(&home, first, 1);
    let recorded = home.read("run/start-args.json");

    home.assert_sealed();
    let out = home
        .run(&["reconnect"])
        .ok()
        .stdout_has("P2P Network Reconnection")
        .stdout_has("Reconnecting to P2P network.");
    let second = started_pid(&out.stdout);
    reaper.pids.push(second);
    assert_ne!(first, second);
    assert!(
        wait_for(SHUTDOWN, || !alive(first)),
        "the old node outlived reconnect"
    );
    reaper.exited(first);
    wait_until_running(&home, second, 2);
    let given: Vec<String> = cmdline(second).into_iter().skip(1).collect();
    for flag in flags {
        assert!(given.iter().any(|a| a == flag), "lacks {flag}: {given:?}");
    }
    assert_eq!(home.read("run/start-args.json"), recorded);

    stop_and_wait(&home, &mut reaper, second);
}

/// Against a sealed node with no peers. Pinned, not endorsed: every failure exits 0.
#[test]
fn p2p_commands_against_a_sealed_node() {
    const ALPHA: &str = "12D3KooWQ8vrERR8bnPByEjjtqV6hTWehaf8TmK7qR1cUsyrPpfZ";
    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    let peer = home.run(&["identity", "--json", "show"]).ok().json()["peer_id"]
        .as_str()
        .unwrap()
        .to_string();
    home.run(&["p2p", "info"])
        .ok()
        .stdout_has("KwaaiNet P2P — Local Node Identity")
        .stdout_has(&format!("Peer ID:  {peer}"))
        .stdout_has("[direct] /ip4/127.0.0.1/tcp/");
    support::assert_golden(
        "p2p_peers_list_empty.txt",
        &home.run(&["p2p", "peers", "list"]).ok().stdout,
    );
    support::assert_golden(
        "p2p_peers_find_not_found.txt",
        &home
            .run(&["p2p", "peers", "find", ALPHA, "--timeout", "7"])
            .ok()
            .stdout,
    );

    let addr = format!("/ip4/127.0.0.1/tcp/1/p2p/{ALPHA}");
    home.run(&["p2p", "peers", "connect", "--addr", &addr])
        .ok()
        .stdout_has(&format!("Multiaddr:   {addr}"))
        .stderr_has("connect_peer failed");
    home.run(&["p2p", "peers", "connect", "--addr", "notamultiaddr"])
        .ok()
        .stderr_has("--addr rejected: parse --addr as multiaddr");
    home.run(&["p2p", "peers", "connect", "--peer", "bad"])
        .ok()
        .stderr_has("--peer is not a valid base58 peer ID");
    home.run(&[
        "p2p",
        "peers",
        "send",
        "--peer",
        ALPHA,
        "--message",
        "hi",
        "--timeout",
        "2",
    ])
    .ok()
    .stdout_has("Payload: 2 bytes")
    .stderr_has("call_unary_handler failed");
    home.run(&[
        "p2p",
        "probe",
        "--peer",
        ALPHA,
        "--count",
        "1",
        "--timeout",
        "2",
    ])
    .ok()
    .stdout_has("Calls:   1 (plus 1 warm-up, excluded)")
    .stderr_has("could not reach the peer");

    // Commands that read only local state answer the same with the node up.
    home.run(&["shard", "status"])
        .ok()
        .stdout_has("Range:        [0, 8)");
    home.run(&["vpk", "status"])
        .ok()
        .stdout_has("VPK:      Disabled");

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);
}

/// A reputation.json in today's format, one peer per `(id, name)`.
fn reputation_file(peers: &[(&str, &str)]) -> String {
    let obs: Vec<_> = (0..6)
        .map(|i| serde_json::json!({"timestamp_secs": 1_700_000_000 + i, "latency_ms": 40.0, "success": true}))
        .collect();
    let peers: serde_json::Map<_, _> = peers
        .iter()
        .map(|(id, name)| {
            (
                id.to_string(),
                serde_json::json!({"peer_id_b58": id, "public_name": name, "observations": obs,
                    "first_seen_secs": 1_700_000_000u64, "last_seen_secs": 1_700_000_005u64}),
            )
        })
        .collect();
    serde_json::json!({"peers": peers, "max_observations": 100}).to_string()
}

/// `reputation` asks the running node, which holds the store in memory: what
/// it lists is the node's copy, not the file, and a reset changes that copy
/// at once and saves it. Stopped, list and show read what it saved.
#[test]
fn reputation_commands_use_the_running_node() {
    const CAROL: &str = "12D3KooWQn6BV54Gb5jRXCG9iSBFKKPAsATTcGnmY368RkFb2ZNk";
    const DAVE: &str = "12D3KooWH3uVF6wv47WnArKHk5p6cvgCJEb74UTmxztmQDc298L3";
    let home = Home::sealed();
    std::fs::write(
        home.file("reputation.json"),
        reputation_file(&[(CAROL, "carol-orin"), (DAVE, "dave-jetson")]),
    )
    .unwrap();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    // The file now disagrees with the node: it names a peer the node never
    // loaded and lacks both it did. The commands must show the node's copy.
    std::fs::write(
        home.file("reputation.json"),
        reputation_file(&[("12D3KooWfileonlyfileonlyfileonly", "file-only")]),
    )
    .unwrap();
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("carol-orin")
        .stdout_has("dave-jetson")
        .stdout_has("2 peer(s) observed.");
    let listed = home.run(&["reputation", "list"]).ok().stdout;
    assert!(!listed.contains("file-only"), "read the file: {listed}");
    home.run(&["reputation", "show", &CAROL[..16]])
        .ok()
        .stdout_has(&format!("ID:           {CAROL}"))
        .stdout_has("Samples:      6");

    home.run(&["reputation", "reset", &CAROL[..16]])
        .ok()
        .stdout_has(&format!("Cleared reputation data for: {CAROL}"));
    // At once, in the node, and saved: the file is the node's copy again.
    let after = home.run(&["reputation", "list"]).ok().stdout;
    assert!(!after.contains("carol-orin"), "still listed: {after}");
    assert!(after.contains("dave-jetson"), "{after}");
    let saved = home.read("reputation.json");
    assert!(!saved.contains(CAROL) && saved.contains(DAVE) && !saved.contains("file-only"));
    home.run(&["reputation", "reset", "12D3KooWnobody"])
        .ok()
        .stdout_has("No reputation data for peer: 12D3KooWnobody");

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);

    // Stopped: list and show read what the node saved; reset says what to do.
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("dave-jetson")
        .stdout_has("1 peer(s) observed.");
    home.run(&["reputation", "show", DAVE])
        .ok()
        .stdout_has(&format!("ID:           {DAVE}"));
    home.run(&["reputation", "reset", DAVE])
        .fails()
        .stderr_has("no node is running");
}

/// Stands in for the node's control socket: counts every connection made to
/// it and drops each at once, so a client that dials it fails.
struct SocketSpy {
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl SocketSpy {
    fn bind(path: &std::path::Path) -> Self {
        let listener = std::os::unix::net::UnixListener::bind(path).expect("bind the spy");
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });
        Self { hits }
    }

    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// One `Session` op on the node's gRPC socket, collected to its Done or Error.
fn session_op(
    home: &Home,
    body: kwaai_rpc::v1::client_frame::Body,
) -> Vec<kwaai_rpc::v1::server_frame::Body> {
    use futures::StreamExt as _;
    use kwaai_rpc::v1::{kwaai_net_client::KwaaiNetClient, server_frame, ClientFrame};

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        // The client reads the token from the run directory it is handed.
        let conn = kwaai_rpc::connect(&home.file("run"))
            .await
            .expect("connect to the node's gRPC socket");
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(ClientFrame {
            id: 1,
            body: Some(body),
        })
        .await
        .unwrap();
        let mut inbound = KwaaiNetClient::new(conn)
            .session(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .expect("open Session")
            .into_inner();
        let mut out = Vec::new();
        let collect = async {
            while let Some(Ok(frame)) = inbound.next().await {
                let body = frame.body.expect("a body");
                let end = matches!(
                    body,
                    server_frame::Body::Done(_) | server_frame::Body::Error(_)
                );
                out.push(body);
                if end {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(60), collect)
            .await
            .expect("the op ended");
        drop(tx);
        out
    })
}

/// Neither the node's own work nor the commands moved onto the `Network`
/// service dial the control socket. The socket is replaced by a listener that
/// counts connections; everything that used to dial it runs and must leave it
/// at zero. The positive control is a command still on the socket, which the
/// listener must see, so a spy that counted nothing cannot pass.
#[test]
fn the_node_and_the_moved_commands_never_dial_the_control_socket() {
    use kwaai_rpc::v1::{
        client_frame, server_frame, BlockCoverageRequest, DhtRecordsRequest, NetworkRequest,
        StorageDiscoveryRequest,
    };
    const ALPHA: &str = "12D3KooWQ8vrERR8bnPByEjjtqV6hTWehaf8TmK7qR1cUsyrPpfZ";

    let home = Home::sealed();
    let mut reaper = Reaper {
        home: &home,
        child: Some(spawn_run_node(&home)),
        pids: vec![],
        detached: false,
        reaped: None,
    };
    let pid = reaper.child.as_ref().unwrap().id();
    wait_until_running(&home, pid, 1);

    let sock = home.file("ctl.sock");
    std::fs::remove_file(&sock).expect("the node bound its control socket");
    let spy = SocketSpy::bind(&sock);

    // The moved commands, each answering as it does with the socket there.
    home.run(&["p2p", "info"])
        .ok()
        .stdout_has("Peer ID:  12D3KooW")
        .stdout_has("[direct] /ip4/127.0.0.1/tcp/");
    support::assert_golden(
        "p2p_peers_list_empty.txt",
        &home.run(&["p2p", "peers", "list"]).ok().stdout,
    );
    support::assert_golden(
        "p2p_peers_find_not_found.txt",
        &home
            .run(&["p2p", "peers", "find", ALPHA, "--timeout", "7"])
            .ok()
            .stdout,
    );
    let addr = format!("/ip4/127.0.0.1/tcp/1/p2p/{ALPHA}");
    home.run(&["p2p", "peers", "connect", "--addr", &addr])
        .ok()
        .stderr_has("connect_peer failed");
    let send = [
        "p2p",
        "peers",
        "send",
        "--peer",
        ALPHA,
        "--message",
        "hi",
        "--timeout",
        "2",
    ];
    home.run(&send).ok().stderr_has("call_unary_handler failed");
    let probe = [
        "p2p",
        "probe",
        "--peer",
        ALPHA,
        "--count",
        "1",
        "--timeout",
        "2",
    ];
    home.run(&probe).ok().stderr_has("could not reach the peer");
    home.run(&["node-health"])
        .ok()
        .stdout_has("p2p node        : ✅ running");
    // In scope too, though it only ever read the supervisor's status file.
    home.run(&["health-status"])
        .ok()
        .stdout_has("Health Monitoring Status");
    // The Trust service's commands ask the node over gRPC, never the socket.
    home.run(&["reputation", "list"])
        .ok()
        .stdout_has("No peer observations recorded yet.");
    home.run(&["reputation", "reset", ALPHA])
        .ok()
        .stdout_has("No reputation data for peer");

    // The node's own requests that used to dial it: each must answer.
    let ops = [
        client_frame::Body::BlockCoverage(BlockCoverageRequest {
            subscribe: false,
            ..Default::default()
        }),
        client_frame::Body::StorageDiscovery(StorageDiscoveryRequest {
            subscribe: false,
            skip_probes: true,
            ..Default::default()
        }),
        client_frame::Body::Network(NetworkRequest {
            subscribe: false,
            interval_secs: 0,
        }),
        client_frame::Body::DhtRecords(DhtRecordsRequest::default()),
    ];
    for op in ops {
        let what = format!("{op:?}");
        let frames = session_op(&home, op);
        assert!(
            matches!(frames.last(), Some(server_frame::Body::Done(_))),
            "{what} did not complete: {frames:?}"
        );
    }

    assert_eq!(
        spy.hits(),
        0,
        "something dialled the control socket; the node log:\n{}",
        home.read("logs/kwaainet.log")
    );

    // Positive control: a command still on the control socket is seen. It
    // fails, since the spy drops the connection; only the dial matters.
    home.run(&["vpk", "discover"]);
    assert!(
        wait_for(Duration::from_secs(5), || spy.hits() > 0),
        "the spy saw no connection from a command that dials the socket"
    );

    home.run(&["stop"]).ok();
    let mut child = reaper.child.take().unwrap();
    assert!(wait_for(SHUTDOWN, || child
        .try_wait()
        .ok()
        .flatten()
        .is_some()));
    reaper.reaped = Some(pid);
}
