//! `run-node` owns its workers: `shard serve`, `storage serve`, and any
//! other long-running process start-up lists.
//!
//! The workers used to be spawned detached by the short-lived `kwaainet
//! start` process and tracked by PID file only: nothing waited on them, a
//! crashed shard stayed crashed, and a killed daemon left them serving into a
//! socket that no longer existed. Here the node is their parent. Start-up
//! hands it a list ([`Workers`]); each entry says how to decide whether the
//! worker should run under a config, how to start it, and how to know it is
//! ready. The supervisor decides at start-up and again on every reload
//! ([`Supervisor::reconcile`]), spawns what should run, restarts it with a
//! growing delay when it exits or cannot start, and stops it when config
//! turns it off or the node shuts down. A worker that keeps failing never
//! stops the node; [`Supervisor::status`] says why it is failing.
//!
//! A worker's stdin is a lifeline pipe held by the daemon; it exits on EOF
//! ([`stop_requested`]), so a SIGKILLed daemon leaves no orphans either. Same
//! mechanism on every platform; no PID probes, no process groups, no job
//! objects.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use kwaai_config::{log_dir, KwaaiNetConfig};

/// Set on every child: marks its stdin as the lifeline pipe (see
/// [`parent_gone`]). The value is the daemon's PID, for the logs.
pub const SUPERVISOR_PID_ENV: &str = "KWAAINET_SUPERVISOR_PID";

const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A child that lived this long before exiting gets a fresh backoff.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How long a worker waits for the node, by default, before it is reported
/// as failing and spawned anyway ([`Supervisor::with_node_wait`]).
pub const READY_WAIT: Duration = Duration::from_secs(60);
const TERM_GRACE: Duration = Duration::from_secs(5);
/// How often a started worker is asked whether it is ready yet.
const READY_POLL: Duration = Duration::from_secs(1);
/// How much of a worker's log is read for the line that says why it exited.
const LOG_TAIL: u64 = 8 * 1024;

/// Whether a worker should run under a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Start,
    /// Not under this config, and why not, in words an operator can act on.
    Skip(String),
}

/// How an entry decides whether its worker should run. It is given the
/// node's running config, with this run's start flags applied.
pub type Decide = Box<dyn Fn(&KwaaiNetConfig) -> Decision + Send + Sync>;

/// How an entry knows its worker is ready: called about once a second, off
/// the async runtime, until it says yes.
pub type Ready = Box<dyn Fn() -> bool + Send + Sync>;

/// One worker the node can run: an entry in the list start-up supplies.
pub struct Worker {
    /// What logs and `kwaainet status` call it, e.g. `"storage serve"`.
    pub name: &'static str,
    /// The arguments to this same binary that run it.
    pub args: Vec<String>,
    /// Its log file, under the log directory.
    pub log: &'static str,
    /// Whether it should run under a config.
    pub decide: Decide,
    /// Whether it is ready. Until then it is reported as starting.
    pub ready: Ready,
    /// Whether it must not be spawned before the node is ready for it
    /// ([`Supervisor::node_ready`]).
    pub needs_node: bool,
    /// Keys, or whole sub-trees, the worker reads when it starts: a reload
    /// that changes one restarts it while it runs.
    pub settings: Vec<&'static str>,
    /// Stops an instance an older daemon left running, if there is one, and
    /// says whether there was. Run before the first start, and once when the
    /// worker is not to run.
    pub stop_orphan: Option<fn() -> bool>,
}

impl Worker {
    /// An entry with nothing to wait for, no settings of its own, and ready
    /// as soon as it is started.
    pub fn new(
        name: &'static str,
        args: Vec<String>,
        log: &'static str,
        decide: impl Fn(&KwaaiNetConfig) -> Decision + Send + Sync + 'static,
    ) -> Self {
        Self {
            name,
            args,
            log,
            decide: Box::new(decide),
            ready: Box::new(|| true),
            needs_node: false,
            settings: Vec::new(),
            stop_orphan: None,
        }
    }
}

