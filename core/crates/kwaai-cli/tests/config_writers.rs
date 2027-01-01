//! Every place outside `kwaai-config` that writes `config.yaml`, by function.
//!
//! The daemon only reads `config.yaml`. Until R13 and R18 it still writes it
//! in two known places, listed in [`DAEMON_WRITES`]; each of those
//! requirements removes its entry along with the write. Every other writer is
//! a command the CLI runs, listed in [`CLI_WRITES`]. A write anywhere else —
//! a new function, or one of these gone — fails the test, so a new writer is
//! a decision someone makes, not one that slips in.
//!
//! The scan reads every `.rs` file under kwaai-cli's and kwaainet's `src/`,
//! without comments, string literals or `#[cfg(test)]` items, and fails if it
//! finds no source or no write at all, so a moved directory cannot turn it
//! into a test that passes by looking at nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// `(file, function, until, what)`: the daemon's own writes.
const DAEMON_WRITES: &[(&str, &str, &str, &str)] = &[
    (
        "kwaai-cli/src/shard_cmd.rs",
        "cmd_shard_serve",
        "R13",
        "the block range the `shard serve` worker assigns or pins",
    ),
    (
        "kwaai-cli/src/rag_cmd.rs",
        "init_kb",
        "R18",
        "the knowledge base list, when the node runs `rag init` for the GUI",
    ),
];

/// `(file, function)`: commands a person runs, each editing its own keys.
const CLI_WRITES: &[(&str, &str)] = &[
    // start (map-chosen model), config set/replace/migrate, health-enable/-disable.
    ("kwaai-cli/src/commands.rs", "run"),
    ("kwaai-cli/src/rag_cmd.rs", "cmd_connect_eve"),
    ("kwaai-cli/src/rag_cmd.rs", "cmd_destroy"),
    ("kwaai-cli/src/storage.rs", "init"),
    ("kwaai-cli/src/storage.rs", "destroy"),
    ("kwaai-cli/src/vpk.rs", "enable"),
    ("kwaai-cli/src/vpk.rs", "disable"),
];

/// Calls that write config.yaml. `self.save()` is excluded: the config's own
/// `save` lives in kwaai-config, so in these crates it is another store's.
const WRITE_CALLS: &[&str] = &[
    ".save()",
    "ops::set(",
    "ops::replace(",
    "migrate::run(",
    "write_atomic(",
    "write_keys(",
    "write_diff(",
];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .to_path_buf()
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

/// `text` with comments and the insides of string and char literals turned
/// into spaces, keeping every byte offset.
fn blank_non_code(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in out.iter_mut().take(to.min(b.len())).skip(from) {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                let end = text[i..].find('\n').map_or(b.len(), |n| i + n);
                blank(&mut out, i, end);
                i = end;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = text[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2);
                blank(&mut out, i, end);
                i = end;
            }
            b'r' if (b.get(i + 1) == Some(&b'"') || b.get(i + 1) == Some(&b'#'))
                && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) =>
            {
                let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                if b.get(i + 1 + hashes) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let start = i + 2 + hashes;
                let close = format!("\"{}", "#".repeat(hashes));
                let end = text[start..].find(&close).map_or(b.len(), |n| start + n);
                blank(&mut out, start, end);
                i = end + close.len();
            }
            b'"' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                blank(&mut out, i + 1, j);
                i = j + 1;
            }
            b'\'' if b.get(i + 1) == Some(&b'\\') => {
                let end = text[i + 2..].find('\'').map_or(b.len(), |n| i + 2 + n);
                blank(&mut out, i + 1, end);
                i = end + 1;
            }
            b'\'' if b.get(i + 2) == Some(&b'\'') => {
                blank(&mut out, i + 1, i + 2);
                i += 3;
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).expect("blanking keeps UTF-8 boundaries of ASCII code")
}

fn match_brace(code: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (k, &c) in code.iter().enumerate().skip(open) {
        if c == b'{' {
            depth += 1;
        } else if c == b'}' {
            depth -= 1;
            if depth == 0 {
                return k;
            }
        }
    }
    code.len()
}

