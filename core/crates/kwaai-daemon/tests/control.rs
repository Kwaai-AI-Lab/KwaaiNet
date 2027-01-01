//! A reload, and the workers it starts and stops, through [`Control`] and the
//! `Daemon` service, with real worker processes.
//!
//! The workers are this test binary itself, run with `--exact <helper>
//! --ignored`: `worker_child` serves until its lifeline (stdin) closes, the
//! way `storage serve` does, and `failing_child` says why it cannot start and
//! exits 1, the way `storage serve` does when its port is taken. Both do
//! nothing unless the supervisor started them.
//!
//! The integration tests live in their own binary, away from the unit test
//! that raises SIGTERM in its own process.
//!
//! Logs go to kwaai-config's per-process test sandbox, never `~/.kwaainet`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kwaai_config::store::ConfigStore;
use kwaai_config::KwaaiNetConfig;
use kwaai_daemon::control::{ReloadFailure, WorkerState};
use kwaai_daemon::supervisor::{
    Decision, FailureKind, Worker, WorkerAction, Workers, SUPERVISOR_PID_ENV,
};
use kwaai_daemon::{Control, DaemonApi};

/// What `failing_child` prints last before it exits.
const FAILING_REASON: &str = "Storage API port 1 is already in use; free it or set vpk_local_port";

/// A worker process: serves until the supervisor closes its stdin.
#[test]
#[ignore = "a worker process for the tests below, started by the supervisor"]
fn worker_child() {
    if std::env::var_os(SUPERVISOR_PID_ENV).is_none() {
        return;
    }
    use std::io::Read;
    let mut buf = [0u8; 64];
    while std::io::stdin().read(&mut buf).is_ok_and(|n| n > 0) {}
}

/// A worker process that cannot start.
#[test]
#[ignore = "a worker process for the tests below, started by the supervisor"]
fn failing_child() {
    if std::env::var_os(SUPERVISOR_PID_ENV).is_none() {
        return;
    }
    eprintln!("Error: {FAILING_REASON}");
    std::process::exit(1);
}

