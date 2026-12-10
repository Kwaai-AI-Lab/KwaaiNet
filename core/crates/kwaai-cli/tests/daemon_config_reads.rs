//! The running node reads `config.yaml` once, at start-up, and replaces its
//! snapshot only through `ConfigHandle::reload`. Nothing the daemon runs may
//! read the file behind the snapshot's back — a mid-write or corrupt file
//! would break live gRPC runs, and keys would change without a reload.
//!
//! This test enforces that from the source. It builds a name-resolved call
//! graph of the `kwaainet` crate, walks it from every daemon entry point
//! ([`DAEMON_ROOTS`]), and fails if the walk reaches a function that reads the
//! config file. A *config reader* is recognised by what it does, not by name:
//!
//! - any function whose body names `config_file()` at all — reading it, or
//!   handing the path to some other function that reads it — which covers
//!   `KwaaiNetConfig::load_or_create`, `peek_log_level` and anything written
//!   after them; and
//! - any function in `config_handle` that opens a file (`read_to_string`,
//!   `fs::read`, `File::open`): the handle holds the path, so its own reader
//!   never names `config_file()`.
//!
//! The graph deliberately over-approximates (a method call `.foo(` may resolve
//! to every `foo` with a `self` receiver in the crate), so a false positive is
//! possible and a false negative needs dynamic dispatch or a function passed
//! by bare name. The traversal stops at [`ALLOWED_READERS`], the only
//! sanctioned readers inside the daemon.
//!
//! The scanner checks itself: [`the_scanner_finds_a_planted_reader`] runs it
//! on a synthetic crate with readers reached through a method call, a path
//! handed to a helper, and a new `ConfigHandle` method that bypasses the
//! allowed ones, so a scanner that matches nothing fails instead of passing.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// Daemon entry points: `(module, function)`, where `*` means every
/// function in the module. `grpc_server` is the acceptance boundary; the rest
/// is the code `run-node` runs in-process.
const DAEMON_ROOTS: &[(&str, &str)] = &[
    ("grpc_server", "*"),
    ("node", "run_node"),
    ("node_native", "run_native_node"),
    ("supervisor", "*"),
];

/// Functions allowed to read `config.yaml` inside the daemon: `(impl type,
/// function)`. The walk does not descend into them. Each one validates the
/// file and leaves the snapshot untouched when it does not.
const ALLOWED_READERS: &[(&str, &str)] = &[
    // The explicit, validated reload.
    ("ConfigHandle", "reload"),
    // Write-through for the daemon's own config writer (RAG KB creation):
    // read-modify-write of the file, so other writers' edits are kept.
    ("ConfigHandle", "persist_with"),
    // The announce loop's pre-existing SIGHUP / re-announce contract: the
    // block range `shard serve` writes, and the two keys the tick re-read.
    ("ConfigHandle", "refresh_announce_keys"),
    // Names `config_file()` to record where the above read; reads nothing.
    ("ConfigHandle", "new"),
];

/// Functions that name `config_file()` only to *write* it, so are not
/// readers: `(impl type, function)`. `KwaaiNetConfig::save` is here because
/// every `.save()` call in the crate (reputation store, peer cache, ...)
/// resolves to it under the name-based graph; counting it would flag each.
const WRITE_ONLY: &[(&str, &str)] = &[("KwaaiNetConfig", "save")];

