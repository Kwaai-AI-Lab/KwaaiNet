//! Auto-start service management
//!
//! macOS: launchd plist at ~/Library/LaunchAgents/ai.kwaai.kwaainet.plist
//! Linux: systemd user unit at ~/.config/systemd/user/kwaainet.service

// Windows has only the stub manager, which needs none of the imports.
#![cfg_attr(windows, allow(unused_imports))]

use anyhow::{Context, Result};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::info;

pub trait ServiceManager {
    fn install(&self) -> Result<()>;
    fn uninstall(&self) -> Result<()>;
    fn status(&self) -> ServiceStatus;
    /// Also starts a service that was stopped.
    fn restart(&self) -> Result<()>;

    /// Stop the node and keep it stopped until the next login or
    /// [`Self::restart`]. Returns once it is gone.
    fn stop(&self) -> Result<()> {
        anyhow::bail!("Service management not supported on this platform")
    }

    /// Is process `pid` the node this service runs?
    fn manages(&self, _pid: u32) -> bool {
        false
    }

    /// The binary the service file starts.
    fn program(&self) -> Option<PathBuf> {
        None
    }

    /// Point the service file at another binary, leaving the rest of it (which
    /// its owner may have edited) alone. The running node is not touched.
    fn set_program(&self, _program: &Path) -> Result<()> {
        anyhow::bail!("Service management not supported on this platform")
    }

    /// Loaded, with no node of its own yet: it starts one as soon as it can,
    /// because it is between restarts or another node holds the instance lock.
    fn is_waiting(&self) -> bool {
        false
    }
}

/// Is this home's node the service's to stop and restart? `node` is the PID in
/// its PID file, if alive; `home_in_use` says whether anything holds its lock.
pub fn owns_node(
    svc: &dyn ServiceManager,
    node: Option<u32>,
    home_in_use: impl FnOnce() -> bool,
) -> bool {
    // Longer than a node takes to start and be refused the instance lock.
    const REFUSAL: Duration = Duration::from_secs(2);

    // It would start one the moment the node there is stopped.
    if svc.is_waiting() {
        return true;
    }
    match node {
        Some(pid) if svc.manages(pid) => true,
        // Its process is another home's node, or one about to be refused here.
        Some(_) if svc.status().running => {
            std::thread::sleep(REFUSAL);
            svc.is_waiting()
        }
        Some(_) => false,
        // A node that lost its PID file. The lock tells it from another home's.
        None => svc.status().running && home_in_use(),
    }
}

/// Why the plain daemon `node` can't be handed to the service, if it can't:
/// it has flags of its own, `--no-contribute` perhaps, and the service has none.
pub fn flags_in_the_way(svc: &dyn ServiceManager, node: Option<u32>) -> Option<String> {
    node.filter(|&pid| !svc.manages(pid))?;
    let flags = crate::daemon::DaemonManager::read_start_args().to_argv();
    (!flags.is_empty()).then(|| {
        format!(
            "the node was started with `{0}`, which the auto-start service waiting to run it \
             would ignore. It was left running. To restart it, run `kwaainet stop`, then \
             `kwaainet start --daemon {0}`",
            flags.join(" ")
        )
    })
}

/// After an update: point the service at the binary that was installed, if it
/// starts another one. Only a service that owns this node, or that starts the
/// binary just superseded, is changed: any other belongs to someone else.
/// Returns whether the service file changed; an error means the service will
/// go on starting the old binary.
pub fn follow_update(
    svc: &dyn ServiceManager,
    owned: bool,
    running: &Path,
    installed: &Path,
) -> Result<bool> {
    use crate::updater::same_file;
    let program = svc.program();
    if let Some(program) = &program {
        if same_file(program, installed) {
            return Ok(false);
        }
        // Not a wrapper (`/bin/sh -c ...`), whose arguments would be left behind.
        let is_ours = program.file_name() == Some("kwaainet".as_ref());
        if is_ours && (owned || same_file(program, running)) {
            svc.set_program(installed)
                .context("pointing the auto-start service at the new binary")?;
            return Ok(true);
        }
    }
    anyhow::ensure!(
        !owned || same_file(running, installed),
        "the auto-start service file does not name a kwaainet binary this update can replace"
    );
    Ok(false)
}

