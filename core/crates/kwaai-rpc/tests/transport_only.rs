//! `kwaai-rpc` is transport only: it knows no domain, and no domain knows it.
//!
//! Two checks, each with a positive control so a scan that reads nothing
//! fails instead of passing:
//!
//! * no domain's name appears anywhere in this crate's Rust sources, comments
//!   included. The exception is `proto/kwaai.proto`, the old `Session` file,
//!   which is not Rust and is not scanned; the code that answers it lives in
//!   `kwaainet`.
//! * no workspace crate depends on `kwaai-rpc` except the command line
//!   (`kwaai-cli`), start-up (`kwaainet`) and tests.

use std::path::{Path, PathBuf};

/// Words that name a domain, matched case-insensitively as whole words or as
/// the first part of a crate or module name (`shard_cmd`, `kwaai-storage`).
const DOMAIN_WORDS: &[&str] = &[
    "shard",
    "shards",
    "storage",
    "rag",
    "inference",
    "ollama",
    "trust",
    "reputation",
    "knowledge",
    "embedding",
    "embeddings",
    "vpk",
    "llama",
    "hivemind",
    "dht",
    "p2p",
    "libp2p",
    "provenance",
    "tenant",
    "vector",
];

/// Names that contain a domain word but are someone else's: the Windows API's
/// `Win32::Storage` module.
const NOT_OURS: &[&str] = &["Win32::Storage", "Win32_Storage"];

/// Files exempt from the scan: this one lists the words, and
/// `proto_roundtrip.rs` pins the wire tags of `kwaai.proto`, the old
/// `Session` file that is the one sanctioned exception.
const EXEMPT: &[&str] = &["transport_only.rs", "proto_roundtrip.rs"];

/// Crates allowed to depend on `kwaai-rpc` as a normal dependency. Any crate
/// may take it as a dev-dependency, for tests.
const ALLOWED_DEPENDENTS: &[&str] = &["kwaai-cli", "kwaainet", "kwaai-network-tests"];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("reading {dir:?}: {e}")) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every `(line number, word)` in `text` that names a domain.
fn domain_words(text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let mut line = line.to_owned();
        for name in NOT_OURS {
            line = line.replace(name, "");
        }
        let lower = line.to_ascii_lowercase();
        for word in lower.split(|c: char| !(c.is_ascii_alphanumeric())) {
            if DOMAIN_WORDS.contains(&word) {
                found.push((n + 1, word.to_owned()));
            }
        }
    }
    found
}

#[test]
fn the_matcher_finds_domain_names() {
    // The positive control for the scan below.
    let hits = domain_words("use kwaai_shard::grpc;\n// talks to Ollama\nlet x = rag_cmd::run();");
    let words: Vec<&str> = hits.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(words, ["shard", "ollama", "rag"], "{hits:?}");
    // Words that merely contain one are not hits, and the Windows API's own
    // module names are not ours.
    assert_eq!(
        domain_words("let storage_dir = fragment; // dragging, untrusted").len(),
        1
    );
    assert!(domain_words("use windows_sys::Win32::Storage::FileSystem;").is_empty());
}

#[test]
fn no_domain_is_named_in_the_rust_sources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    rust_files(&root.join("tests"), &mut files);
    files.push(root.join("build.rs"));

    let names: Vec<String> = files
        .iter()
        .map(|f| f.strip_prefix(root).unwrap().display().to_string())
        .collect();
    for expected in [
        "src/lib.rs",
        "src/server.rs",
        "src/client.rs",
        "src/net.rs",
        "src/auth.rs",
    ] {
        assert!(
            names.iter().any(|n| n.replace('\\', "/") == expected),
            "scan missed {expected}: {names:?}"
        );
    }

    let mut problems = Vec::new();
    for file in &files {
        if EXEMPT.iter().any(|e| file.ends_with(e)) {
            continue;
        }
        let text = std::fs::read_to_string(file).unwrap();
        for (line, word) in domain_words(&text) {
            problems.push(format!("{}:{line}: {word}", file.display()));
        }
    }
    assert!(
        problems.is_empty(),
        "kwaai-rpc names a domain; move that code to the domain or to start-up:\n{}",
        problems.join("\n")
    );
}

#[test]
fn only_the_command_line_start_up_and_tests_depend_on_kwaai_rpc() {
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
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).expect("metadata is JSON");

    let mut dependents = Vec::new();
    let mut problems = Vec::new();
    for package in meta["packages"].as_array().expect("packages") {
        let name = package["name"].as_str().unwrap();
        for dep in package["dependencies"].as_array().unwrap() {
            if dep["name"] != "kwaai-rpc" {
                continue;
            }
            let dev = dep["kind"] == "dev";
            dependents.push(name.to_owned());
            if !dev && !ALLOWED_DEPENDENTS.contains(&name) {
                problems.push(name.to_owned());
            }
        }
    }
    // The positive control: the two crates that must depend on it are seen.
    for must in ["kwaai-cli", "kwaainet"] {
        assert!(
            dependents.iter().any(|d| d == must),
            "the scan did not see {must} depend on kwaai-rpc: {dependents:?}"
        );
    }
    assert!(
        problems.is_empty(),
        "these crates depend on kwaai-rpc, which only the command line, start-up \
         and tests may: {problems:?}"
    );
}
