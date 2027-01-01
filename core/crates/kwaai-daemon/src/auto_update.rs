//! The node's own updates: checking, installing in the background, and
//! relaunching the new binary once the node has stopped.

use std::time::Duration;

use anyhow::Result;
use tracing::{info, warn};

use kwaai_config::KwaaiNetConfig;

use crate::updater::InstalledUpdate;

/// Relaunch `kwaainet start --daemon` with this instance's own node flags
/// after an auto-update installed a new binary, or do nothing when none was.
///
/// **Call only after this process's own cleanup has fully completed** — the PID
/// file gone, the transport down. The new process reads the PID file before
/// doing anything else, so spawning any earlier makes it see a live daemon and
/// exit(1), leaving no daemon running at all.
///
/// Launches the binary `install_update` says it installed. `current_exe()` is
/// the old one when the install fell back to `~/.cargo/bin`, and the first
/// `kwaainet` on `PATH` can be another copy altogether.
pub fn respawn_after_update(
    pending_update: Option<InstalledUpdate>,
    overrides: &crate::StartOverrides,
) {
    let Some(InstalledUpdate { version, bin }) = pending_update else {
        return;
    };
    let svc = crate::service::get_service_manager();
    let managed = svc.manages(std::process::id());
    if let Some(running) = crate::updater::current_exe_path() {
        match crate::service::follow_update(&*svc, managed, &running, &bin) {
            Ok(false) => {}
            Ok(true) => info!("Auto-update: the service file now names {}.", bin.display()),
            Err(e) => warn!("Auto-update: {e:#}"),
        }
        if let Some(stale) = crate::updater::stale_binary_warning(&running, &bin) {
            warn!("Auto-update: {stale}");
        }
    }
    // Under launchd or systemd, become the new binary: same process, so the
    // service still has its node. Exiting instead would have launchd start the
    // binary it loaded, which after a fallback install is the old one, to
    // download the same update again.
    #[cfg(unix)]
    if managed {
        use std::os::unix::process::CommandExt as _;
        info!(
            "Auto-update: v{version} installed — continuing as {}.",
            bin.display()
        );
        let e = std::process::Command::new(&bin)
            .args(std::env::args_os().skip(1))
            .exec();
        warn!("Auto-update: could not run it ({e}); the service restarts the node.");
        return;
    }
    let mut args = vec!["start".to_string(), "--daemon".to_string()];
    args.extend(overrides.to_argv());
    match crate::updater::relaunch(&bin, &args) {
        Ok(_) => info!(
            "Auto-update: v{version} installed — respawned daemon from {}.",
            bin.display()
        ),
        Err(e) => warn!(
            "Auto-update: v{version} installed but respawn failed ({e}). \
             Run `{} start --daemon` manually.",
            bin.display()
        ),
    }
}

/// Spaces out auto-update attempts after a failure: a tick is every ~5 min,
/// and a doomed install otherwise re-downloads the archive on each one.
#[derive(Default)]
struct UpdateBackoff {
    failures: u32,
    not_before: Option<std::time::Instant>,
}

static UPDATE_BACKOFF: std::sync::Mutex<UpdateBackoff> = std::sync::Mutex::new(UpdateBackoff {
    failures: 0,
    not_before: None,
});

impl UpdateBackoff {
    const BASE: Duration = Duration::from_secs(15 * 60);
    const MAX: Duration = Duration::from_secs(6 * 60 * 60);

    fn ready(&self, now: std::time::Instant) -> bool {
        self.not_before.is_none_or(|t| now >= t)
    }

    /// 15 min, doubling per consecutive failure, capped at 6 h.
    fn failed(&mut self) -> Duration {
        let delay = Self::BASE
            .saturating_mul(1u32 << self.failures.min(8)) // min: no shift overflow
            .min(Self::MAX);
        self.failures += 1;
        self.not_before = Some(std::time::Instant::now() + delay);
        delay
    }

    fn succeeded(&mut self) {
        *self = Self::default();
    }
}

