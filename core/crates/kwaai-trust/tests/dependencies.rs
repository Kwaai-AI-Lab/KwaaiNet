//! What this crate may and may not pull in.
//!
//! * It depends on no other KwaaiNet crate, with or without `grpc`: the node
//!   key and the home directory are passed in, and start-up wraps the `Trust`
//!   service and hands it to the transport.
//! * Without the `grpc` feature there is no tonic anywhere in its tree; with
//!   it, there is (the positive control, so a `cargo tree` that printed
//!   nothing cannot pass).

use std::process::Command;

fn cargo(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("running cargo");
    assert!(
        out.status.success(),
        "cargo {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("cargo prints UTF-8")
}

/// The crate names in this crate's normal and build dependency tree.
fn tree(features: &[&str]) -> Vec<String> {
    let mut args = vec![
        "tree",
        "-p",
        "kwaai-trust",
        "-e",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{p}",
        "--offline",
    ];
    args.extend_from_slice(features);
    let text = cargo(&args);
    let names: Vec<String> = text
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    // A tree that lost its root read nothing at all.
    assert_eq!(
        names.first().map(String::as_str),
        Some("kwaai-trust"),
        "{text}"
    );
    names
}

/// Every package in the workspace: what "a KwaaiNet crate" means.
fn workspace_crates() -> Vec<String> {
    let meta: serde_json::Value = serde_json::from_str(&cargo(&[
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ]))
    .expect("metadata is JSON");
    meta["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn kwaai_trust_depends_on_no_other_kwaainet_crate() {
    let ours = workspace_crates();
    // Positive control: the list holds this crate and the ones it must avoid.
    for must in ["kwaai-trust", "kwaai-p2p", "kwaai-rpc", "kwaai-config"] {
        assert!(ours.iter().any(|n| n == must), "no {must} in {ours:?}");
    }
    for features in [&[][..], &["--features", "grpc"][..]] {
        let names = tree(features);
        let found: Vec<&String> = names[1..].iter().filter(|n| ours.contains(n)).collect();
        assert!(
            found.is_empty(),
            "kwaai-trust {features:?} depends on KwaaiNet crates: {found:?}"
        );
        // Positive control: a crate it does depend on is seen.
        assert!(names.iter().any(|n| n == "libp2p"), "{names:?}");
    }
}

#[test]
fn no_tonic_without_the_grpc_feature() {
    let tonic = |names: &[String]| -> Vec<String> {
        names
            .iter()
            .filter(|n| n.starts_with("tonic"))
            .cloned()
            .collect()
    };
    let without = tree(&[]);
    assert!(
        tonic(&without).is_empty(),
        "kwaai-trust pulls in tonic without `grpc`: {:?}",
        tonic(&without)
    );
    let with = tree(&["--features", "grpc"]);
    for must in ["tonic", "tonic-types", "tonic-build"] {
        assert!(
            with.iter().any(|n| n == must),
            "the tree with `grpc` has no {must}: the check cannot see tonic"
        );
    }
}
