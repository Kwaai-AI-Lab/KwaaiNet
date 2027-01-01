//! The node's workers through the real binary, from sealed homes only:
//! `config set contribute.storage` starting and stopping `storage serve` on
//! a running node, a worker whose port is taken failing and being retried
//! while the node stays up, and a killed node taking its workers with it.
//!
//! Unix only, as `cli_daemon.rs`: Windows needs a TCP control socket.
#![cfg(all(unix, feature = "storage"))]

mod support;

use std::process::Child;
use std::time::Duration;

use support::{wait_for, Home};

const STARTUP: Duration = Duration::from_secs(60);
const SHUTDOWN: Duration = Duration::from_secs(20);
const WORKER: &str = "storage serve";
const RUNNING: &str = "KwaaiNet node running";
const RUN_FILES: [&str; 3] = ["run/kwaainet.grpc", "run/kwaai.sock", "ctl.sock"];
/// What the node logs when `stop` reaches it through `Daemon.Shutdown`; the
/// signal fallback prints the same "stopped" line, so only this tells them apart.
const SHUTDOWN_LOGGED: &str = "Shutdown requested over the Daemon service";

/// As the product decides it: an unreaped zombie is not alive.
fn alive(pid: u32) -> bool {
    let mut sys = sysinfo::System::new();
    let pid = sysinfo::Pid::from_u32(pid);
    sys.refresh_process(pid);
    sys.process(pid)
        .is_some_and(|p| p.status() != sysinfo::ProcessStatus::Zombie)
}

fn sigkill(pid: u32) {
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
}

/// SIGKILLs the node and every worker the test saw, even when it panicked.
struct Reaper {
    node: Option<Child>,
    workers: Vec<u32>,
}

impl Drop for Reaper {
    fn drop(&mut self) {
        if let Some(mut c) = self.node.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for &pid in &self.workers {
            if alive(pid) {
                sigkill(pid);
            }
        }
    }
}

/// A port nothing listens on right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A sealed home with storage initialised on `port` and `contribute.storage`
/// still off, and a node running from it without `--no-contribute`.
fn node_with_storage(home: &Home, port: u16) -> Reaper {
    home.assert_sealed();
    let port = port.to_string();
    let data = home.file("store");
    home.run(&[
        "storage",
        "init",
        "--capacity-gb",
        "1",
        "--port",
        &port,
        "--data-dir",
        data.to_str().unwrap(),
    ])
    .ok();
    home.assert_sealed();
    assert!(
        home.read("config.yaml")
            .contains(&format!("vpk_local_port: {port}")),
        "storage init recorded its port:\n{}",
        home.read("config.yaml")
    );

    std::fs::create_dir_all(home.file("logs")).unwrap();
    let log = std::fs::File::create(home.file("logs/kwaainet.log")).unwrap();
    // Its own process group, so a group signal never reaches the test harness.
    use std::os::unix::process::CommandExt;
    let child = home
        .cmd(&["run-node"])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .process_group(0)
        .spawn()
        .expect("spawn run-node");
    let pid = child.id();
    let up = wait_for(STARTUP, || {
        home.recorded_pid() == Some(pid)
            && RUN_FILES.iter().all(|f| home.file(f).exists())
            && home.read("logs/kwaainet.log").contains(RUNNING)
    });
    assert!(
        up,
        "node {pid} never came up; log:\n{}",
        home.read("logs/kwaainet.log")
    );
    Reaper {
        node: Some(child),
        workers: vec![],
    }
}

/// The worker's entry in `status --json`.
fn worker(home: &Home) -> serde_json::Value {
    let json = home.run(&["status", "--json"]).ok().json();
    json["workers"]
        .as_array()
        .unwrap_or_else(|| panic!("status lists no workers: {json}"))
        .iter()
        .find(|w| w["name"] == WORKER)
        .cloned()
        .unwrap_or_else(|| panic!("status lacks {WORKER}: {json}"))
}