#[test]
fn nothing_the_daemon_runs_reads_config_yaml() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = read_tree(&src);
    assert!(
        files.len() > 20,
        "read only {} source files from {} — the scanner is not looking at the crate",
        files.len(),
        src.display()
    );
    let graph = Graph::build(&files);
    // Positive controls on the real crate: the readers and roots exist, so an
    // empty result below means "unreachable", not "never looked".
    assert!(
        graph.fns.iter().any(|f| f.name == "load_or_create"
            && f.impl_type.as_deref() == Some("KwaaiNetConfig")
            && f.reads_config),
        "KwaaiNetConfig::load_or_create was not recognised as a config reader"
    );
    for (m, f) in DAEMON_ROOTS {
        assert!(
            graph
                .fns
                .iter()
                .any(|d| d.module == *m && (*f == "*" || d.name == *f)),
            "daemon root {m}::{f} not found — update DAEMON_ROOTS"
        );
    }
    for (t, f) in ALLOWED_READERS.iter().chain(WRITE_ONLY) {
        assert!(
            graph
                .fns
                .iter()
                .any(|d| d.impl_type.as_deref() == Some(*t) && d.name == *f),
            "{t}::{f} not found — update ALLOWED_READERS / WRITE_ONLY"
        );
    }

    // The walk must actually get into the code this test exists to police:
    // the ShardRun and RAG paths, the announce loop, and the allowed readers'
    // callers. A resolver regression that stops at the roots would otherwise
    // pass with nothing reachable.
    let reached = graph.reachable(DAEMON_ROOTS, ALLOWED_READERS);
    for want in [
        "shard_cmd::run_streaming_inner",
        "shard_cmd::discover_chain_with",
        "shard_cmd::refresh_circuit_addrs",
        "rag_cmd::init_kb_with",
        "rag_cmd::rag_config_for",
        "peers_view::bootstrap_peer_ids_from",
        "node_native::reload_block_range",
        "node_native::refresh_server_info",
        "config::KwaaiNetConfig::announce_state_for",
    ] {
        assert!(
            reached.contains(want),
            "the walk from the daemon roots never reached {want}; reached {} functions",
            reached.len()
        );
    }

    let violations = graph.reachable_readers(DAEMON_ROOTS, ALLOWED_READERS);
    assert!(
        violations.is_empty(),
        "config.yaml is read from code the daemon runs. Take config from the \
         ConfigHandle snapshot instead (see docs/CONFIG_RELOAD.md).\n\n{}",
        violations.join("\n")
    );
}

