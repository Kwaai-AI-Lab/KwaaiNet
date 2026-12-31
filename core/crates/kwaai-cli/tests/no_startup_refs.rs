//! kwaai-cli must not reach up into start-up.
//!
//! The `kwaainet` package depends on this one: it holds the binary, `main.rs`,
//! and the code that runs the node (`node.rs`, `node_native.rs`). A path back
//! from here would be a dependency cycle cargo refuses, or a copy of start-up
//! code smuggled in by `#[path]` or `include!`, which cargo does not notice.
//! What start-up has to give the commands, it passes in (`commands::RunNode`).
//!
//! The scan reads this crate's `Cargo.toml`, `build.rs` and every `.rs` file
//! under `src/`. It fails if it finds no source to read, so a moved directory
//! cannot turn it into a test that passes by looking at nothing.

use std::path::{Path, PathBuf};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// The code on a line, without a trailing `//` comment. A `//` inside a string
/// literal (an even number of quotes before it means we are outside one) is
/// kept.
fn code_part(line: &str) -> &str {
    let mut from = 0;
    while let Some(i) = line[from..].find("//") {
        let at = from + i;
        if line[..at].matches('"').count().is_multiple_of(2) {
            return &line[..at];
        }
        from = at + 2;
    }
    line
}

/// A word starts at `at` in `s`: the byte before it is not part of an identifier.
fn word_at(s: &str, at: usize) -> bool {
    at == 0 || !s[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_')
}

fn names_word(s: &str, word: &str) -> bool {
    s.match_indices(word).any(|(at, _)| {
        let end = at + word.len();
        word_at(s, at) && !s[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
    })
}

/// What a line of Rust must not contain. Comments are prose and may mention
/// the files; a doc link is resolved by rustdoc, so it is checked in full.
fn rust_violations(line: &str) -> Vec<&'static str> {
    let code = code_part(line);
    let mut found = Vec::new();
    if code
        .match_indices("kwaainet::")
        .any(|(at, _)| word_at(code, at))
    {
        found.push("a `kwaainet::` path");
    }
    if code.contains("extern crate kwaainet") {
        found.push("`extern crate kwaainet`");
    }
    let trimmed = code.trim_start();
    let decl = trimmed
        .strip_prefix("pub ")
        .or_else(|| trimmed.strip_prefix("pub(crate) "))
        .unwrap_or(trimmed);
    if let Some(rest) = decl.strip_prefix("mod ") {
        let name = rest.trim_end_matches([';', '{', ' ']).trim();
        if name == "node" || name == "node_native" {
            found.push("a `mod node` / `mod node_native` declaration");
        }
    }
    if code.contains("#[path") {
        found.push("a `#[path]` attribute");
    }
    if ["include!", "include_str!", "include_bytes!"]
        .iter()
        .any(|m| code.contains(m))
        && (code.contains("node.rs") || code.contains("node_native") || code.contains("kwaainet/"))
    {
        found.push("an `include!` of start-up code");
    }
    if names_word(code, "node_native") {
        found.push("the `node_native` module");
    }
    for path in ["crate::node::", "super::node::", "crate::node_native"] {
        if line.contains(path) {
            found.push("a path into start-up's modules");
        }
    }
    found
}

/// Whether a `Cargo.toml` line inside a dependency table names the `kwaainet`
/// package, by key, by `package = "kwaainet"`, or by its path.
fn manifest_violation(line: &str) -> bool {
    let line = line.split('#').next().unwrap_or("").trim();
    let key = line.split('=').next().unwrap_or("").trim();
    key == "kwaainet"
        || key == "\"kwaainet\""
        || line.replace(' ', "").contains("package=\"kwaainet\"")
        || line.contains("crates/kwaainet\"")
        || line.contains("../kwaainet\"")
}

fn manifest_violations(toml: &str) -> Vec<String> {
    let mut in_deps = false;
    let mut found = Vec::new();
    for (n, line) in toml.lines().enumerate() {
        let t = line.trim();
        if t.starts_with('[') {
            in_deps = t.contains("dependencies");
            // `[dependencies.kwaainet]` names it in the header itself.
            if in_deps && (t.contains(".kwaainet]") || t.contains(".\"kwaainet\"]")) {
                found.push(format!("Cargo.toml:{}: {t}", n + 1));
            }
            continue;
        }
        if in_deps && manifest_violation(line) {
            found.push(format!("Cargo.toml:{}: {t}", n + 1));
        }
    }
    found
}

#[test]
fn kwaai_cli_does_not_name_kwaainet_or_its_node_files() {
    let dir = crate_dir();

    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).expect("read Cargo.toml");
    assert!(
        manifest.contains("name = \"kwaai-cli\""),
        "scanned the wrong Cargo.toml: {}",
        dir.display()
    );
    let mut problems = manifest_violations(&manifest);

    let mut files = Vec::new();
    rust_files(&dir.join("src"), &mut files);
    // Fail loudly rather than pass on an empty scan.
    assert!(
        files.len() > 20,
        "found only {} .rs files under {}; the scan is not reading this crate",
        files.len(),
        dir.join("src").display()
    );
    for must in ["lib.rs", "commands.rs"] {
        assert!(
            files.iter().any(|f| f.ends_with(must)),
            "src/{must} was not scanned"
        );
    }
    for gone in ["node.rs", "node_native.rs", "main.rs"] {
        if dir.join("src").join(gone).exists() {
            problems.push(format!(
                "src/{gone} exists; it belongs to the kwaainet package"
            ));
        }
    }
    let build = dir.join("build.rs");
    if build.exists() {
        files.push(build);
    }

    let mut lines = 0usize;
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read source");
        let rel = file
            .strip_prefix(&dir)
            .unwrap_or(file)
            .display()
            .to_string();
        for (n, line) in text.lines().enumerate() {
            lines += 1;
            for what in rust_violations(line) {
                problems.push(format!("{rel}:{}: {what}: {}", n + 1, line.trim()));
            }
        }
    }
    assert!(lines > 10_000, "read only {lines} lines of source");

    assert!(
        problems.is_empty(),
        "kwaai-cli refers to start-up code, which lives in the kwaainet package \
         and must be passed in instead:\n  {}",
        problems.join("\n  ")
    );
}