/// The update a check found, after logging a failed check and recording the
/// outcome in `backoff`.
fn note_check_result(
    backoff: &std::sync::Mutex<UpdateBackoff>,
    result: Result<Option<crate::updater::UpdateInfo>>,
) -> Option<crate::updater::UpdateInfo> {
    match result {
        // The count stands, so repeated install failures keep doubling.
        Ok(Some(update)) => Some(update),
        Ok(None) => {
            backoff.lock().unwrap().succeeded();
            None
        }
        Err(e) => {
            let retry = backoff.lock().unwrap().failed();
            warn!("Auto-update check failed, no retry for at least {retry:?}: {e:#}");
            None
        }
    }
}

/// A panic in the update thread backs off like any other failed attempt.
pub fn note_update_panicked() {
    let retry = UPDATE_BACKOFF.lock().unwrap().failed();
    warn!("Auto-update panicked, no retry for at least {retry:?}");
}

/// Run [`maybe_auto_update`] on its own thread and runtime, sending the
/// installed update to `done`: the install blocks, for minutes at worst.
pub fn spawn_auto_update(
    done: tokio::sync::mpsc::Sender<InstalledUpdate>,
) -> Option<std::thread::JoinHandle<()>> {
    let run = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(rt) => {
                if let Some(update) = rt.block_on(maybe_auto_update()) {
                    // Never block here: a node shutting down is not reading.
                    let _ = done.try_send(update);
                }
            }
            Err(e) => warn!("Auto-update: could not start a runtime: {e}"),
        }
    };
    std::thread::Builder::new()
        .name("auto-update".into())
        .spawn(run)
        .map_err(|e| warn!("Auto-update: could not start a thread: {e}"))
        .ok()
}