/// The workers a node can run. Start-up implements it, so the decisions
/// about shard, storage and the rest stay there; a new worker is one more
/// entry.
pub trait Workers {
    fn workers(&self) -> Vec<Worker>;
}

/// What kind of failure a failing worker last had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The process could not be created.
    Spawn,
    /// The process exited.
    Exited,
}

/// Why a worker is failing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    /// For [`FailureKind::Exited`], its exit status and the last line it
    /// logged; for [`FailureKind::Spawn`], the error.
    pub detail: String,
}

/// Where one worker is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerState {
    /// Not running, and why.
    Off { reason: String },
    /// Started, or waiting for what it needs before it starts, and not ready.
    Starting { pid: Option<u32> },
    /// Started and ready.
    Running { pid: u32 },
    /// It could not start or it exited, `failures` times in a row. It is
    /// retried at `retry_at`, or is being retried now (`pid`) when that is
    /// `None`.
    Failing {
        failure: Failure,
        failures: u32,
        pid: Option<u32>,
        retry_at: Option<Instant>,
    },
}

/// One worker's name and state, as [`Supervisor::status`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerStatus {
    pub name: &'static str,
    pub state: WorkerState,
}

/// What a [`Supervisor::reconcile`] did to a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerAction {
    Started,
    Stopped,
    Restarted,
}

/// One worker a [`Supervisor::reconcile`] started, stopped or restarted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerChange {
    pub name: &'static str,
    pub action: WorkerAction,
}

/// Runs the workers. Dropping it without [`Supervisor::shutdown`] stops them
/// too (a closed channel reads as a stop); nothing then waits for them to go.
pub struct Supervisor {
    slots: Mutex<Vec<Slot>>,
    node_ready: watch::Sender<bool>,
    /// How long a worker that needs the node waits for it.
    node_wait: Duration,
}

struct Slot {
    worker: Arc<Worker>,
    state: Arc<Mutex<WorkerState>>,
    /// The supervise task while the worker is meant to run.
    run: Option<Run>,
    /// Tasks told to stop that may not have finished: a new start waits for
    /// them, so two copies of a worker never hold its port at once.
    stopping: Vec<JoinHandle<()>>,
    /// Whether a not-to-run worker has been checked for an orphan yet.
    swept: bool,
}

struct Run {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Supervisor {
    /// A supervisor over `workers`, running none of them yet.
    pub fn new(workers: &dyn Workers) -> Self {
        let slots = workers
            .workers()
            .into_iter()
            .map(|w| Slot {
                worker: Arc::new(w),
                state: Arc::new(Mutex::new(WorkerState::Off {
                    reason: "the node is starting".into(),
                })),
                run: None,
                stopping: Vec::new(),
                swept: false,
            })
            .collect();
        Self {
            slots: Mutex::new(slots),
            node_ready: watch::channel(false).0,
            node_wait: READY_WAIT,
        }
    }

    /// Wait `wait`, not [`READY_WAIT`], for the node before a worker that
    /// needs it is reported as failing and spawned anyway.
    pub fn with_node_wait(mut self, wait: Duration) -> Self {
        self.node_wait = wait;
        self
    }

    /// The node can serve its workers now: those with [`Worker::needs_node`]
    /// may be spawned. The node says so; the supervisor never probes for it.
    pub fn node_ready(&self) {
        self.node_ready.send_replace(true);
    }

    /// Start what `cfg` turns on. Needs a tokio runtime.
    pub fn start(&self, cfg: &KwaaiNetConfig) -> Vec<WorkerChange> {
        self.reconcile(cfg, &[])
    }