/// Stop the node of a service that [`owns_node`], and the service with it:
/// signalled directly, the node would be started again.
pub fn stop_node(svc: &dyn ServiceManager) -> Result<()> {
    svc.stop()?;
    let node = crate::daemon::DaemonManager::new();
    // The service may only have been waiting for a plain daemon to go.
    if node.is_running() {
        node.stop_process()?;
    }
    node.remove_pid(); // left behind by a node that had to be killed
    Ok(())
}

/// Restart the node through the service that owns it, and wait until the
/// service's node is up. Returns its PID. If it does not come up, a plain
/// daemon it was to replace is started again, from `binary`.
pub async fn restart_node(
    svc: &dyn ServiceManager,
    old_node: Option<u32>,
    binary: &Path,
) -> Result<u32> {
    const START_TIMEOUT: Duration = Duration::from_secs(60);
    const SETTLE: Duration = Duration::from_secs(2);

    let node = crate::daemon::DaemonManager::new();
    // A plain daemon would keep the service's node out.
    let plain_daemon = old_node.is_some_and(|pid| !svc.manages(pid));
    if let Some(why) = flags_in_the_way(svc, old_node) {
        anyhow::bail!(why);
    }
    if plain_daemon {
        node.stop_process()?;
    }
    let started = svc.restart();
    // The PID file is written only once the instance lock is held.
    let new_node = || {
        node.read_pid()
            .filter(|&pid| Some(pid) != old_node && svc.manages(pid))
    };
    let deadline = std::time::Instant::now() + START_TIMEOUT;
    while started.is_ok() && std::time::Instant::now() < deadline {
        if let Some(pid) = new_node() {
            // One that dies at start-up is not a restart.
            tokio::time::sleep(SETTLE).await;
            if new_node() == Some(pid) {
                return Ok(pid);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let failure = started
        .err()
        .unwrap_or_else(|| anyhow::anyhow!("its node did not come up within {START_TIMEOUT:?}"));
    // A service that cannot run a node must not cost the user the one they had.
    if plain_daemon {
        crate::updater::relaunch(binary, &crate::daemon::DaemonManager::relaunch_args())
            .with_context(|| format!("{failure:#}, nor could the daemon it replaced be started"))?;
        return Err(failure.context("the daemon that was running was started again"));
    }
    Err(failure)
}

/// [`restart_node`] after an update: the new node must be the `installed` binary.
pub async fn restart_updated_node(
    svc: &dyn ServiceManager,
    old_node: Option<u32>,
    installed: &Path,
) -> Result<()> {
    let pid = restart_node(svc, old_node, installed).await?;
    check_binary(pid, installed)
}

/// Fails unless process `pid` runs `installed`.
fn check_binary(pid: u32, installed: &Path) -> Result<()> {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut sys = sysinfo::System::new();
    sys.refresh_process(pid);
    let exe = sys
        .process(pid)
        .and_then(|p| p.exe())
        .context("cannot tell which binary the service started")?;
    anyhow::ensure!(
        crate::updater::same_file(exe, installed),
        "the service started {} instead",
        exe.display()
    );
    Ok(())
}

/// Where a launchd plist names its binary: the first `ProgramArguments` string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn plist_program(text: &str) -> Option<Range<usize>> {
    const OPEN: &str = "<string>";
    let key = text.find("<key>ProgramArguments</key>")?;
    let start = key + text[key..].find(OPEN)? + OPEN.len();
    Some(start..start + text[start..].find("</string>")?)
}

/// Where a systemd unit names its binary: `ExecStart=<binary> run-node ...`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unit_program(text: &str) -> Option<Range<usize>> {
    const KEY: &str = "\nExecStart=";
    let start = text.find(KEY)? + KEY.len();
    let line = text[start..].lines().next()?;
    let end = line.find(" run-node")?;
    // More than one word is a wrapper (`/usr/bin/env A=1 kwaainet run-node`).
    (!line[..end].contains(char::is_whitespace)).then_some(start..start + end)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_program(file: &Path, find: fn(&str) -> Option<Range<usize>>) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    find(&text).map(|at| PathBuf::from(&text[at]))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn write_program(
    file: &Path,
    find: fn(&str) -> Option<Range<usize>>,
    program: &Path,
) -> Result<()> {
    let mut text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let at = find(&text).with_context(|| format!("no binary named in {}", file.display()))?;
    text.replace_range(at, &program.to_string_lossy());
    std::fs::write(file, text).with_context(|| format!("writing {}", file.display()))
}

/// The `"PID" = 123;` line of `launchctl list <label>`; absent when loaded but
/// not running.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn launchctl_pid(listing: &str) -> Option<u32> {
    listing
        .lines()
        .find_map(|l| l.trim().strip_prefix("\"PID\" = "))
        .and_then(|v| v.trim_end_matches(';').parse().ok())
}

/// Does `/proc/<pid>/cgroup` put the process in our *user* unit? Read rather
/// than asked of `systemctl --user`, which needs a session bus. A system unit
/// of the same name is its administrator's, not ours.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cgroup_is_user_unit(cgroup: &str) -> bool {
    cgroup
        .lines()
        .any(|l| l.contains("/user@") && l.ends_with("/kwaainet.service"))
}