/// The checks themselves catch what they claim to: each of these lines is a
/// violation, and each of the ones after is not.
#[test]
fn the_checks_catch_the_forms_they_name() {
    for bad in [
        "use kwaainet::node::run_node;",
        "    let x = ::kwaainet::thing();",
        "extern crate kwaainet;",
        "mod node;",
        "pub mod node_native;",
        "#[path = \"../../kwaainet/src/node.rs\"]",
        "include!(\"../../kwaainet/src/node_native.rs\");",
        "    crate::node_native::run_native_node(&cfg).await",
        "/// see [`crate::node_native::NativeNode::announce`]",
        "    crate::node::run_node(&cfg, &o).await",
    ] {
        assert!(!rust_violations(bad).is_empty(), "missed: {bad}");
    }
    for fine in [
        "// registered at startup (`node.rs`, `node_native.rs`)",
        "let dir = home.join(\".kwaainet\");",
        "use crate::cli::{Command, StartOverrides};",
        "println!(\"kwaainet: {x}\"); // kwaainet::foo in a comment",
        "let hosts_node = true;",
        "mod nodes;",
    ] {
        assert!(rust_violations(fine).is_empty(), "flagged: {fine}");
    }

    let bad_manifest = "[package]\nname = \"kwaai-cli\"\nkeywords = [\"kwaainet\"]\n\
                        [dependencies]\nkwaainet = { path = \"../kwaainet\" }\n";
    assert_eq!(manifest_violations(bad_manifest).len(), 1);
    let renamed = "[dev-dependencies]\nstartup = { package = \"kwaainet\", path = \"x\" }\n";
    assert_eq!(manifest_violations(renamed).len(), 1);
    let table = "[target.'cfg(unix)'.dependencies.kwaainet]\npath = \"../kwaainet\"\n";
    assert!(!manifest_violations(table).is_empty());
    let clean = "[package]\nname = \"kwaai-cli\"\nkeywords = [\"kwaainet\"]\n\
                 [dependencies]\nkwaai-p2p = { workspace = true }\n";
    assert!(manifest_violations(clean).is_empty());
}