    /// Decide every worker again under `cfg`: start what should run and does
    /// not, stop what runs and should not, and restart what runs if `changed`
    /// holds one of its settings. Returns what it did. Needs a tokio runtime.
    pub fn reconcile(&self, cfg: &KwaaiNetConfig, changed: &[String]) -> Vec<WorkerChange> {
        let mut out = Vec::new();
        let mut slots = lock(&self.slots);
        for slot in slots.iter_mut() {
            slot.stopping.retain(|t| !t.is_finished());
            let name = slot.worker.name;
            match ((slot.worker.decide)(cfg), slot.run.is_some()) {
                (Decision::Start, false) => {
                    slot.launch(self.node_ready.subscribe(), self.node_wait);
                    info!("{name}: starting");
                    out.push(WorkerChange {
                        name,
                        action: WorkerAction::Started,
                    });
                }
                (Decision::Start, true) if touches(&slot.worker.settings, changed) => {
                    slot.halt();
                    slot.launch(self.node_ready.subscribe(), self.node_wait);
                    info!("{name}: restarting, a setting it reads changed");
                    out.push(WorkerChange {
                        name,
                        action: WorkerAction::Restarted,
                    });
                }
                (Decision::Start, true) => {}
                (Decision::Skip(why), running) => {
                    if running {
                        slot.halt();
                        info!("{name}: stopping — {why}");
                        out.push(WorkerChange {
                            name,
                            action: WorkerAction::Stopped,
                        });
                    } else if !slot.swept {
                        info!("{name}: {why}");
                        // Not ours to run, but an older daemon's may still be up.
                        if let Some(stop_orphan) = slot.worker.stop_orphan {
                            tokio::spawn(sweep_orphan(name, stop_orphan));
                        }
                    }
                    slot.swept = true;
                    *lock(&slot.state) = WorkerState::Off { reason: why };
                }
            }
        }
        out
    }

    /// Every worker's state, in the order start-up listed them.
    pub fn status(&self) -> Vec<WorkerStatus> {
        lock(&self.slots)
            .iter()
            .map(|s| WorkerStatus {
                name: s.worker.name,
                state: lock(&s.state).clone(),
            })
            .collect()
    }

    /// Terminate every worker (lifeline, SIGTERM, then kill after a grace
    /// period) and wait for them to go.
    pub async fn shutdown(&self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut slots = lock(&self.slots);
            slots
                .iter_mut()
                .flat_map(|slot| {
                    slot.halt();
                    std::mem::take(&mut slot.stopping)
                })
                .collect()
        };
        for t in tasks {
            if tokio::time::timeout(TERM_GRACE * 3, t).await.is_err() {
                warn!("a worker supervisor did not finish in time");
            }
        }
    }
}

impl Slot {
    fn launch(&mut self, node_ready: watch::Receiver<bool>, node_wait: Duration) {
        let (stop, rx) = watch::channel(false);
        let before = std::mem::take(&mut self.stopping);
        *lock(&self.state) = WorkerState::Starting { pid: None };
        let task = tokio::spawn(supervise(
            self.worker.clone(),
            self.state.clone(),
            rx,
            node_ready,
            node_wait,
            before,
        ));
        self.run = Some(Run { stop, task });
        self.swept = true;
    }