/// The code without `#[cfg(test)]` items.
fn strip_cfg_test(code: &str) -> String {
    let mut out = code.as_bytes().to_vec();
    let bytes = code.as_bytes();
    let mut from = 0;
    while let Some(n) = code[from..].find("#[cfg(test)]") {
        let at = from + n;
        let brace = code[at..].find('{').map(|n| at + n);
        let semi = code[at..].find(';').map(|n| at + n);
        let end = match (brace, semi) {
            (Some(b), Some(s)) if s < b => s,
            (Some(b), _) => match_brace(bytes, b),
            (None, Some(s)) => s,
            (None, None) => bytes.len() - 1,
        };
        for c in out.iter_mut().take(end + 1).skip(at) {
            if *c != b'\n' {
                *c = b' ';
            }
        }
        from = end + 1;
    }
    String::from_utf8(out).expect("ASCII blanking")
}

/// `(start, end, name)` of every function body.
fn functions(code: &str) -> Vec<(usize, usize, String)> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(n) = code[from..].find("fn ") {
        let at = from + n;
        from = at + 3;
        if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
            continue;
        }
        let name: String = code[at + 3..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let brace = code[at..].find('{').map(|n| at + n);
        let semi = code[at..].find(';').map(|n| at + n);
        let Some(brace) = brace else { continue };
        if semi.is_some_and(|s| s < brace) {
            continue;
        }
        out.push((at, match_brace(bytes, brace), name));
    }
    out
}

/// Every `(file, enclosing function)` with a config write in it.
fn writers() -> BTreeSet<(String, String)> {
    let crates = crates_dir();
    let mut files = Vec::new();
    for krate in ["kwaai-cli", "kwaainet"] {
        rust_files(&crates.join(krate).join("src"), &mut files);
    }
    assert!(files.len() > 20, "found only {} source files", files.len());
    let mut found = BTreeSet::new();
    for path in files {
        let rel = path
            .strip_prefix(&crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(&path).unwrap();
        let code = strip_cfg_test(&blank_non_code(&text));
        let fns = functions(&code);
        for call in WRITE_CALLS {
            for (at, _) in code.match_indices(call) {
                if *call == ".save()" && code[..at].ends_with("self") {
                    continue;
                }
                let enclosing = fns
                    .iter()
                    .filter(|(s, e, _)| *s <= at && at <= *e)
                    .min_by_key(|(s, e, _)| e - s)
                    .map(|(_, _, n)| n.clone())
                    .unwrap_or_else(|| "<no function>".into());
                found.insert((rel.clone(), enclosing));
            }
        }
    }
    found
}

#[test]
fn config_yaml_is_written_only_where_listed() {
    let found = writers();
    assert!(
        !found.is_empty(),
        "the scan found no writer at all; it is broken"
    );
    let listed: BTreeSet<(String, String)> = DAEMON_WRITES
        .iter()
        .map(|(f, n, _, _)| (f.to_string(), n.to_string()))
        .chain(
            CLI_WRITES
                .iter()
                .map(|(f, n)| (f.to_string(), n.to_string())),
        )
        .collect();
    let unlisted: Vec<_> = found.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "config.yaml is written from functions in neither list: {unlisted:?}\n\
         The daemon only reads config.yaml (state it produces has its own file); \
         a command that edits it goes in CLI_WRITES."
    );
    let gone: Vec<_> = listed.difference(&found).collect();
    assert!(
        gone.is_empty(),
        "listed writers that no longer write config.yaml: {gone:?} — remove their entries \
         (R13 and R18 each remove one from DAEMON_WRITES)"
    );
}

/// The daemon's writes are exactly the two known ones, so a third cannot be
/// added by editing the list without this line changing too.
#[test]
fn the_daemon_writes_config_yaml_in_two_known_places() {
    let until: Vec<_> = DAEMON_WRITES.iter().map(|(_, _, r, _)| *r).collect();
    assert_eq!(until, ["R13", "R18"]);
}