#[derive(Debug)]
pub struct ServiceStatus {
    pub installed: bool,
    #[allow(dead_code)]
    pub loaded: bool,
    pub running: bool,
    pub pid: Option<u32>,
}

pub fn get_service_manager() -> Box<dyn ServiceManager> {
    #[cfg(target_os = "macos")]
    return Box::new(LaunchdManager);

    #[cfg(target_os = "linux")]
    return Box::new(SystemdManager);

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Box::new(NoopManager);
}

// ---------------------------------------------------------------------------
// macOS – launchd
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
struct LaunchdManager;

#[cfg(target_os = "macos")]
impl LaunchdManager {
    /// `launchctl load` or `unload` of our plist.
    fn launchctl(verb: &str) -> Result<std::process::Output> {
        std::process::Command::new("launchctl")
            .args([verb, &Self::plist_path().to_string_lossy()])
            .output()
            .with_context(|| format!("launchctl {verb}"))
    }

    /// `launchctl list` for our label, or `None` when it is not loaded.
    fn listing() -> Option<String> {
        let out = std::process::Command::new("launchctl")
            .args(["list", "ai.kwaai.kwaainet"])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn plist_path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join("Library/LaunchAgents/ai.kwaai.kwaainet.plist")
    }

    fn plist_content() -> Result<String> {
        let exe = std::env::current_exe().context("finding own executable")?;
        let log_dir = crate::config::log_dir();
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>ai.kwaai.kwaainet</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>run-node</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>"#,
            exe = exe.display(),
            log = log_dir.join("kwaainet.log").display(),
        ))
    }
}