    fn halt(&mut self) {
        if let Some(run) = self.run.take() {
            let _ = run.stop.send(true);
            self.stopping.push(run.task);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `changed` holds one of `settings`, or a key under one.
fn touches(settings: &[&str], changed: &[String]) -> bool {
    changed.iter().any(|k| {
        settings.iter().any(|s| {
            k == s
                || k.strip_prefix(s).is_some_and(|rest| rest.starts_with('.'))
                || s.strip_prefix(k.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    })
}

/// Workers an older binary left running. Before the supervisor existed,
/// `start` spawned them detached and nothing stopped them when the daemon
/// went — so the first start after an upgrade finds the previous shard still
/// holding its memory and the previous storage server still on its port.
/// Their PID files are the only handle on them. The stop sleeps through a
/// grace period of seconds, so it runs on the blocking pool.
async fn sweep_orphan(name: &'static str, stop_orphan: fn() -> bool) {
    if let Ok(true) = tokio::task::spawn_blocking(stop_orphan).await {
        warn!("stopped a {name} left by a previous daemon");
    }
}

async fn stopped(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// The stop flag, or this process's own SIGTERM / Ctrl-C. The flag is only
/// set once the node has shut down; a signal to the process group reaches the
/// children at once, and one exiting for that reason must not be restarted.
async fn stopping(mut rx: watch::Receiver<bool>) {
    tokio::select! {
        _ = stopped(&mut rx) => {}
        _ = stop_requested() => {}
    }
}

/// What a supervise task writes to its worker's state: nothing once it has
/// been told to stop, because by then the state is the next owner's — `Off`
/// from [`Supervisor::reconcile`], or a restarted copy's.
struct StateWriter {
    state: Arc<Mutex<WorkerState>>,
    stop: watch::Receiver<bool>,
}

impl StateWriter {
    fn set(&self, to: WorkerState) {
        let mut state = lock(&self.state);
        if !*self.stop.borrow() {
            *state = to;
        }
    }
}

async fn supervise(
    worker: Arc<Worker>,
    state: Arc<Mutex<WorkerState>>,
    stop: watch::Receiver<bool>,
    node_ready: watch::Receiver<bool>,
    node_wait: Duration,
    before: Vec<JoinHandle<()>>,
) {
    let state = StateWriter {
        state,
        stop: stop.clone(),
    };
    // One future for the whole task: a signal listener made afresh per
    // `select!` would miss a signal delivered between two of them.
    let stopping = stopping(stop);
    tokio::pin!(stopping);
    let name = worker.name;

    // The copy this one replaces must be gone first: it may hold the port.
    for t in before {
        tokio::select! {
            _ = t => {}
            _ = &mut stopping => return,
        }
    }
    if let Some(stop_orphan) = worker.stop_orphan {
        sweep_orphan(name, stop_orphan).await;
    }
    let mut backoff = BACKOFF_MIN;
    let mut failures = 0u32;
    let mut last: Option<Failure> = None;
    if worker.needs_node {
        let waited = tokio::select! {
            w = wait_for_node(node_ready, node_wait) => w,
            _ = &mut stopping => return,
        };
        match waited {
            NodeWait::Ready => {}
            // The supervisor, and with it the stop flag, is gone.
            NodeWait::Gone => return,
            NodeWait::TimedOut => {
                // Reported as a failure to start, with the reason, until the
                // worker is ready; spawned anyway, so a node that is slow
                // rather than broken still gets its worker.
                let detail = format!("the node was not ready after {node_wait:?}");
                warn!("{name}: {detail}; spawning anyway");
                let failure = Failure {
                    kind: FailureKind::Spawn,
                    detail,
                };
                failures = 1;
                state.set(WorkerState::Failing {
                    failure: failure.clone(),
                    failures,
                    pid: None,
                    retry_at: None,
                });
                last = Some(failure);
            }
        }
    }
    loop {
        let started = Instant::now();
        let log = log_dir().join(worker.log);
        let log_from = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        let mut child = match spawn(&worker, &log) {
            Ok(c) => c,
            Err(e) => {
                failures += 1;
                warn!("{name}: could not spawn: {e:#}; retrying in {backoff:?}");
                let failure = Failure {
                    kind: FailureKind::Spawn,
                    detail: format!("{e:#}"),
                };
                state.set(WorkerState::Failing {
                    failure: failure.clone(),
                    failures,
                    pid: None,
                    retry_at: Some(Instant::now() + backoff),
                });
                last = Some(failure);
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = &mut stopping => return,
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };
        let pid = child.id();
        info!("{name} started (PID {})", pid.unwrap_or(0));
        state.set(match &last {
            Some(failure) => WorkerState::Failing {
                failure: failure.clone(),
                failures,
                pid,
                retry_at: None,
            },
            None => WorkerState::Starting { pid },
        });
        // The write end of the child's lifeline. Held, never written: the
        // child reads EOF when it closes, by our hand or by our death.
        let lifeline = child.stdin.take();

        let mut ready = false;
        let mut poll = tokio::time::interval(READY_POLL);
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                _ = &mut stopping => {
                    terminate(name, &mut child, lifeline).await;
                    return;
                }
                _ = poll.tick(), if !ready => {
                    let w = worker.clone();
                    if tokio::task::spawn_blocking(move || (w.ready)()).await.unwrap_or(false) {
                        // The count of failures in a row is left alone: it
                        // is reset, like the backoff, only by a run that
                        // lasts. A readiness probe can be fooled (another
                        // process's listener on the worker's port answers
                        // it), and a worker that exits straight after must
                        // still count as failing again.
                        ready = true;
                        last = None;
                        state.set(WorkerState::Running { pid: pid.unwrap_or(0) });
                        info!("{name} is ready");
                    } else if last.is_some() && started.elapsed() >= STABLE_AFTER {
                        // Up for a while: whatever failed before is past.
                        failures = 0;
                        last = None;
                        state.set(WorkerState::Starting { pid });
                    }
                }
            }
        };

        let ran = started.elapsed();
        if ran >= STABLE_AFTER {
            backoff = BACKOFF_MIN;
            failures = 0;
        } else {
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
        failures += 1;
        let status = status
            .map(|s| s.to_string())
            .unwrap_or_else(|e| e.to_string());
        warn!("{name} exited after {ran:?} ({status}); restarting in {backoff:?}");
        let detail = match last_log_line(&log, log_from) {
            Some(line) => format!("{status}: {line}"),
            None => status,
        };
        let failure = Failure {
            kind: FailureKind::Exited,
            detail,
        };
        state.set(WorkerState::Failing {
            failure: failure.clone(),
            failures,
            pid: None,
            retry_at: Some(Instant::now() + backoff),
        });
        last = Some(failure);
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = &mut stopping => return,
        }
    }
}

fn spawn(worker: &Worker, log: &Path) -> Result<tokio::process::Child> {
    let exe = std::env::current_exe().context("finding own executable")?;
    std::fs::create_dir_all(log_dir()).ok();
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;

    // No setsid: the child shares the daemon's session and process group,
    // so a signal to the group reaches it too. Stdin is the lifeline pipe.
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(&worker.args)
        .env(SUPERVISOR_PID_ENV, std::process::id().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(log_file.try_clone()?)
        .stderr(log_file)
        .kill_on_drop(true);
    cmd.spawn()
        .with_context(|| format!("spawning {}", worker.name))
}

/// The last non-blank line `log` gained after byte `from`, without terminal
/// colours: what a worker that exited said last, which is usually why.
fn last_log_line(log: &Path, from: u64) -> Option<String> {
    let mut f = std::fs::File::open(log).ok()?;
    let len = f.metadata().ok()?.len();
    let start = from.max(len.saturating_sub(LOG_TAIL));
    if start >= len {
        return None;
    }
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(len - start).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        .map(strip_ansi)
        .map(|l| l.trim().to_string())
        .rfind(|l| !l.is_empty())
        .map(|l| l.chars().take(300).collect())
}

/// `line` without ANSI escape sequences (`ESC [ ... letter`).
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Closing the lifeline is the stop request on every platform (it is the
/// only graceful one Windows has); SIGTERM backs it up on Unix.
async fn terminate(
    name: &str,
    child: &mut tokio::process::Child,
    lifeline: Option<tokio::process::ChildStdin>,
) {
    drop(lifeline);
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        use nix::sys::signal::{kill, Signal};
        let _ = kill(nix::unistd::Pid::from_raw(pid as i32), Signal::SIGTERM);
    }
    if tokio::time::timeout(TERM_GRACE, child.wait()).await.is_ok() {
        info!("{name} stopped");
        return;
    }
    warn!("{name} did not exit within {TERM_GRACE:?} — killing");
    let _ = child.kill().await;
    info!("{name} killed");
}

/// How a wait for the node ended.
enum NodeWait {
    Ready,
    TimedOut,
    /// The sender, which the supervisor owns, was dropped.
    Gone,
}

/// Waits up to `wait` for [`Supervisor::node_ready`].
async fn wait_for_node(mut ready: watch::Receiver<bool>, wait: Duration) -> NodeWait {
    match tokio::time::timeout(wait, ready.wait_for(|up| *up)).await {
        Ok(Ok(_)) => NodeWait::Ready,
        Ok(Err(_)) => NodeWait::Gone,
        Err(_) => NodeWait::TimedOut,
    }
}

// ---------------------------------------------------------------------------
// Child side
// ---------------------------------------------------------------------------

/// Whether this process was spawned by a `run-node` supervisor.
pub fn is_supervised() -> bool {
    std::env::var_os(SUPERVISOR_PID_ENV).is_some()
}

/// Resolves when the supervising parent is gone or has closed our lifeline.
/// Pending forever when not supervised (a manual `kwaainet shard serve`).
///
/// A supervised child's stdin is a pipe whose only write end the daemon
/// holds. The kernel closes that end when the daemon dies, however it dies,
/// so EOF is exact and immediate on every platform: no PID to probe or reuse,
/// no zombie case, no handle to wait on.
async fn parent_gone() {
    if !is_supervised() {
        return std::future::pending().await;
    }
    // A plain detached thread, not tokio's stdin or `spawn_blocking`: the
    // runtime joins its blocking pool when dropped, so a child exiting for
    // its own reasons would hang in this read until the parent died.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 64];
        let mut stdin = std::io::stdin();
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = tx.send(());
    });
    let _ = rx.await;
    info!("supervising daemon is gone or asked us to stop — stopping");
}

static PARENT_GONE: std::sync::OnceLock<watch::Sender<bool>> = std::sync::OnceLock::new();

/// Call once at the top of a child's `main` path. Watches the parent for the
/// whole run — including the minutes of DHT startup before the child reaches
/// its `stop_requested` select — and, if that select is not reached within a
/// few seconds of the parent going, exits outright.
pub fn watch_parent_from_start() {
    if !is_supervised() {
        return;
    }
    let (tx, _) = watch::channel(false);
    if PARENT_GONE.set(tx).is_err() {
        return;
    }
    tokio::spawn(async {
        parent_gone().await;
        if let Some(tx) = PARENT_GONE.get() {
            let _ = tx.send(true);
        }
        tokio::time::sleep(TERM_GRACE).await;
        warn!("no graceful stop within {TERM_GRACE:?} of the parent going — exiting");
        // `exit` skips the normal return path, so clean up what it would have.
        crate::daemon::remove_own_child_state();
        std::process::exit(0);
    });
}

/// Resolves once the background watcher has seen the parent go, or, without
/// a watcher, when the parent goes.
async fn parent_gone_signal() {
    match PARENT_GONE.get() {
        Some(tx) => {
            let mut rx = tx.subscribe();
            stopped(&mut rx).await;
        }
        None => parent_gone().await,
    }
}

/// Ctrl-C, SIGTERM (unix) or the parent disappearing: everything that should
/// make a child stop cleanly.
pub async fn stop_requested() {
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
        _ = parent_gone_signal() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_dropped_supervisor_reads_as_a_stop() {
        let (tx, rx) = watch::channel(false);
        drop(tx);
        tokio::time::timeout(Duration::from_secs(1), stopping(rx))
            .await
            .expect("closed channel must resolve");
    }

    /// The group-signal case: the daemon's SIGTERM stops the supervise loop
    /// while the stop flag is still unset.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_daemons_own_sigterm_reads_as_a_stop() {
        let (_tx, rx) = watch::channel(false);
        let stopping = stopping(rx);
        tokio::pin!(stopping);
        // First poll installs the handler; without it the raise kills the test.
        assert!(futures::poll!(&mut stopping).is_pending());
        nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM).unwrap();
        tokio::time::timeout(Duration::from_secs(1), stopping)
            .await
            .expect("SIGTERM must resolve");
    }

    #[test]
    fn a_skipped_worker_starts_no_task() {
        struct Nothing;
        impl Workers for Nothing {
            fn workers(&self) -> Vec<Worker> {
                vec![Worker::new(
                    "never",
                    vec!["never".into()],
                    "never.log",
                    |_| Decision::Skip("no".into()),
                )]
            }
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let s = Supervisor::new(&Nothing);
            assert!(s.start(&KwaaiNetConfig::default()).is_empty());
            assert!(s.slots.lock().unwrap().iter().all(|w| w.run.is_none()));
            assert_eq!(
                s.status()[0].state,
                WorkerState::Off {
                    reason: "no".into()
                }
            );
            s.shutdown().await;
        });
    }
}