/// Poll `status --json` until the worker matches `ok`, and return its entry.
fn wait_worker(
    home: &Home,
    what: &str,
    ok: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let mut last = serde_json::Value::Null;
    let seen = wait_for(STARTUP, || {
        last = worker(home);
        ok(&last)
    });
    assert!(
        seen,
        "{WORKER} never became {what}: {last}\n--- {WORKER} log ---\n{}\n--- node log ---\n{}",
        home.read("logs/storage_serve.log"),
        home.read("logs/kwaainet.log")
    );
    last
}

fn node_pid(reaper: &Reaper) -> u32 {
    reaper.node.as_ref().unwrap().id()
}

/// `kwaainet stop`, asserting the node went and was asked over the `Daemon`
/// service rather than signalled.
fn stop_over_the_daemon_service(home: &Home, reaper: &mut Reaper) {
    home.run(&["stop"])
        .ok()
        .stdout_has("KwaaiNet daemon stopped");
    let mut child = reaper.node.take().unwrap();
    assert!(
        wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some()),
        "the node outlived stop; log:\n{}",
        home.read("logs/kwaainet.log")
    );
    assert!(
        home.read("logs/kwaainet.log").contains(SHUTDOWN_LOGGED),
        "stop did not go through Daemon.Shutdown; log:\n{}",
        home.read("logs/kwaainet.log")
    );
}

#[test]
fn contribute_storage_on_and_off_starts_and_stops_the_worker_without_a_restart() {
    let home = Home::sealed();
    let port = free_port();
    let mut reaper = node_with_storage(&home, port);
    let node = node_pid(&reaper);

    let w = worker(&home);
    assert_eq!(w["state"], "off", "{w}");

    // On: the running node starts it, and says so.
    home.run(&["config", "set", "contribute.storage", "true"])
        .ok()
        .stdout_has("The running node applied: contribute.storage")
        .stdout_has(&format!("{WORKER}: started"));
    let w = wait_worker(&home, "running", |w| w["state"] == "running");
    let pid = w["pid"].as_u64().expect("a running worker has a PID") as u32;
    reaper.workers.push(pid);
    assert!(alive(pid));
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
        "the storage API answers on its port"
    );
    home.run(&["status"])
        .ok()
        .stdout_has(&format!("{WORKER}:"))
        .stdout_has("running");

    // Off: the running node stops it.
    home.run(&["config", "set", "contribute.storage", "false"])
        .ok()
        .stdout_has(&format!("{WORKER}: stopped"));
    assert!(
        wait_for(SHUTDOWN, || !alive(pid)),
        "{WORKER} outlived being turned off"
    );
    let w = wait_worker(&home, "off", |w| w["state"] == "off");
    assert!(
        w["reason"]
            .as_str()
            .is_some_and(|r| r.contains("contribute.storage")),
        "{w}"
    );

    // Never a restart: the same node throughout.
    assert!(alive(node));
    assert_eq!(home.recorded_pid(), Some(node));
    assert!(
        !home.read("config.yaml").contains("no_contribute"),
        "flags stay out of config"
    );

    stop_over_the_daemon_service(&home, &mut reaper);
}