/// The developer escape hatch, parsed in one place so the gate and the line
/// that reports the gate can never disagree: set to anything but empty, `0`
/// or `false`.
fn env_disables(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

fn no_auto_update_env() -> bool {
    env_disables(std::env::var("KWAAINET_NO_AUTO_UPDATE").ok().as_deref())
}

/// Why this node will not install its own updates. The gates return silently,
/// so without this a disabled node looks exactly like an up-to-date one.
#[derive(Debug)]
pub enum AutoUpdateOff {
    /// Somebody asked for this: the operator, the packaging, or the release line.
    ByChoice(String),
    /// Nobody asked for this — the node would update, but cannot read its config.
    Fault(String),
}

/// Resolve the gates in the order they are actually applied. Split from
/// [`auto_update_off`] so that order can be tested without touching the
/// process environment or the disk.
fn auto_update_off_for(
    packaged: Option<&str>,
    env_disabled: bool,
    config_auto_update: Option<bool>,
    pre_release: bool,
) -> Option<AutoUpdateOff> {
    if let Some(kind) = packaged {
        return Some(AutoUpdateOff::ByChoice(format!(
            "this is a {kind} package, which its package manager upgrades"
        )));
    }
    if env_disabled {
        return Some(AutoUpdateOff::ByChoice(
            "KWAAINET_NO_AUTO_UPDATE is set in this environment — clearing it takes a restart"
                .to_string(),
        ));
    }
    match config_auto_update {
        // `unwrap_or(false)` at the tick turns an unreadable config into an
        // opt-out. That is the safe default, but it is nobody's decision.
        None => Some(AutoUpdateOff::Fault(
            "config.yaml could not be read, and the announce tick treats that as opt-out"
                .to_string(),
        )),
        Some(false) => Some(AutoUpdateOff::ByChoice(
            "contribute.auto_update is false in config.yaml".to_string(),
        )),
        Some(true) if !pre_release => Some(AutoUpdateOff::ByChoice(format!(
            "v{} is past 1.0, and only pre-1.0 builds update themselves",
            crate::updater::CURRENT_VERSION
        ))),
        Some(true) => None,
    }
}

/// Why this node will not update itself, or `None` when it will. Reads the
/// config from disk, exactly as the announce tick does.
pub fn auto_update_off() -> Option<AutoUpdateOff> {
    auto_update_off_for(
        crate::updater::packaged_install(),
        no_auto_update_env(),
        KwaaiNetConfig::load_or_create()
            .ok()
            .map(|c| c.contribute.auto_update),
        kwaai_config::is_pre_release(),
    )
}

/// Say once, at startup, that this node will never update itself. Silence
/// here means auto-update is live.
pub fn log_auto_update_off() {
    match auto_update_off() {
        Some(AutoUpdateOff::ByChoice(why)) => info!("Auto-update is off: {why}"),
        Some(AutoUpdateOff::Fault(why)) => warn!("Auto-update is off: {why}"),
        None => {}
    }
}

/// Check for a newer release and, if found, install it automatically.
/// After a successful install the daemon exits cleanly so the OS service
/// manager (systemd, launchd) or the user can restart it with the new binary.
///
/// Returns the installed update when there was one and the caller
/// should break the event loop; the caller is responsible for actually
/// respawning, and must only do so *after* its own cleanup (unannounce,
/// transport shutdown, PID-file removal) has fully completed. This function
/// used to spawn the replacement process itself, immediately after
/// install_update() succeeded — that raced this (still-running, not yet
/// cleaned up) process's PID file against the new process's own "is another
/// instance already running?" check, and could leave no daemon running at
/// all if the new process's startup won that race. See the respawn site at
/// the bottom of `run_node` for the fix and full explanation.
pub async fn maybe_auto_update() -> Option<InstalledUpdate> {
    // Developer escape hatch: a long-running local debug daemon shouldn't
    // get silently replaced by the upstream release binary (which won't
    // contain whatever in-flight feature work is being tested). Setting
    // KWAAINET_NO_AUTO_UPDATE=1 disables every code path that would
    // download or install an update from inside the running node.
    // A packaged install is upgraded by the distro package manager: installing
    // into ~/.cargo/bin here would shadow /usr/bin/kwaainet on PATH.
    if crate::updater::packaged_install().is_some() || no_auto_update_env() {
        return None;
    }

    if !UPDATE_BACKOFF
        .lock()
        .unwrap()
        .ready(std::time::Instant::now())
    {
        return None;
    }

    let checker = crate::updater::UpdateChecker::new();
    let update = note_check_result(&UPDATE_BACKOFF, checker.check(false).await)?;

    info!(
        "Auto-update: new version {} available — installing…",
        update.version
    );

    let bin = match checker.install_update(&update.version).await {
        Ok(bin) => bin,
        Err(e) => {
            let retry = UPDATE_BACKOFF.lock().unwrap().failed();
            warn!("Auto-update install failed, no retry for at least {retry:?}: {e:?}");
            return None;
        }
    };

    UPDATE_BACKOFF.lock().unwrap().succeeded();

    // Windows can rename a running executable in place — the OS loader opens
    // EXEs with FILE_SHARE_DELETE, so the memory mapping stays valid after the
    // rename (see install_update()'s Windows branch in updater.rs). There is
    // no separate "installer batch" process that kills and replaces this one;
    // install_update() already did the file swap directly, in-process, on
    // every platform. So the respawn-after-cleanup handling below applies
    // identically to Windows and Unix — same code path, no special-casing.
    Some(InstalledUpdate {
        version: update.version,
        bin,
    })
}

#[cfg(test)]
mod auto_update_gate_tests {
    use super::*;

    /// The escape hatch is a string, and every spelling of "off" must stay off.
    #[test]
    fn the_escape_hatch_reads_the_same_everywhere() {
        assert!(env_disables(Some("1")));
        assert!(env_disables(Some("yes")));
        assert!(!env_disables(None), "unset means auto-update is live");
        assert!(!env_disables(Some("")));
        assert!(!env_disables(Some("0")));
        assert!(!env_disables(Some("false")));
        assert!(!env_disables(Some("FALSE")));
    }

    #[test]
    fn a_live_auto_update_says_nothing() {
        assert!(auto_update_off_for(None, false, Some(true), true).is_none());
    }

    /// The gates are reported in the order they are applied, so the line names
    /// the one that actually stopped the update.
    #[test]
    fn the_first_gate_to_fire_is_the_one_reported() {
        let packaged = auto_update_off_for(Some("deb"), true, Some(false), true);
        assert!(
            matches!(packaged, Some(AutoUpdateOff::ByChoice(ref why)) if why.contains("deb")),
            "{packaged:?}"
        );

        let env = auto_update_off_for(None, true, Some(false), true);
        assert!(
            matches!(env, Some(AutoUpdateOff::ByChoice(ref why))
                if why.contains("KWAAINET_NO_AUTO_UPDATE")),
            "{env:?}"
        );

        let config = auto_update_off_for(None, false, Some(false), true);
        assert!(
            matches!(config, Some(AutoUpdateOff::ByChoice(ref why))
                if why.contains("contribute.auto_update")),
            "{config:?}"
        );

        let released = auto_update_off_for(None, false, Some(true), false);
        assert!(
            matches!(released, Some(AutoUpdateOff::ByChoice(ref why)) if why.contains("1.0")),
            "{released:?}"
        );
    }

    /// An unreadable config disables auto-update without anyone asking, so it
    /// warns where a deliberate opt-out only informs.
    #[test]
    fn an_unreadable_config_is_a_fault_not_a_choice() {
        let off = auto_update_off_for(None, false, None, true);
        assert!(
            matches!(off, Some(AutoUpdateOff::Fault(ref why)) if why.contains("config.yaml")),
            "{off:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod respawn_tests {
    use super::*;

    /// The respawn runs the binary the update installed, not the first
    /// `kwaainet` on `PATH` and not the running one.
    #[test]
    fn the_respawn_runs_the_installed_binary() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let bin = dir.path().join("kwaainet");
        // `mv` into place, so the poll below never reads a half-written file.
        let script = format!(
            "#!/bin/sh\necho \"$@\" > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
            ran.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let version = "9.9.9".to_string();
        respawn_after_update(Some(InstalledUpdate { version, bin }), &Default::default());

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !ran.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let args = std::fs::read_to_string(&ran).expect("the installed binary never ran");
        assert!(args.starts_with("start --daemon"), "{args}");
    }
}

#[cfg(test)]
mod update_backoff_tests {
    use super::*;

    /// A failed check must arm the backoff, and "no update" must clear it.
    #[test]
    fn check_results_drive_the_backoff() {
        let backoff = std::sync::Mutex::new(UpdateBackoff::default());
        let now = std::time::Instant::now();

        assert!(note_check_result(&backoff, Err(anyhow::anyhow!("dns"))).is_none());
        assert!(!backoff.lock().unwrap().ready(now), "a failure backs off");

        assert!(note_check_result(&backoff, Ok(None)).is_none());
        assert!(backoff.lock().unwrap().ready(now), "a clean check resets");

        let update = crate::updater::UpdateInfo {
            version: "9.9.9".into(),
            name: None,
            url: None,
            body: None,
        };
        backoff.lock().unwrap().failed();
        let found = note_check_result(&backoff, Ok(Some(update)));
        assert_eq!(found.map(|u| u.version).as_deref(), Some("9.9.9"));
        assert_eq!(
            backoff.lock().unwrap().failed(),
            Duration::from_secs(30 * 60),
            "finding an update must not reset the count: install failures double"
        );
    }

    #[test]
    fn update_backoff_doubles_caps_and_resets() {
        let mut b = UpdateBackoff::default();
        let now = std::time::Instant::now();
        assert!(b.ready(now), "no failure yet: every tick may try");
        assert_eq!(b.failed(), Duration::from_secs(15 * 60));
        assert!(!b.ready(now), "the next ~5 min tick must be skipped");
        assert!(b.ready(now + Duration::from_secs(16 * 60)));
        assert_eq!(b.failed(), Duration::from_secs(30 * 60));
        for _ in 0..40 {
            assert!(b.failed() <= UpdateBackoff::MAX);
        }
        assert_eq!(b.failed(), UpdateBackoff::MAX);
        b.succeeded();
        assert!(b.ready(std::time::Instant::now()));
        assert_eq!(b.failed(), Duration::from_secs(15 * 60));
    }
}