fn helper_args(test: &str) -> Vec<String> {
    [
        "--exact",
        test,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// One worker, turned on by `contribute.storage` and restarted by a change
/// under `storage`, as start-up lists `storage serve`.
struct OneWorker {
    name: &'static str,
    child: &'static str,
    log: &'static str,
}

impl OneWorker {
    fn serving(name: &'static str, log: &'static str) -> Self {
        Self {
            name,
            child: "worker_child",
            log,
        }
    }
}

impl Workers for OneWorker {
    fn workers(&self) -> Vec<Worker> {
        let mut w = Worker::new(self.name, helper_args(self.child), self.log, |cfg| {
            if cfg.contribute.storage {
                Decision::Start
            } else {
                Decision::Skip("contribute.storage is off".into())
            }
        });
        w.settings = vec!["storage"];
        // Ready once it is up, as `storage serve` is once its port answers:
        // one that exits first never was.
        if self.child == "failing_child" {
            w.ready = Box::new(|| false);
        }
        vec![w]
    }
}

const BASE: &str = "\
public_name: alice
contribute:
  storage: false
  shards: false
  auto_update: false
";

struct Node {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    control: Arc<Control>,
}

impl Node {
    /// A node started from `BASE`, as start-up builds one.
    fn start(workers: &dyn Workers) -> Self {
        Self::start_with(workers, |_| {})
    }

    /// With `flags` applied over the file for this run, as `--no-contribute` is.
    fn start_with(
        workers: &dyn Workers,
        flags: impl Fn(&mut KwaaiNetConfig) + Send + Sync + 'static,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, BASE).unwrap();
        let file = kwaai_config::ops::check_text("config.yaml", BASE)
            .1
            .expect("BASE is a valid config");
        let mut running = file.clone();
        flags(&mut running);
        let store = ConfigStore::new(running, file, path.clone()).with_overlay(flags);
        let control = Arc::new(Control::new(Arc::new(store), workers));
        control.start_workers();
        Self {
            _dir: dir,
            path,
            control,
        }
    }

    /// Replace `config.yaml`, as `config set` does, before asking for a reload.
    fn write(&self, text: &str) {
        std::fs::write(&self.path, text).unwrap();
    }

    fn worker(&self) -> WorkerState {
        self.control.status().workers[0].state.clone()
    }

    async fn wait_for(&self, what: &str, timeout: Duration, ok: impl Fn(&WorkerState) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            let state = self.worker();
            if ok(&state) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the worker never became {what}; it is {state:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn running_pid(&self) -> u32 {
        self.wait_for("running", Duration::from_secs(20), |s| {
            matches!(s, WorkerState::Running { .. })
        })
        .await;
        match self.worker() {
            WorkerState::Running { pid } => pid,
            other => unreachable!("{other:?}"),
        }
    }
}

/// As the product decides it: an unreaped zombie is not alive.
fn alive(pid: u32) -> bool {
    let mut sys = sysinfo::System::new();
    let pid = sysinfo::Pid::from_u32(pid);
    sys.refresh_process(pid);
    sys.process(pid)
        .is_some_and(|p| p.status() != sysinfo::ProcessStatus::Zombie)
}

async fn gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    !alive(pid)
}

fn with_storage(storage_on: bool, data_dir: &str) -> String {
    format!(
        "public_name: alice\ncontribute:\n  storage: {storage_on}\n  shards: false\n  auto_update: false\n\
         storage:\n  data_dir: {data_dir}\n  capacity_gb: 1.0\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_names_what_it_applied_and_what_waits_for_a_restart() {
    let node = Node::start(&OneWorker::serving("worker", "reload-names.log"));

    // A key the running node only reads at start-up.
    node.write(&BASE.replace("alice", "bob"));
    let r = node.control.reload().expect("a valid file reloads");
    assert_eq!(r.changed, ["public_name"]);
    assert_eq!(r.restart_required, ["public_name"]);
    assert_eq!(r.restart_pending, ["public_name"]);
    assert!(r.workers.is_empty(), "{r:?}");
    assert_eq!(node.control.status().restart_pending, ["public_name"]);

    // A live key: applied, and nothing waits for a restart because of it.
    node.write(
        &BASE
            .replace("alice", "bob")
            .replace("shards: false", "shards: true"),
    );
    let r = node.control.reload().unwrap();
    assert_eq!(r.changed, ["contribute.shards"]);
    assert!(r.restart_required.is_empty(), "{r:?}");
    assert_eq!(
        r.restart_pending,
        ["public_name"],
        "an earlier restart key is still pending"
    );

    // Reloading the same file again changes nothing.
    let r = node.control.reload().unwrap();
    assert!(
        r.changed.is_empty() && r.restart_required.is_empty(),
        "{r:?}"
    );

    node.control.stop_workers().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_of_a_broken_file_says_why_and_keeps_the_running_config() {
    let node = Node::start(&OneWorker::serving("worker", "reload-broken.log"));
    node.write("contribute: [storage\n");
    match node.control.reload() {
        Err(ReloadFailure::Invalid { path, problems }) => {
            assert_eq!(path, node.path.display().to_string());
            assert!(!problems.is_empty(), "an invalid file names its problem");
        }
        other => panic!("a broken file must be refused as invalid: {other:?}"),
    }
    // The node still runs what it had: the worker stays off, and a later
    // good file reloads against the config the node really has.
    assert!(matches!(node.worker(), WorkerState::Off { .. }));
    node.write(&BASE.replace("alice", "carol"));
    assert_eq!(node.control.reload().unwrap().changed, ["public_name"]);
    node.control.stop_workers().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn contribute_storage_on_and_off_starts_and_stops_the_worker() {
    let node = Node::start(&OneWorker::serving("storage serve", "toggle.log"));
    assert!(
        matches!(node.worker(), WorkerState::Off { ref reason } if reason.contains("contribute.storage")),
        "{:?}",
        node.worker()
    );

    // On: the reload starts it, and says so.
    let data = node.path.with_file_name("store-a");
    node.write(&with_storage(true, &data.display().to_string()));
    let r = node.control.reload().unwrap();
    assert!(r.changed.iter().any(|k| k == "contribute.storage"), "{r:?}");
    assert!(
        r.restart_required.is_empty(),
        "turning storage on needs no restart: {r:?}"
    );
    assert_eq!(r.workers.len(), 1, "{r:?}");
    assert_eq!(r.workers[0].name, "storage serve");
    assert_eq!(r.workers[0].action, WorkerAction::Started);
    let first = node.running_pid().await;
    assert!(alive(first));

    // A change to a setting it reads restarts it under a new PID.
    let other = node.path.with_file_name("store-b");
    node.write(&with_storage(true, &other.display().to_string()));
    let r = node.control.reload().unwrap();
    assert_eq!(r.changed, ["storage.data_dir"]);
    assert_eq!(r.workers[0].action, WorkerAction::Restarted);
    assert!(
        gone(first, Duration::from_secs(20)).await,
        "the old copy outlived the restart"
    );
    let second = node.running_pid().await;
    assert_ne!(first, second);

    // Off: the reload stops it, and the process goes.
    node.write(&with_storage(false, &other.display().to_string()));
    let r = node.control.reload().unwrap();
    assert_eq!(r.changed, ["contribute.storage"]);
    assert_eq!(r.workers[0].action, WorkerAction::Stopped);
    assert!(
        gone(second, Duration::from_secs(20)).await,
        "the worker outlived being turned off"
    );
    assert!(
        matches!(node.worker(), WorkerState::Off { ref reason } if reason.contains("contribute.storage")),
        "{:?}",
        node.worker()
    );

    node.control.stop_workers().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_flag_keeps_the_worker_off_however_often_config_is_reloaded() {
    // `--no-contribute`: this run's flag wins over the file.
    let node = Node::start_with(&OneWorker::serving("storage serve", "flag.log"), |cfg| {
        cfg.contribute.storage = false
    });
    node.write(&with_storage(true, "/nonexistent/kwaai-test"));
    let r = node.control.reload().unwrap();
    assert!(r.changed.iter().any(|k| k == "contribute.storage"), "{r:?}");
    assert!(r.workers.is_empty(), "the flag keeps it off: {r:?}");
    assert!(matches!(node.worker(), WorkerState::Off { .. }));
    node.control.stop_workers().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_cannot_start_is_retried_with_a_delay_and_says_why() {
    let node = Node::start(&OneWorker {
        name: "storage serve",
        child: "failing_child",
        log: "failing.log",
    });
    node.write(&with_storage(true, "/nonexistent/kwaai-test"));
    let r = node.control.reload().unwrap();
    assert_eq!(r.workers[0].action, WorkerAction::Started);

    // The first failure: its reason is the last line it wrote, and a retry
    // is scheduled.
    node.wait_for(
        "failing",
        Duration::from_secs(20),
        |s| matches!(s, WorkerState::Failing { retry_in, .. } if !retry_in.is_zero()),
    )
    .await;
    let WorkerState::Failing {
        failure, failures, ..
    } = node.worker()
    else {
        unreachable!()
    };
    assert_eq!(failure.kind, FailureKind::Exited);
    assert!(
        failure.detail.contains(FAILING_REASON),
        "the reason is what the worker said: {failure:?}"
    );
    assert!(failure.detail.contains("exit status: 1"), "{failure:?}");
    assert!(failures >= 1);

    let WorkerState::Failing {
        retry_in: first_delay,
        ..
    } = node.worker()
    else {
        unreachable!()
    };

    // It is tried again, and fails again, after a delay that grows.
    node.wait_for("failing twice", Duration::from_secs(20), |s| {
        matches!(s, WorkerState::Failing { failures, retry_in, .. } if *failures >= 2 && !retry_in.is_zero())
    })
    .await;
    let WorkerState::Failing {
        failures, retry_in, ..
    } = node.worker()
    else {
        unreachable!()
    };
    assert_eq!(failures, 2, "counted in a row");
    assert!(
        retry_in > first_delay,
        "the second retry waits longer than the first: {retry_in:?} after {first_delay:?}"
    );

    // The node is still answering, and still lists it as failing, not gone.
    let status = node.control.status();
    assert_eq!(status.process.pid, std::process::id());
    assert_eq!(status.workers[0].name, "storage serve");

    // Turning it off ends the retries.
    node.write(&with_storage(false, "/nonexistent/kwaai-test"));
    let r = node.control.reload().unwrap();
    assert_eq!(r.workers[0].action, WorkerAction::Stopped);
    assert!(matches!(node.worker(), WorkerState::Off { .. }));
    node.control.stop_workers().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_node_ends_its_workers() {
    let node = Node::start(&OneWorker::serving("storage serve", "stop.log"));
    node.write(&with_storage(true, "/nonexistent/kwaai-test"));
    node.control.reload().unwrap();
    let pid = node.running_pid().await;
    node.control.stop_workers().await;
    assert!(
        gone(pid, Duration::from_secs(20)).await,
        "the worker outlived the node's stop"
    );
}

/// The reload result, and a refused reload's reason, over the `Daemon`
/// service: what `config set` on a running node prints from.
#[tokio::test(flavor = "multi_thread")]
async fn reload_config_over_grpc_returns_the_keys_or_a_typed_refusal() {
    use kwaai_daemon::grpc::{self, pb, DaemonClient};

    let node = Node::start(&OneWorker::serving("storage serve", "grpc.log"));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tonic::transport::server::TcpIncoming::from_listener(listener, true, None)
        .expect("incoming");
    let api: Arc<dyn DaemonApi> = node.control.clone();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(grpc::service(api))
            .serve_with_incoming(incoming),
    );
    let mut client = DaemonClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    node.write(
        &BASE
            .replace("alice", "bob")
            .replace("shards: false", "shards: true"),
    );
    let reply = client
        .reload_config(pb::ReloadConfigRequest {})
        .await
        .expect("a valid file reloads")
        .into_inner();
    let mut changed = reply.changed.clone();
    changed.sort();
    assert_eq!(changed, ["contribute.shards", "public_name"]);
    assert_eq!(reply.restart_required, ["public_name"]);
    assert_eq!(reply.restart_pending, ["public_name"]);

    let status = client
        .status(pb::StatusRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.restart_pending, ["public_name"]);
    assert_eq!(status.workers.len(), 1);
    assert_eq!(status.workers[0].name, "storage serve");
    assert_eq!(status.workers[0].state(), pb::WorkerState::Off);
    assert!(status.workers[0].reason.contains("contribute.storage"));

    node.write("contribute: [storage\n");
    let refused = client
        .reload_config(pb::ReloadConfigRequest {})
        .await
        .expect_err("a broken file is refused");
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    match grpc::reload_failure(&refused) {
        Some(ReloadFailure::Invalid { path, problems }) => {
            assert_eq!(path, node.path.display().to_string());
            assert!(!problems.is_empty());
        }
        other => panic!("the refusal must decode as invalid: {other:?}"),
    }

    server.abort();
    node.control.stop_workers().await;
}

/// A worker that registers with the node is not spawned until the node says
/// it is ready, and one turned on after that does not wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_needs_the_node_waits_until_it_is_ready() {
    struct NeedsNode;
    impl Workers for NeedsNode {
        fn workers(&self) -> Vec<Worker> {
            let mut w = OneWorker::serving("worker", "needs-node.log").workers();
            w[0].needs_node = true;
            w
        }
    }
    let node = Node::start(&NeedsNode);
    let on = BASE.replace("storage: false", "storage: true");
    node.write(&on);
    node.control.reload().unwrap();
    // Long enough that a worker which did not wait would be up.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(node.worker(), WorkerState::Starting { pid: None });

    node.control.node_ready();
    let first = node.running_pid().await;

    node.write(BASE);
    node.control.reload().unwrap();
    node.write(&on);
    node.control.reload().unwrap();
    node.wait_for(
        "running again",
        Duration::from_secs(20),
        |s| matches!(s, WorkerState::Running { pid } if *pid != first),
    )
    .await;
    node.control.stop_workers().await;
}

/// Like `OneWorker::serving`, needing the node, and never ready: whatever
/// state it reaches is the supervisor's doing, not a readiness probe's.
struct WaitsForNode {
    log: &'static str,
}

impl Workers for WaitsForNode {
    fn workers(&self) -> Vec<Worker> {
        let mut w = OneWorker::serving("worker", self.log).workers();
        w[0].needs_node = true;
        w[0].ready = Box::new(|| false);
        w
    }
}

/// `Node::start` with a short wait for the node.
fn start_waiting(log: &'static str, wait: Duration) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, BASE).unwrap();
    let file = kwaai_config::ops::check_text("config.yaml", BASE)
        .1
        .expect("BASE is a valid config");
    let store = ConfigStore::new(file.clone(), file, path.clone());
    let control =
        Arc::new(Control::new(Arc::new(store), &WaitsForNode { log }).with_node_wait(wait));
    control.start_workers();
    Node {
        _dir: dir,
        path,
        control,
    }
}

/// A node that never says it is ready: the worker waiting for it is reported
/// as failing, with the wait as its reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_whose_node_never_becomes_ready_is_failing_and_says_why() {
    let node = start_waiting("never-ready.log", Duration::from_millis(300));
    node.write(&BASE.replace("storage: false", "storage: true"));
    node.control.reload().unwrap();
    node.wait_for("failing", Duration::from_secs(20), |s| {
        matches!(s, WorkerState::Failing { .. })
    })
    .await;
    let WorkerState::Failing {
        failure, failures, ..
    } = node.worker()
    else {
        unreachable!()
    };
    assert_eq!(failure.kind, FailureKind::Spawn);
    assert!(
        failure.detail.contains("the node was not ready after"),
        "the reason names the wait: {failure:?}"
    );
    assert_eq!(failures, 1);
    // It is spawned anyway, and still says why it is failing.
    node.wait_for("spawned", Duration::from_secs(20), |s| {
        matches!(s, WorkerState::Failing { pid: Some(_), .. })
    })
    .await;
    let WorkerState::Failing { failure, .. } = node.worker() else {
        unreachable!()
    };
    assert!(failure.detail.contains("the node was not ready after"));
    node.control.stop_workers().await;
}

/// A stop while a worker waits for the node does not wait out the wait.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_while_a_worker_waits_for_the_node_returns_promptly() {
    let node = start_waiting("stop-waiting.log", Duration::from_secs(600));
    node.write(&BASE.replace("storage: false", "storage: true"));
    node.control.reload().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(node.worker(), WorkerState::Starting { pid: None });
    let t = Instant::now();
    node.control.stop_workers().await;
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "the stop waited {:?}",
        t.elapsed()
    );
}

/// A reload that turns a waiting worker off ends its wait: nothing is
/// spawned, or reported, once the wait would have run out.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_to_off_while_a_worker_waits_for_the_node_leaves_nothing_behind() {
    let log = "reload-off-waiting.log";
    let log_path = kwaai_config::log_dir().join(log);
    let _ = std::fs::remove_file(&log_path);
    let node = start_waiting(log, Duration::from_millis(300));
    node.write(&BASE.replace("storage: false", "storage: true"));
    node.control.reload().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    node.write(BASE);
    let r = node.control.reload().unwrap();
    assert_eq!(r.workers[0].action, WorkerAction::Stopped);
    // Well past the wait: a task still waiting would now spawn, which
    // creates the log, and report itself failing.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        matches!(node.worker(), WorkerState::Off { .. }),
        "{:?}",
        node.worker()
    );
    assert!(
        !log_path.exists(),
        "the stopped worker was spawned: {}",
        log_path.display()
    );
    let t = Instant::now();
    node.control.stop_workers().await;
    assert!(t.elapsed() < Duration::from_secs(5));
}