#[test]
fn a_worker_whose_port_is_taken_is_retried_and_the_node_stays_up() {
    let home = Home::sealed();
    let port = free_port();
    let mut reaper = node_with_storage(&home, port);
    let node = node_pid(&reaper);

    let squatter = std::net::TcpListener::bind(("127.0.0.1", port)).expect("hold the port");
    home.run(&["config", "set", "contribute.storage", "true"])
        .ok()
        .stdout_has(&format!("{WORKER}: started"));

    // Failing, with the worker's own reason, and a retry scheduled.
    let w = wait_worker(&home, "failing", |w| w["state"] == "failing");
    assert_eq!(w["failure"], "exited", "{w}");
    let reason = w["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("already in use"),
        "the reason says the port is taken: {w}"
    );
    // Retried, not given up on: the count goes up.
    let w = wait_worker(&home, "failing twice", |w| {
        w["state"] == "failing" && w["failures"].as_u64().is_some_and(|n| n >= 2)
    });
    assert!(w["retry_in_secs"].is_u64(), "{w}");
    home.run(&["status"])
        .ok()
        .stdout_has("failing")
        .stdout_has("already in use");

    // The node is up throughout, and answers.
    assert!(alive(node));
    assert_eq!(home.run(&["status", "--json"]).ok().json()["running"], true);

    // Free the port: a later retry gets it.
    drop(squatter);
    let w = wait_worker(&home, "running", |w| w["state"] == "running");
    reaper.workers.push(w["pid"].as_u64().unwrap() as u32);
    assert_eq!(home.recorded_pid(), Some(node), "the same node throughout");

    stop_over_the_daemon_service(&home, &mut reaper);
}

#[test]
fn a_killed_node_ends_its_workers_and_a_second_start_is_refused_while_it_runs() {
    let home = Home::sealed();
    let port = free_port();
    let mut reaper = node_with_storage(&home, port);
    let node = node_pid(&reaper);

    home.run(&["config", "set", "contribute.storage", "true"])
        .ok();
    let w = wait_worker(&home, "running", |w| w["state"] == "running");
    let pid = w["pid"].as_u64().unwrap() as u32;
    reaper.workers.push(pid);

    // A second node on the same home is refused while this one runs, by
    // either way of starting one.
    home.assert_sealed();
    home.run(&["run-node"])
        .fails()
        .stderr_has("another KwaaiNet node is running");
    // `--model` skips start's read of the network map.
    home.run(&[
        "start",
        "--daemon",
        "--model",
        "kwaai-test/no-such-model",
        "--grpc-port",
        "0",
    ])
    .code(1)
    .stdout_has("already running");
    assert_eq!(
        home.recorded_pid(),
        Some(node),
        "the refusals left the PID file alone"
    );
    assert!(alive(pid), "the refusals left the worker alone");

    // SIGKILL: no clean-up runs in the node, and the worker still goes.
    sigkill(node);
    let mut child = reaper.node.take().unwrap();
    let _ = child.wait();
    assert!(
        wait_for(SHUTDOWN, || !alive(pid)),
        "{WORKER} (PID {pid}) outlived its killed node"
    );
}

/// With the PID file gone there is nothing to signal, but the node still
/// holds the home and answers: `stop` asks it to stop, and never mistakes its
/// own supervised worker for an orphan.
#[test]
fn stop_without_a_pid_file_asks_the_node_and_leaves_its_workers_to_it() {
    let home = Home::sealed();
    let port = free_port();
    let mut reaper = node_with_storage(&home, port);

    home.run(&["config", "set", "contribute.storage", "true"])
        .ok();
    let w = wait_worker(&home, "running", |w| w["state"] == "running");
    let pid = w["pid"].as_u64().unwrap() as u32;
    reaper.workers.push(pid);

    std::fs::remove_file(home.pid_file()).expect("remove run/kwaainet.pid");
    let out = home.run(&["stop"]);
    assert!(
        !out.stdout.contains("Orphaned"),
        "stop called the node's own worker an orphan:\n{}",
        out.stdout
    );
    let _ = out.ok().stdout_has("KwaaiNet daemon stopped");
    let mut child = reaper.node.take().unwrap();
    assert!(
        wait_for(SHUTDOWN, || child.try_wait().ok().flatten().is_some()),
        "the node outlived stop; log:\n{}",
        home.read("logs/kwaainet.log")
    );
    assert!(home.read("logs/kwaainet.log").contains(SHUTDOWN_LOGGED));
    assert!(
        wait_for(SHUTDOWN, || !alive(pid)),
        "{WORKER} outlived its node"
    );
}
