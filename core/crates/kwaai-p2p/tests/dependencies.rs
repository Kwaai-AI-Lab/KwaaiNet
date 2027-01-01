//! What this crate may and may not pull in.
//!
//! * Without the `grpc` feature there is no tonic anywhere in its tree; with
//!   it, there is (the positive control, so a `cargo tree` that printed
//!   nothing cannot pass).
//! * It never depends on `kwaai-rpc`: start-up wraps the `Network` service
//!   and hands it to the server, so the transport stays out of this crate.
//! * It never depends on `kwaai-config`: start-up hands it its settings and
//!   file paths. This crate is published to crates.io and that one is not.
//! * No other workspace crate depends on `kwaai-hivemind-dht`; they reach the
//!   DHT wire types through `kwaai_p2p::hivemind`.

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
        "kwaai-p2p",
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
        Some("kwaai-p2p"),
        "{text}"
    );
    names
}

fn tonic_crates(names: &[String]) -> Vec<&String> {
    names.iter().filter(|n| n.starts_with("tonic")).collect()
}

#[test]
fn no_tonic_without_the_grpc_feature() {
    let without = tree(&[]);
    assert!(
        tonic_crates(&without).is_empty(),
        "kwaai-p2p pulls in tonic without `grpc`: {:?}",
        tonic_crates(&without)
    );
    // Positive control: the same query does see tonic when it is there.
    let with = tree(&["--features", "grpc"]);
    for must in ["tonic", "tonic-types", "tonic-build"] {
        assert!(
            with.iter().any(|n| n == must),
            "the tree with `grpc` has no {must}: the check cannot see tonic"
        );
    }
}

#[test]
fn kwaai_p2p_never_depends_on_the_transport_or_config() {
    for features in [&[][..], &["--features", "grpc"][..]] {
        let names = tree(features);
        for banned in ["kwaai-rpc", "kwaai-config"] {
            assert!(
                !names.iter().any(|n| n == banned),
                "kwaai-p2p {features:?} depends on {banned}"
            );
        }
        // Positive control: a crate it does depend on is seen.
        assert!(names.iter().any(|n| n == "libp2p"), "{names:?}");
    }
}

#[test]
fn only_kwaai_p2p_depends_on_the_hivemind_crate() {
    let meta: serde_json::Value = serde_json::from_str(&cargo(&[
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ]))
    .expect("metadata is JSON");
    let mut dependents = Vec::new();
    for package in meta["packages"].as_array().expect("packages") {
        let name = package["name"].as_str().unwrap();
        if package["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "kwaai-hivemind-dht")
        {
            dependents.push(name.to_owned());
        }
    }
    assert_eq!(
        dependents,
        ["kwaai-p2p"],
        "use kwaai_p2p::hivemind instead of depending on kwaai-hivemind-dht"
    );
}
