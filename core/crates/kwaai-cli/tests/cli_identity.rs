//! End to end: `kwaainet identity show` reports the identity the node uses
//! and never creates one (#316 T7).
//!
//! * A fresh `KWAAINET_HOME` gets no file: no key, no config.yaml, no
//!   credentials directory — the command says there is no identity yet and
//!   exits non-zero.
//! * `identity_key` in config.yaml is the key shown, over a default
//!   `identity.key` beside it; a configured path that is missing is an error,
//!   not a fresh key.
//! * The running node's own `--identity-key` (its `start-args.json`) counts
//!   while that node is up, and only then: with no PID file, or no
//!   start-args.json, it changes nothing.
//! * Against a real node (Unix): what `identity show` prints is the PeerId the
//!   node reports over gRPC, both with `identity_key` in config and with
//!   `start --identity-key`.
//!
//! Every run gets its own KWAAINET_HOME and an environment cleared of the
//! developer's, so nothing here touches a real node.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use libp2p::identity::Keypair;
use libp2p::PeerId;

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

/// `kwaainet <args>` for `home`, with only the env a test chooses.
fn cmd(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kwaainet"));
    cmd.env_clear();
    for key in [
        "PATH",
        "SYSTEMROOT",
        "SYSTEMDRIVE",
        "WINDIR",
        "LLVM_PROFILE_FILE",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.args(args)
        .env("KWAAINET_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("KWAAINET_NO_AUTO_UPDATE", "1")
        .env("KWAAINET_GRPC_PORT", "0")
        .env("RUST_LOG", "off")
        .stdin(Stdio::null());
    #[cfg(unix)]
    cmd.env("KWAAINET_SOCKET", home.join("ctl.sock"));
    cmd
}

/// Run to completion, killing it after a minute: past that it is hung.
fn run(home: &Path, args: &[&str]) -> Output {
    let mut child = cmd(home, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kwaainet ran");
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().expect("try_wait").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`kwaainet {}` hung", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("collect output")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[track_caller]
fn ok(o: &Output) -> String {
    assert!(
        o.status.success(),
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        o.status.code(),
        stdout(o),
        stderr(o)
    );
    stdout(o)
}

#[track_caller]
fn fails_saying(o: &Output, needle: &str) {
    assert!(
        !o.status.success(),
        "expected failure, got exit 0:\n{}",
        stdout(o)
    );
    assert!(
        stderr(o).contains(needle),
        "stderr lacks {needle:?}:\n{}",
        stderr(o)
    );
}

/// A fresh Ed25519 key written at `path` the way the node stores one.
fn write_key(path: &Path) -> PeerId {
    let kp = Keypair::generate_ed25519();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(path, kp.to_protobuf_encoding().unwrap()).unwrap();
    kp.public().to_peer_id()
}

/// `identity --json show`'s peer_id.
#[track_caller]
fn shown_peer_id(home: &Path) -> String {
    let o = run(home, &["identity", "--json", "show"]);
    let v: serde_json::Value = serde_json::from_str(ok(&o).trim()).expect("JSON");
    v["peer_id"].as_str().expect("peer_id").to_string()
}

/// Every regular file under `dir`.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// no node running
// ---------------------------------------------------------------------------

#[test]
fn on_a_fresh_home_identity_show_creates_nothing_and_says_so() {
    let home = tempfile::tempdir().unwrap();
    for args in [&["identity", "show"][..], &["identity", "--json", "show"]] {
        let o = run(home.path(), args);
        fails_saying(&o, "this node has no identity yet");
        assert!(stdout(&o).trim().is_empty(), "stdout:\n{}", stdout(&o));
    }
    assert_eq!(
        files_under(home.path()),
        Vec::<PathBuf>::new(),
        "identity show created a file on a fresh home"
    );
    for absent in ["identity.key", "config.yaml", "credentials"] {
        assert!(!home.path().join(absent).exists(), "{absent} was created");
    }
}

#[test]
fn identity_key_in_config_is_the_key_shown() {
    let home = tempfile::tempdir().unwrap();
    let configured = home.path().join("keys").join("node.key");
    let want = write_key(&configured);
    // A different key at the default path, which must lose to the config.
    let default_peer = write_key(&home.path().join("identity.key"));
    assert_ne!(want, default_peer);
    std::fs::write(
        home.path().join("config.yaml"),
        format!("identity_key: {}\n", configured.display()),
    )
    .unwrap();

    assert_eq!(shown_peer_id(home.path()), want.to_base58());
    let text = ok(&run(home.path(), &["identity", "show"]));
    assert!(
        text.contains(&format!("  Peer ID:    {}\n", want.to_base58())),
        "{text}"
    );
    assert!(
        text.contains(&format!("  Key file:   {}\n", configured.display())),
        "{text}"
    );
    assert!(
        !home.path().join("credentials").exists(),
        "identity show created the credentials directory"
    );
}

#[test]
fn a_missing_configured_identity_key_is_an_error_not_a_new_key() {
    let home = tempfile::tempdir().unwrap();
    let configured = home.path().join("keys").join("gone.key");
    std::fs::write(
        home.path().join("config.yaml"),
        format!("identity_key: {}\n", configured.display()),
    )
    .unwrap();
    let o = run(home.path(), &["identity", "show"]);
    fails_saying(&o, "identity_key is set to");
    assert!(
        !configured.exists(),
        "a key was minted at the configured path"
    );
    assert!(
        !home.path().join("identity.key").exists(),
        "a default key was minted instead"
    );
}

/// A running node's `--identity-key` counts; the same record with no live
/// node behind it, or a live node with no record, does not.
#[test]
fn the_running_nodes_identity_key_flag_counts_only_while_it_runs() {
    let home = tempfile::tempdir().unwrap();
    let default_peer = write_key(&home.path().join("identity.key"));
    let flagged = home.path().join("keys").join("flag.key");
    let flag_peer = write_key(&flagged);
    let run_dir = home.path().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let start_args = run_dir.join("start-args.json");
    let pid_file = run_dir.join("kwaainet.pid");
    std::fs::write(
        &start_args,
        serde_json::json!({ "identity_key": flagged }).to_string(),
    )
    .unwrap();

    // No PID file: a stale record from a node that is gone.
    assert_eq!(shown_peer_id(home.path()), default_peer.to_base58());

    // A live process behind the PID file (this test's own).
    std::fs::write(&pid_file, std::process::id().to_string()).unwrap();
    assert_eq!(shown_peer_id(home.path()), flag_peer.to_base58());

    // Live node, no start-args.json: config and default only.
    std::fs::remove_file(&start_args).unwrap();
    assert_eq!(shown_peer_id(home.path()), default_peer.to_base58());
}

// ---------------------------------------------------------------------------
// against a real node
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod running_node {
    use super::*;

    /// Dials nobody, announces nothing, ephemeral ports.
    const SEALED_CONFIG: &str = "\
announce_self: false
initial_peers: []
trusted_relays: []
enable_upnp: false
enable_mdns: false
port: 0
grpc_port: 0
vpk_enabled: false
ollama_manage: false
ollama_port: 1
no_relay: true
decentralized_dht: false
health_monitoring:
  enabled: false
  api_endpoint: http://127.0.0.1:1/
contribute:
  storage: false
  shards: false
  auto_update: false
";

    fn recorded_pid(home: &Path) -> Option<u32> {
        std::fs::read_to_string(home.join("run/kwaainet.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Kills whatever node a test left running, whatever happened.
    struct Reaper<'a> {
        home: &'a Path,
        child: Option<std::process::Child>,
    }

    impl Drop for Reaper<'_> {
        fn drop(&mut self) {
            if let Some(pid) = recorded_pid(self.home).filter(|p| *p != std::process::id()) {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    /// The PeerId the running node reports over gRPC (`p2p info`), once it
    /// answers.
    fn node_peer_id(home: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let o = run(home, &["p2p", "info"]);
            let id = stdout(&o).lines().find_map(|l| {
                l.trim()
                    .strip_prefix("Peer ID:")
                    .map(|s| s.trim().to_string())
            });
            if let Some(id) = id.filter(|id| !id.is_empty() && o.status.success()) {
                return id;
            }
            assert!(
                Instant::now() < deadline,
                "the node never reported a PeerId; last p2p info:\n{}{}\nlog:\n{}",
                stdout(&o),
                stderr(&o),
                std::fs::read_to_string(home.join("logs/test-run-node.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn stop(home: &Path) {
        let _ = run(home, &["stop"]);
    }

    #[test]
    fn identity_show_matches_the_running_node_with_identity_key_in_config() {
        let home = tempfile::tempdir().unwrap();
        let key = home.path().join("keys").join("node.key");
        let want = write_key(&key);
        std::fs::write(
            home.path().join("config.yaml"),
            format!("{SEALED_CONFIG}identity_key: {}\n", key.display()),
        )
        .unwrap();
        std::fs::create_dir_all(home.path().join("logs")).unwrap();
        let log = std::fs::File::create(home.path().join("logs/test-run-node.log")).unwrap();
        use std::os::unix::process::CommandExt;
        let child = cmd(home.path(), &["run-node", "--no-contribute"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .process_group(0)
            .spawn()
            .expect("spawn run-node");
        let _reaper = Reaper {
            home: home.path(),
            child: Some(child),
        };

        let node = node_peer_id(home.path());
        assert_eq!(node, want.to_base58(), "the node did not use identity_key");
        assert_eq!(shown_peer_id(home.path()), node);
        assert!(
            !home.path().join("identity.key").exists(),
            "a default identity.key appeared beside the configured key"
        );
        stop(home.path());
    }

    #[test]
    fn identity_show_matches_a_node_started_with_identity_key_flag() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.yaml"), SEALED_CONFIG).unwrap();
        let key = home.path().join("keys").join("flag.key");
        let want = write_key(&key);
        let _reaper = Reaper {
            home: home.path(),
            child: None,
        };
        let key_arg = key.display().to_string();
        ok(&run(
            home.path(),
            &[
                "start",
                "--daemon",
                "--no-contribute",
                "--identity-key",
                &key_arg,
            ],
        ));

        let node = node_peer_id(home.path());
        assert_eq!(
            node,
            want.to_base58(),
            "the node did not use --identity-key"
        );
        assert_eq!(shown_peer_id(home.path()), node);
        assert!(!home.path().join("identity.key").exists());

        // Once stopped the flag no longer applies, and with no default key
        // there is no identity to show — and still none is created.
        stop(home.path());
        let o = run(home.path(), &["identity", "show"]);
        fails_saying(&o, "this node has no identity yet");
        assert!(!home.path().join("identity.key").exists());
    }
}