#[cfg(target_os = "macos")]
impl ServiceManager for LaunchdManager {
    fn install(&self) -> Result<()> {
        let path = Self::plist_path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, Self::plist_content()?)?;
        std::process::Command::new("launchctl")
            .args(["load", &path.to_string_lossy()])
            .status()
            .context("launchctl load")?;
        info!("Installed launchd service at {}", path.display());
        Ok(())
    }

    fn uninstall(&self) -> Result<()> {
        let path = Self::plist_path();
        if path.exists() {
            // Only call `launchctl unload` when the service is actually loaded.
            // Calling unload on a plist that was never loaded prints "Unload
            // failed: 5: Input/output error" to stdout — noise with no effect.
            let loaded = std::process::Command::new("launchctl")
                .args(["list", "ai.kwaai.kwaainet"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if loaded {
                // Capture output so launchctl noise doesn't leak to the terminal.
                let _ = std::process::Command::new("launchctl")
                    .args(["unload", &path.to_string_lossy()])
                    .output();
            }
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    fn status(&self) -> ServiceStatus {
        let path = Self::plist_path();
        let installed = path.exists();
        if !installed {
            return ServiceStatus {
                installed: false,
                loaded: false,
                running: false,
                pid: None,
            };
        }
        let listing = Self::listing();
        ServiceStatus {
            installed,
            loaded: listing.is_some(),
            running: listing.is_some(),
            pid: listing.as_deref().and_then(launchctl_pid),
        }
    }

    fn restart(&self) -> Result<()> {
        // `load` is refused while the old job is still on its way out.
        self.stop()?;
        let path = Self::plist_path();
        let out = Self::launchctl("load")?;
        // launchctl exits 0 either way: look instead.
        if Self::listing().is_none() {
            anyhow::bail!(
                "launchd did not load {}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Unloaded, not disabled: launchd loads it again at the next login.
    fn stop(&self) -> Result<()> {
        // Longer than launchd gives a job to exit before killing it.
        const UNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
        let out = Self::launchctl("unload")?;
        let deadline = std::time::Instant::now() + UNLOAD_TIMEOUT;
        while Self::listing().is_some() {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "launchd did not unload {}: {}",
                Self::plist_path().display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    fn manages(&self, pid: u32) -> bool {
        Self::listing().as_deref().and_then(launchctl_pid) == Some(pid)
    }

    fn program(&self) -> Option<PathBuf> {
        read_program(&Self::plist_path(), plist_program)
    }

    fn set_program(&self, program: &Path) -> Result<()> {
        write_program(&Self::plist_path(), plist_program, program)
    }

    fn is_waiting(&self) -> bool {
        Self::listing().is_some_and(|l| launchctl_pid(&l).is_none())
    }
}

// ---------------------------------------------------------------------------
// Linux – systemd (user)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
struct SystemdManager;

#[cfg(target_os = "linux")]
impl SystemdManager {
    fn systemctl(args: &[&str]) -> Result<()> {
        let command = format!("systemctl --user {}", args.join(" "));
        let status = std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .status()
            .with_context(|| command.clone())?;
        anyhow::ensure!(status.success(), "{command}: {status}");
        Ok(())
    }

    fn unit_path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(".config/systemd/user/kwaainet.service")
    }

    fn unit_content() -> Result<String> {
        let exe = std::env::current_exe().context("finding own executable")?;
        let log = crate::config::log_dir().join("kwaainet.log");
        Ok(format!(
            "[Unit]\nDescription=KwaaiNet Node\nAfter=network.target\n\n\
             [Service]\nExecStart={exe} run-node\nRestart=always\nRestartSec=10\n\
             StandardOutput=append:{log}\nStandardError=append:{log}\n\n\
             [Install]\nWantedBy=default.target\n",
            exe = exe.display(),
            log = log.display(),
        ))
    }
}

#[cfg(target_os = "linux")]
impl ServiceManager for SystemdManager {
    fn install(&self) -> Result<()> {
        let path = Self::unit_path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, Self::unit_content()?)?;
        std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()?;
        std::process::Command::new("systemctl")
            .args(["--user", "enable", "--now", "kwaainet"])
            .status()?;
        info!("Installed systemd user service");
        Ok(())
    }

    fn uninstall(&self) -> Result<()> {
        std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", "kwaainet"])
            .status()?;
        let path = Self::unit_path();
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()?;
        Ok(())
    }

    fn status(&self) -> ServiceStatus {
        let installed = Self::unit_path().exists();
        let out = std::process::Command::new("systemctl")
            .args(["--user", "is-active", "kwaainet"])
            .output()
            .ok();
        let running = out.map(|o| o.status.success()).unwrap_or(false);
        ServiceStatus {
            installed,
            loaded: installed,
            running,
            pid: None,
        }
    }

    fn restart(&self) -> Result<()> {
        Self::systemctl(&["restart", "kwaainet"])
    }

    fn stop(&self) -> Result<()> {
        Self::systemctl(&["stop", "kwaainet"])
    }

    fn manages(&self, pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .is_ok_and(|cgroup| cgroup_is_user_unit(&cgroup))
    }

    fn program(&self) -> Option<PathBuf> {
        read_program(&Self::unit_path(), unit_program)
    }

    /// `activating` covers both starting and waiting out `RestartSec`.
    fn is_waiting(&self) -> bool {
        std::process::Command::new("systemctl")
            .args(["--user", "is-active", "kwaainet"])
            .output()
            .is_ok_and(|o| o.stdout.trim_ascii() == b"activating")
    }

    /// The reload is what makes `Restart=always` use the new path.
    fn set_program(&self, program: &Path) -> Result<()> {
        write_program(&Self::unit_path(), unit_program, program)?;
        Self::systemctl(&["daemon-reload"])
    }
}

// ---------------------------------------------------------------------------
// Fallback no-op
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct NoopManager;
impl ServiceManager for NoopManager {
    fn install(&self) -> Result<()> {
        anyhow::bail!("Service management not supported on this platform")
    }
    fn uninstall(&self) -> Result<()> {
        anyhow::bail!("Service management not supported on this platform")
    }
    fn status(&self) -> ServiceStatus {
        ServiceStatus {
            installed: false,
            loaded: false,
            running: false,
            pid: None,
        }
    }
    fn restart(&self) -> Result<()> {
        anyhow::bail!("Service management not supported on this platform")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A service file naming this binary, running node 7 unless `waiting` or
    /// `stopped`.
    struct Fake {
        program: RefCell<Option<PathBuf>>,
        waiting: bool,
        stopped: bool,
    }
    fn fake(program: Option<&str>) -> Fake {
        Fake {
            program: RefCell::new(program.map(PathBuf::from)),
            waiting: false,
            stopped: false,
        }
    }
    impl ServiceManager for Fake {
        fn install(&self) -> Result<()> {
            unreachable!()
        }
        fn uninstall(&self) -> Result<()> {
            unreachable!()
        }
        fn status(&self) -> ServiceStatus {
            ServiceStatus {
                installed: true,
                loaded: !self.stopped,
                running: !self.stopped,
                pid: None,
            }
        }
        fn restart(&self) -> Result<()> {
            unreachable!()
        }
        fn program(&self) -> Option<PathBuf> {
            self.program.borrow().clone()
        }
        fn set_program(&self, program: &Path) -> Result<()> {
            *self.program.borrow_mut() = Some(program.to_path_buf());
            Ok(())
        }
        fn manages(&self, pid: u32) -> bool {
            !self.waiting && !self.stopped && pid == 7
        }
        fn is_waiting(&self) -> bool {
            self.waiting
        }
    }

    #[test]
    fn the_service_follows_the_update() {
        const OLD: &str = "/old/kwaainet";
        const NEW: &str = "/new/kwaainet";
        const OTHER: &str = "/other/kwaainet";
        // service starts, owns this node, installed to => starts afterwards
        for (program, owned, installed, after) in [
            (Some(OLD), true, NEW, Ok(Some(NEW))),
            // Stopped: the next boot must not bring the old one back.
            (Some(OLD), false, NEW, Ok(Some(NEW))),
            (Some(NEW), true, NEW, Ok(Some(NEW))),
            (Some(OTHER), true, NEW, Ok(Some(NEW))),
            // Another instance's service.
            (Some(OTHER), false, NEW, Ok(Some(OTHER))),
            (None, false, NEW, Ok(None)),
            // Files we cannot edit: fine in place, an error once it moves.
            (Some("/bin/sh"), true, OLD, Ok(Some("/bin/sh"))),
            (Some("/bin/sh"), true, NEW, Err(())),
            (None, true, OLD, Ok(None)),
            (None, true, NEW, Err(())),
        ] {
            let case = format!("{program:?} {owned} {installed}");
            let svc = fake(program);
            let changed = follow_update(&svc, owned, Path::new(OLD), Path::new(installed));
            assert_eq!(changed.is_err(), after.is_err(), "{case}");
            let after = after.unwrap_or(program);
            assert_eq!(svc.program(), after.map(PathBuf::from), "{case}");
            assert_eq!(changed.unwrap_or(false), program != after, "{case}");
        }
    }

    #[test]
    fn which_nodes_are_the_services() {
        let (running, mut waiting, mut stopped) = (fake(None), fake(None), fake(None));
        waiting.waiting = true;
        stopped.stopped = true;
        // the PID file's node, is this home's lock held => the service's?
        for (svc, node, home_in_use, ours) in [
            (&running, Some(7), true, true),
            (&running, Some(8), true, false),
            // #414: its PID file was removed.
            (&running, None, true, true),
            // The service runs another home's node, and none runs here.
            (&running, None, false, false),
            (&waiting, Some(8), true, true),
            (&waiting, None, false, true),
            (&stopped, Some(8), true, false),
            (&stopped, None, true, false),
        ] {
            assert_eq!(
                owns_node(svc, node, || home_in_use),
                ours,
                "waiting {} stopped {} {node:?} {home_in_use}",
                svc.waiting,
                svc.stopped
            );
        }
    }

    #[test]
    fn a_node_on_another_binary_is_not_updated() {
        let me = std::process::id();
        check_binary(me, &std::env::current_exe().unwrap()).unwrap();
        assert!(check_binary(me, Path::new("/new/kwaainet")).is_err());
    }

    #[test]
    fn only_the_binary_changes_in_a_service_file() {
        let plist = "<key>Label</key>\n<string>ai.kwaai.kwaainet</string>\n\
             <key>ProgramArguments</key>\n<array>\n<string>/a b/kwaainet</string>\n\
             <string>run-node</string>\n</array>\n<key>X</key><string>/a b/kwaainet</string>";
        let at = plist_program(plist).unwrap();
        assert_eq!(&plist[at.clone()], "/a b/kwaainet");
        assert!(plist[at.end..].starts_with("</string>\n<string>run-node"));

        let unit = "[Service]\nEnvironment=A=/x\nExecStart=/a/kwaainet run-node --port 1\nRestart=always\n";
        let at = unit_program(unit).unwrap();
        assert_eq!(&unit[at], "/a/kwaainet");

        assert_eq!(plist_program("<plist/>"), None);
        assert_eq!(unit_program("[Service]\nExecStart=/a/other\n"), None);
        let wrapped = "[Service]\nExecStart=/usr/bin/env A=1 /a/kwaainet run-node\n";
        assert_eq!(unit_program(wrapped), None);
    }

    /// The installer's own file must be one the updater can edit.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_installed_service_file_can_be_repointed() {
        #[cfg(target_os = "macos")]
        let (text, find) = (
            LaunchdManager::plist_content().unwrap(),
            plist_program as fn(&str) -> _,
        );
        #[cfg(target_os = "linux")]
        let (text, find) = (
            SystemdManager::unit_content().unwrap(),
            unit_program as fn(&str) -> _,
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("service");
        std::fs::write(&file, &text).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(read_program(&file, find), Some(exe.clone()));

        write_program(&file, find, Path::new("/new/kwaainet")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            text.replace(&*exe.to_string_lossy(), "/new/kwaainet")
        );
    }

    #[test]
    fn launchctl_listing_pid() {
        let running = "{\n\t\"Label\" = \"ai.kwaai.kwaainet\";\n\t\"PID\" = 1006;\n};\n";
        assert_eq!(launchctl_pid(running), Some(1006));
        assert_eq!(launchctl_pid("{\n\t\"LastExitStatus\" = 256;\n};\n"), None);
    }

    #[test]
    fn only_our_user_unit_counts_as_managed() {
        let user = "/user.slice/user-1000.slice/user@1000.service";
        for (cgroup, ours) in [
            (format!("0::{user}/app.slice/kwaainet.service\n"), true),
            (
                format!("5:cpu:/\n1:name=systemd:{user}/kwaainet.service\n"),
                true,
            ),
            ("0::/system.slice/kwaainet.service\n".to_string(), false),
            (format!("0::{user}/app.slice/my-kwaainet.service\n"), false),
            (
                "0::/user.slice/user-1000.slice/session-3.scope\n".to_string(),
                false,
            ),
        ] {
            assert_eq!(cgroup_is_user_unit(&cgroup), ours, "{cgroup}");
        }
    }
}