#[test]
fn the_scanner_finds_a_planted_reader() {
    let config = r#"
        pub fn config_file() -> PathBuf { kwaainet_dir().join("config.yaml") }
        impl KwaaiNetConfig {
            pub fn load_or_create() -> Result<Self> {
                let t = std::fs::read_to_string(config_file())?; // "}"
                from_yaml(&t)
            }
            pub fn reloaded(&self) -> Self { Self::load_or_create().unwrap() }
        }
    "#;
    let config_handle = r#"
        impl ConfigHandle {
            pub fn new() -> Self { Self { path: crate::config::config_file() } }
            fn read_validated(&self) -> String { std::fs::read_to_string(&self.path).unwrap() }
            pub fn reload(&self) { let _ = self.read_validated(); }
            pub fn peek(&self) -> String { self.read_validated() }
        }
    "#;
    let helper = r#"
        pub fn via_method(c: &KwaaiNetConfig) { let _ = c.reloaded(); }
        pub fn read_path(p: &Path) { let _ = std::fs::read_to_string(p); }
        pub fn clean(c: &KwaaiNetConfig) { let s = 'x'; let _l: &'static str = "{"; }
        #[cfg(test)]
        mod tests { fn t() { let _ = KwaaiNetConfig::load_or_create(); } }
    "#;
    let grpc = r#"
        fn a(h: &ConfigHandle) { h.reload(); crate::helper::clean(&c); }
        fn b(c: &KwaaiNetConfig) { crate::helper::via_method(c); }
        fn c() { let p = crate::config::config_file(); crate::helper::read_path(&p); }
        fn d(h: &ConfigHandle) { let _ = h.peek(); }
    "#;
    let files = |grpc: &str| -> Vec<(String, String)> {
        [
            ("config", config),
            ("config_handle", config_handle),
            ("helper", helper),
            ("grpc_server", grpc),
        ]
        .iter()
        .map(|(m, t)| (m.to_string(), t.to_string()))
        .collect()
    };

    let v = Graph::build(&files(grpc)).reachable_readers(&[("grpc_server", "*")], ALLOWED_READERS);
    // Through a method call, a path handed to a helper, and a new handle
    // method that skips the allowed ones.
    let planted = [
        ("grpc_server::b", "config::KwaaiNetConfig::load_or_create"),
        ("grpc_server::c", "grpc_server::c"),
        (
            "grpc_server::d",
            "config_handle::ConfigHandle::read_validated",
        ),
    ];
    assert_eq!(
        v.len(),
        planted.len(),
        "expected the planted violations, got {v:#?}"
    );
    for (root, reader) in planted {
        assert!(
            v.iter()
                .any(|chain| chain.contains(root) && chain.ends_with(reader)),
            "missed the reader planted in {root} ({reader}): {v:#?}"
        );
    }

    // `a` alone — reload is allowed, `clean` reads nothing, the test module
    // is not compiled into the daemon — is clean.
    let a_only = "fn a(h: &ConfigHandle) { h.reload(); crate::helper::clean(&c); }";
    let v =
        Graph::build(&files(a_only)).reachable_readers(&[("grpc_server", "*")], ALLOWED_READERS);
    assert!(v.is_empty(), "false positive: {v:#?}");
}

// ---------------------------------------------------------------------------
// Source loading
// ---------------------------------------------------------------------------

/// Every `.rs` file under `dir` as `(module name, source)`. A `mod.rs` is
/// named after its directory.
fn read_tree(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries =
            std::fs::read_dir(&d).unwrap_or_else(|e| panic!("reading {}: {e}", d.display()));
        for entry in entries {
            let p = entry.expect("dir entry").path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "rs") {
                let stem = p.file_stem().unwrap().to_string_lossy().to_string();
                let module = if stem == "mod" {
                    p.parent()
                        .and_then(|q| q.file_name())
                        .unwrap()
                        .to_string_lossy()
                        .to_string()
                } else {
                    stem
                };
                let text = std::fs::read_to_string(&p)
                    .unwrap_or_else(|e| panic!("reading {}: {e}", p.display()));
                out.push((module, text));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Lexing: blank out comments and literals so braces and names are real code
// ---------------------------------------------------------------------------

fn strip(src: &str) -> Vec<char> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::with_capacity(c.len());
    let mut i = 0;
    let n = c.len();
    let at = |i: usize| -> char {
        if i < n {
            c[i]
        } else {
            '\0'
        }
    };
    while i < n {
        let ch = c[i];
        // Line comment.
        if ch == '/' && at(i + 1) == '/' {
            while i < n && c[i] != '\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        // Block comment (nested).
        if ch == '/' && at(i + 1) == '*' {
            let mut depth = 0;
            while i < n {
                if c[i] == '/' && at(i + 1) == '*' {
                    depth += 1;
                    out.extend([' ', ' ']);
                    i += 2;
                } else if c[i] == '*' && at(i + 1) == '/' {
                    depth -= 1;
                    out.extend([' ', ' ']);
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push(if c[i] == '\n' { '\n' } else { ' ' });
                    i += 1;
                }
            }
            continue;
        }
        let prev_ident = i > 0 && (c[i - 1].is_alphanumeric() || c[i - 1] == '_');
        // Raw strings: r"..", r#".."#, br#".."#.
        if !prev_ident && (ch == 'r' || (ch == 'b' && at(i + 1) == 'r')) {
            let mut j = if ch == 'b' { i + 2 } else { i + 1 };
            let mut hashes = 0;
            while at(j) == '#' {
                hashes += 1;
                j += 1;
            }
            if at(j) == '"' {
                j += 1;
                loop {
                    if j >= n {
                        break;
                    }
                    if c[j] == '"' && (0..hashes).all(|k| at(j + 1 + k) == '#') {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                out.extend(std::iter::repeat_n(' ', j - i));
                i = j;
                continue;
            }
        }
        // Strings (and b"..").
        if ch == '"' {
            let mut j = i + 1;
            while j < n && c[j] != '"' {
                if c[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            j = (j + 1).min(n);
            out.extend(std::iter::repeat_n(' ', j - i));
            i = j;
            continue;
        }
        // Char literal vs lifetime.
        if ch == '\'' {
            if at(i + 1) == '\\' {
                let mut j = i + 2;
                while j < n && c[j] != '\'' {
                    j += 1;
                }
                j = (j + 1).min(n);
                out.extend(std::iter::repeat_n(' ', j - i));
                i = j;
                continue;
            }
            if at(i + 2) == '\'' {
                out.extend([' ', ' ', ' ']);
                i += 3;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Index of the `}` matching the `{` at `open`.
fn match_brace(c: &[char], open: usize) -> usize {
    let mut depth = 0usize;
    for (k, &ch) in c.iter().enumerate().skip(open) {
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return k;
            }
        }
    }
    c.len().saturating_sub(1)
}

/// Blank out every item gated by an attribute containing `test` inside
/// `#[cfg(...)]` (`#[cfg(test)]`, `#[cfg(all(test, ..))]`).
fn drop_test_items(c: &mut [char]) {
    let s: String = c.iter().collect();
    let mut starts = Vec::new();
    let mut from = 0;
    while let Some(p) = s[from..].find("#[cfg(") {
        let at = from + p;
        let end = s[at..].find(']').map(|e| at + e).unwrap_or(s.len());
        let attr = &s[at..end];
        if attr
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
            .any(|w| w == "test")
            && !attr.contains("not(test")
        {
            starts.push((at, end));
        }
        from = end.max(at + 1);
    }
    // `s` is char-indexed only if ASCII; map byte offsets to char offsets.
    let byte_to_char: HashMap<usize, usize> = s
        .char_indices()
        .enumerate()
        .map(|(ci, (b, _))| (b, ci))
        .collect();
    for (b_at, b_end) in starts {
        let (Some(&at), Some(&end)) = (byte_to_char.get(&b_at), byte_to_char.get(&b_end)) else {
            continue;
        };
        let mut k = end + 1;
        while k < c.len() && c[k] != '{' && c[k] != ';' {
            k += 1;
        }
        let stop = if k < c.len() && c[k] == '{' {
            match_brace(c, k)
        } else {
            k
        };
        let upto = (stop + 1).min(c.len());
        for ch in c.iter_mut().take(upto).skip(at) {
            if *ch != '\n' {
                *ch = ' ';
            }
        }
    }
}

fn is_ident(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn word_at(c: &[char], i: usize, w: &str) -> bool {
    let wc: Vec<char> = w.chars().collect();
    i + wc.len() <= c.len()
        && c[i..i + wc.len()] == wc[..]
        && (i == 0 || !is_ident(c[i - 1]))
        && (i + wc.len() == c.len() || !is_ident(c[i + wc.len()]))
}

fn read_ident(c: &[char], mut i: usize) -> (String, usize) {
    while i < c.len() && c[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < c.len() && is_ident(c[i]) {
        i += 1;
    }
    (c[s..i].iter().collect(), i)
}

// ---------------------------------------------------------------------------
// Call graph
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FnDef {
    module: String,
    name: String,
    impl_type: Option<String>,
    has_self: bool,
    reads_config: bool,
    calls: Vec<Call>,
}

#[derive(Debug)]
enum Call {
    /// `.name(`
    Method(String),
    /// `name(` — same module first, else any free function of that name.
    Bare(String),
    /// `module::name(` / `crate::module::name(`.
    InModule(String, String),
    /// `Type::name(` / `Self::name(`.
    Assoc(String, String),
}

struct Graph {
    fns: Vec<FnDef>,
}

impl Graph {
    fn build(files: &[(String, String)]) -> Self {
        let modules: HashSet<&str> = files.iter().map(|(m, _)| m.as_str()).collect();
        let mut fns = Vec::new();
        for (module, text) in files {
            let mut c = strip(text);
            drop_test_items(&mut c);
            // impl blocks: (start, end, type).
            let mut impls: Vec<(usize, usize, String)> = Vec::new();
            for i in 0..c.len() {
                if word_at(&c, i, "impl") {
                    let mut k = i + 4;
                    while k < c.len() && c[k] != '{' && c[k] != ';' {
                        k += 1;
                    }
                    if k >= c.len() || c[k] != '{' {
                        continue;
                    }
                    let header: String = c[i + 4..k].iter().collect();
                    let header = header.split(" where ").next().unwrap_or("").to_string();
                    let target = header.rsplit(" for ").next().unwrap_or(&header).to_string();
                    // Strip generics, keep the last path segment.
                    let mut depth = 0;
                    let plain: String = target
                        .chars()
                        .filter(|&ch| {
                            if ch == '<' {
                                depth += 1;
                            } else if ch == '>' {
                                depth -= 1;
                                return false;
                            }
                            depth == 0
                        })
                        .collect();
                    let ty = plain
                        .trim()
                        .rsplit("::")
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    impls.push((k, match_brace(&c, k), ty));
                }
            }
            for i in 0..c.len() {
                if !word_at(&c, i, "fn") {
                    continue;
                }
                let (name, after) = read_ident(&c, i + 2);
                if name.is_empty() {
                    continue;
                }
                let mut k = after;
                let mut paren = 0i32;
                while k < c.len() {
                    match c[k] {
                        '(' => paren += 1,
                        ')' => paren -= 1,
                        '{' | ';' if paren == 0 => break,
                        _ => {}
                    }
                    k += 1;
                }
                if k >= c.len() || c[k] != '{' {
                    continue; // trait method without a body
                }
                let sig: String = c[after..k].iter().collect();
                let has_self = sig.split(|ch: char| !is_ident(ch)).any(|w| w == "self");
                let end = match_brace(&c, k);
                let body = &c[k..=end];
                let impl_type = impls
                    .iter()
                    .filter(|(s, e, _)| *s < i && i < *e)
                    .min_by_key(|(s, e, _)| e - s)
                    .map(|(_, _, t)| t.clone());
                let body_s: String = body.iter().collect();
                let opens_a_file = body_s.contains("read_to_string(")
                    || body_s.contains("fs::read(")
                    || body_s.contains("File::open(");
                let write_only = WRITE_ONLY
                    .iter()
                    .any(|(t, n)| impl_type.as_deref() == Some(*t) && name == *n && !opens_a_file);
                let reads_config = (body_s.contains("config_file(") && !write_only)
                    || (module == "config_handle" && opens_a_file);
                let calls = extract_calls(body, &modules);
                fns.push(FnDef {
                    module: module.clone(),
                    name,
                    impl_type,
                    has_self,
                    reads_config,
                    calls,
                });
            }
        }
        Graph { fns }
    }

    fn resolve(&self, from: &FnDef, call: &Call) -> Vec<usize> {
        let pick = |p: &dyn Fn(&FnDef) -> bool| -> Vec<usize> {
            self.fns
                .iter()
                .enumerate()
                .filter(|(_, f)| p(f))
                .map(|(i, _)| i)
                .collect()
        };
        match call {
            Call::Method(n) => pick(&|f| f.has_self && &f.name == n),
            Call::Bare(n) => {
                let local =
                    pick(&|f| f.impl_type.is_none() && &f.name == n && f.module == from.module);
                if local.is_empty() {
                    pick(&|f| f.impl_type.is_none() && &f.name == n)
                } else {
                    local
                }
            }
            Call::InModule(m, n) => pick(&|f| &f.module == m && &f.name == n),
            Call::Assoc(t, n) => {
                let ty = if t == "Self" {
                    from.impl_type.clone().unwrap_or_default()
                } else {
                    t.clone()
                };
                pick(&|f| f.impl_type.as_deref() == Some(ty.as_str()) && &f.name == n)
            }
        }
    }

    fn label(&self, i: usize) -> String {
        let f = &self.fns[i];
        match &f.impl_type {
            Some(t) => format!("{}::{}::{}", f.module, t, f.name),
            None => format!("{}::{}", f.module, f.name),
        }
    }

    /// Labels of every function reachable from `roots`, not descending into
    /// `allowed` or past a config reader.
    fn reachable(&self, roots: &[(&str, &str)], allowed: &[(&str, &str)]) -> HashSet<String> {
        let is_allowed = |f: &FnDef| {
            allowed
                .iter()
                .any(|(t, n)| f.impl_type.as_deref() == Some(*t) && f.name == *n)
        };
        let mut seen: HashSet<usize> = HashSet::new();
        let mut q: VecDeque<usize> = VecDeque::new();
        for (i, f) in self.fns.iter().enumerate() {
            if roots
                .iter()
                .any(|(m, n)| f.module == *m && (*n == "*" || f.name == *n))
                && seen.insert(i)
            {
                q.push_back(i);
            }
        }
        while let Some(i) = q.pop_front() {
            let f = &self.fns[i];
            if f.reads_config || is_allowed(f) {
                continue;
            }
            for call in &f.calls {
                for j in self.resolve(f, call) {
                    if seen.insert(j) {
                        q.push_back(j);
                    }
                }
            }
        }
        seen.into_iter().map(|i| self.label(i)).collect()
    }

    /// One line per reachable config reader: the chain from a daemon root.
    fn reachable_readers(&self, roots: &[(&str, &str)], allowed: &[(&str, &str)]) -> Vec<String> {
        let is_allowed = |f: &FnDef| {
            allowed
                .iter()
                .any(|(t, n)| f.impl_type.as_deref() == Some(*t) && f.name == *n)
        };
        let mut parent: BTreeMap<usize, Option<usize>> = BTreeMap::new();
        let mut q = VecDeque::new();
        for (i, f) in self.fns.iter().enumerate() {
            if roots
                .iter()
                .any(|(m, n)| f.module == *m && (*n == "*" || f.name == *n))
                && !is_allowed(f)
            {
                parent.insert(i, None);
                q.push_back(i);
            }
        }
        let chain_to = |parent: &BTreeMap<usize, Option<usize>>, i: usize| -> Vec<String> {
            let mut chain = vec![self.label(i)];
            let mut cur = parent[&i];
            while let Some(p) = cur {
                chain.push(self.label(p));
                cur = parent[&p];
            }
            chain.reverse();
            chain
        };
        let mut hits = Vec::new();
        while let Some(i) = q.pop_front() {
            let f = &self.fns[i];
            if f.reads_config {
                // A root that reads the file itself.
                hits.push(format!("  {}", chain_to(&parent, i).join("\n    -> ")));
                continue;
            }
            let mut seen_here = HashSet::new();
            for call in &f.calls {
                for j in self.resolve(f, call) {
                    if is_allowed(&self.fns[j]) {
                        continue;
                    }
                    if self.fns[j].reads_config {
                        // Report every caller of a reader, not just the first.
                        if seen_here.insert(j) {
                            let mut chain = chain_to(&parent, i);
                            chain.push(self.label(j));
                            hits.push(format!("  {}", chain.join("\n    -> ")));
                        }
                        continue;
                    }
                    if parent.contains_key(&j) {
                        continue;
                    }
                    parent.insert(j, Some(i));
                    q.push_back(j);
                }
            }
        }
        hits
    }
}

fn extract_calls(body: &[char], modules: &HashSet<&str>) -> Vec<Call> {
    let mut calls = Vec::new();
    let n = body.len();
    let mut i = 0;
    while i < n {
        if !is_ident(body[i]) || (i > 0 && is_ident(body[i - 1])) {
            i += 1;
            continue;
        }
        let s = i;
        while i < n && is_ident(body[i]) {
            i += 1;
        }
        let name: String = body[s..i].iter().collect();
        if name.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
            continue;
        }
        // Look past an optional turbofish to the `(`; a path reference
        // (`Self::foo` passed as a value) counts as a call too.
        let mut k = i;
        if k + 2 < n && body[k] == ':' && body[k + 1] == ':' && body[k + 2] == '<' {
            let mut depth = 0;
            k += 2;
            while k < n {
                if body[k] == '<' {
                    depth += 1;
                } else if body[k] == '>' {
                    depth -= 1;
                    if depth == 0 {
                        k += 1;
                        break;
                    }
                }
                k += 1;
            }
        }
        while k < n && body[k] == ' ' {
            k += 1;
        }
        let called = k < n && body[k] == '(';
        let followed_by_path = k + 1 < n && body[k] == ':' && body[k + 1] == ':';
        if followed_by_path {
            continue;
        }
        // Walk back over the path prefix.
        let mut p = s;
        let mut segs: Vec<String> = Vec::new();
        while p >= 2 && body[p - 1] == ':' && body[p - 2] == ':' {
            let mut e = p - 2;
            // Skip a turbofish/generic segment like `Vec::<u8>::new`.
            if e > 0 && body[e - 1] == '>' {
                break;
            }
            let mut b = e;
            while b > 0 && is_ident(body[b - 1]) {
                b -= 1;
            }
            if b == e {
                break;
            }
            segs.push(body[b..e].iter().collect());
            e = b;
            p = e;
        }
        segs.reverse();
        let dot = {
            let mut b = s;
            while b > 0 && body[b - 1].is_whitespace() {
                b -= 1;
            }
            b > 0 && body[b - 1] == '.'
        };
        let macro_call = i < n && body[i] == '!';
        if macro_call {
            continue;
        }
        if segs.is_empty() {
            if called && !is_keyword(&name) {
                calls.push(if dot {
                    Call::Method(name)
                } else {
                    Call::Bare(name)
                });
            }
            continue;
        }
        let last = segs.last().unwrap().clone();
        if last.chars().next().is_some_and(|ch| ch.is_uppercase()) {
            calls.push(Call::Assoc(last, name));
        } else if modules.contains(last.as_str())
            && (called || segs[0] == "crate" || segs[0] == "super")
        {
            calls.push(Call::InModule(last, name));
        } else if (last == "crate" || last == "super") && called {
            calls.push(Call::Bare(name));
        }
    }
    calls
}

fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "if" | "while"
            | "for"
            | "match"
            | "return"
            | "fn"
            | "loop"
            | "in"
            | "as"
            | "move"
            | "Some"
            | "Ok"
            | "Err"
            | "None"
            | "Box"
            | "Vec"
    )
}
