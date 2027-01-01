//! `kwaai-daemon` knows no domain: of the workspace's own crates it depends
//! on `kwaai-config` alone, and never on `kwaai-rpc`. Which workers a node
//! runs is the start-up code's to say; the Daemon service is handed to the
//! transport by start-up, and commands hand its client a channel.
//!
//! Read from `cargo metadata`, so a dependency added under any table or
//! target (`[target.'cfg(unix)'.dependencies]`, build or dev) is seen. A
//! positive control makes a scan that reads nothing fail instead of passing.

use std::collections::BTreeSet;

/// The workspace crates `kwaai-daemon` may depend on, in any table.
const ALLOWED: &[&str] = &["kwaai-config"];

fn metadata() -> serde_json::Value {
    let out = std::process::Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("running cargo metadata");
    assert!(
        out.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("metadata is JSON")
}

#[test]
fn kwaai_daemon_depends_on_no_kwaainet_crate_but_kwaai_config() {
    let meta = metadata();
    let packages = meta["packages"].as_array().expect("packages");

    // With --no-deps, `packages` is exactly the workspace's own crates.
    let ours: BTreeSet<&str> = packages
        .iter()
        .map(|p| p["name"].as_str().expect("package name"))
        .collect();
    for known in ["kwaai-daemon", "kwaai-config", "kwaai-rpc", "kwaainet"] {
        assert!(
            ours.contains(known),
            "the workspace list lacks {known}: {ours:?}"
        );
    }

    let daemon = packages
        .iter()
        .find(|p| p["name"] == "kwaai-daemon")
        .expect("kwaai-daemon in the workspace");
    let deps: Vec<(String, String)> = daemon["dependencies"]
        .as_array()
        .expect("dependencies")
        .iter()
        .map(|d| {
            (
                d["name"].as_str().unwrap().to_owned(),
                d["kind"].as_str().unwrap_or("normal").to_owned(),
            )
        })
        .collect();

    // The positive control: the one allowed dependency, and a third-party
    // one, are both seen.
    for must in ["kwaai-config", "tonic"] {
        assert!(
            deps.iter().any(|(n, _)| n == must),
            "the scan did not see kwaai-daemon depend on {must}: {deps:?}"
        );
    }

    let problems: Vec<String> = deps
        .iter()
        .filter(|(name, _)| {
            // A workspace crate, or anything named like one (a path crate
            // outside the workspace would not be in `ours`).
            (ours.contains(name.as_str()) || name.starts_with("kwaai"))
                && !ALLOWED.contains(&name.as_str())
        })
        .map(|(name, kind)| format!("{name} ({kind})"))
        .collect();
    assert!(
        problems.is_empty(),
        "kwaai-daemon depends on KwaaiNet crates other than kwaai-config: {problems:?}. \
         Move the code that needs them to start-up (kwaainet) or the command line \
         (kwaai-cli), and hand it to the daemon through a trait such as `Workers`."
    );
}
