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

    // Config edits wait for the node to stop.
    let before = home.read("config.yaml");
    home.run(&["config", "set", "public_name", "bob"])
        .code(1)
        .stderr_has("kwaainet is running — stop it first");
    assert_eq!(home.read("config.yaml"), before);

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
