#!/usr/bin/env python3
"""Fail if code the running node executes can read config.yaml behind its snapshot.

`run-node` loads config.yaml once and replaces that snapshot only on an
explicit, validated reload (`core/crates/kwaai-cli/src/config_live.rs`). A
`KwaaiNetConfig::load_or_create()` — or a helper that wraps one — anywhere the
daemon reaches puts a per-call file read back on a live node: a half-written
or invalid file breaks the op, and keys change with nobody asking.

This walks a call graph from the daemon's roots (all of `grpc_server.rs`,
`node::run_node`, `node_native::run_native_node`) and reports every reachable
function whose body makes a forbidden call, with the chain that reaches it.

The graph is approximate by construction and errs towards following too much:
  * followed: `crate::a::b::f(...)`, `a::f(...)` where `a` is a module file,
    names brought in by `use crate::...`, and plain `f(...)` naming a free or
    associated fn defined in the same file;
    `Self::f(...)`, and `Type::f(...)` where some file in the crate has an
    `impl Type` defining `f`;
  * not followed: method calls (`x.f()`) — receiver types are beyond a text
    scan. Helpers that read the file are therefore listed by name as
    forbidden, so calling one is caught at the call site.
Comments and string literals are blanked before scanning, and `#[cfg(test)]`
items are dropped.

Usage:
    python3 scripts/check_daemon_config_reads.py            # check the tree
    python3 scripts/check_daemon_config_reads.py --self-test # check the checker
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SRC = REPO / "core" / "crates" / "kwaai-cli" / "src"

# Calls that read config.yaml (or wrap a read) without going through the
# snapshot. Matched against comment- and string-free code.
FORBIDDEN = [
    (re.compile(r"\bKwaaiNetConfig::load_or_create\s*\("), "KwaaiNetConfig::load_or_create()"),
    (re.compile(r"\bconfig::KwaaiNetConfig::load_or_create\s*\("), "KwaaiNetConfig::load_or_create()"),
    (re.compile(r"\bSelf::load_or_create\s*\("), "KwaaiNetConfig::load_or_create() (as Self::)"),
    (re.compile(r"\.reloaded\s*\(\s*\)"), "KwaaiNetConfig::reloaded()"),
    (re.compile(r"\bload_rag_config_for\s*\("), "rag_cmd::load_rag_config_for() (use rag_config_from)"),
    (re.compile(r"\bbootstrap_peer_ids\s*\(\s*\)"), "peers_view::bootstrap_peer_ids() (use _from)"),
    (re.compile(r"\btrusted_relay_peer_ids\s*\(\s*\)"), "peers_view::trusted_relay_peer_ids() (use _from)"),
    (re.compile(r"\bconfigured_ipv6_mode\s*\("), "net::configured_ipv6_mode()"),
    (re.compile(r"ConfigSource::Disk\b"), "config_live::ConfigSource::Disk"),
]

# Roots: (file relative to SRC, function name or None for every fn in the file).
ROOTS = [
    ("grpc_server.rs", None),
    ("node.rs", "run_node"),
    ("node_native.rs", "run_native_node"),
]

# Sanctioned gates: they read the file only when no snapshot is installed,
# i.e. never inside `run-node`. Not descended into.
ALLOWED = {
    ("config_live.rs", "current_or_load"),
    ("config.rs", "load_or_create"),
}

FN_RE = re.compile(r"\bfn\s+([A-Za-z_]\w*)")
QUALIFIED_RE = re.compile(r"\b(?:crate::)?((?:[a-z_]\w*::)+)([a-z_]\w*)\s*(?:::<[^>]*>)?\s*\(")
PLAIN_RE = re.compile(r"(?<![\w.:])([a-z_]\w*)\s*(?:::<[^>]*>)?\s*\(")
TYPE_CALL_RE = re.compile(r"\b(Self|[A-Z]\w*)::([a-z_]\w*)\s*(?:::<[^>]*>)?\s*\(")
IMPL_RE = re.compile(r"\bimpl\b(?:\s*<[^{]*?>)?\s+(?:[\w:]+\s+for\s+)?([A-Z]\w*)")
USE_RE = re.compile(r"\buse\s+crate::([\w:]+?)::(\{[^}]*\}|\w+)\s*;")
KEYWORDS = {
    "if", "while", "for", "match", "loop", "return", "fn", "let", "in", "as",
    "move", "async", "await", "unsafe", "where", "impl", "Some", "Ok", "Err",
    "None", "self", "super", "crate", "mut", "ref", "else", "break", "continue",
}


def blank_non_code(text: str) -> str:
    """Replace comments and string/char literal contents with spaces, keeping
    offsets and newlines, so braces and names in them are not code."""
    out = list(text)
    i, n = 0, len(text)

    def blank(a: int, b: int) -> None:
        for k in range(a, min(b, n)):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            j = text.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif c == "/" and nxt == "*":
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif text.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c == "r" and re.match(r'r#*"', text[i:]) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            m = re.match(r'r(#*)"', text[i:])
            hashes = m.group(1)
            start = i + len(m.group(0))
            end = text.find('"' + hashes, start)
            end = n if end < 0 else end + 1 + len(hashes)
            blank(start, end - 1 - len(hashes))
            i = end
        elif c == "b" and nxt == '"':
            i += 1
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            blank(i + 1, j)
            i = j + 1
        elif c == "'":
            # Char literal ('x', '\n', '\u{..}') vs lifetime ('a).
            if nxt == "\\":
                j = text.find("'", i + 2)
                j = n if j < 0 else j
                blank(i + 1, j)
                i = j + 1
            elif i + 2 < n and text[i + 2] == "'":
                blank(i + 1, i + 2)
                i += 3
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def match_brace(code: str, open_at: int) -> int:
    depth = 0
    for k in range(open_at, len(code)):
        if code[k] == "{":
            depth += 1
        elif code[k] == "}":
            depth -= 1
            if depth == 0:
                return k
    return len(code) - 1


def item_end(code: str, start: int) -> int:
    """End of the item starting at `start`: its matching `}` or its `;`."""
    brace = code.find("{", start)
    semi = code.find(";", start)
    if brace < 0 or (0 <= semi < brace):
        return semi
    return match_brace(code, brace)


def strip_cfg_test(code: str) -> str:
    out = list(code)
    for m in re.finditer(r"#\[cfg\(test\)\]", code):
        end = item_end(code, m.end())
        for k in range(m.start(), end + 1):
            if out[k] != "\n":
                out[k] = " "
    return "".join(out)


class Module:
    def __init__(self, rel: str, text: str):
        self.rel = rel
        self.code = strip_cfg_test(blank_non_code(text))
        self.fns: dict[str, list[tuple[int, int]]] = {}
        for m in FN_RE.finditer(self.code):
            brace = self.code.find("{", m.end())
            semi = self.code.find(";", m.end())
            if brace < 0 or (0 <= semi < brace):
                continue  # declaration without a body
            self.fns.setdefault(m.group(1), []).append((m.start(), match_brace(self.code, brace)))
        self.imports: dict[str, str] = {}
        for m in USE_RE.finditer(self.code):
            path, names = m.group(1), m.group(2)
            for name in re.findall(r"\b([a-z_]\w*)\b", names.strip("{}")):
                if name != "self":
                    self.imports[name] = path

    def body(self, name: str) -> str:
        return "\n".join(self.code[a : b + 1] for a, b in self.fns.get(name, []))


def module_file(path: str) -> str | None:
    """`a::b` → the source file for module crate::a::b, if it exists."""
    parts = [p for p in path.split("::") if p]
    if not parts or parts[0] in ("self", "super", "std", "tokio", "anyhow"):
        return None
    for candidate in (Path(*parts).with_suffix(".rs"), Path(*parts) / "mod.rs"):
        if (SRC / candidate).is_file():
            return str(candidate)
    return None


def check(src: Path = SRC) -> list[str]:
    global SRC
    SRC = src
    cache: dict[str, Module] = {}

    def mod(rel: str) -> Module:
        if rel not in cache:
            cache[rel] = Module(rel, (src / rel).read_text())
        return cache[rel]

    # Type -> files with an `impl` of it, for `Type::f(...)` calls.
    impls: dict[str, set[str]] = {}
    for path in src.rglob("*.rs"):
        rel = str(path.relative_to(src))
        for t in IMPL_RE.findall(mod(rel).code):
            impls.setdefault(t, set()).add(rel)

    work: list[tuple[str, str, tuple[str, ...]]] = []
    for rel, fn in ROOTS:
        m = mod(rel)
        names = list(m.fns) if fn is None else [fn]
        for name in names:
            if name not in m.fns:
                raise SystemExit(f"root {rel}::{name} not found — the checker is out of date")
            work.append((rel, name, (f"{rel}::{name}",)))

    seen: set[tuple[str, str]] = set()
    findings: list[str] = []
    while work:
        rel, name, chain = work.pop()
        if (rel, name) in seen or (rel, name) in ALLOWED:
            continue
        seen.add((rel, name))
        m = mod(rel)
        body = m.body(name)
        for pattern, label in FORBIDDEN:
            if pattern.search(body):
                findings.append(f"{label} in {rel}::{name}\n    via " + " -> ".join(chain))
        for q in QUALIFIED_RE.finditer(body):
            path, callee = q.group(1).rstrip(":"), q.group(2)
            target = module_file(path)
            if target is None and path in m.imports:
                target = module_file(m.imports[path] + "::" + path)
            if target and callee in mod(target).fns:
                work.append((target, callee, chain + (f"{target}::{callee}",)))
        for t in TYPE_CALL_RE.finditer(body):
            ty, callee = t.group(1), t.group(2)
            for target in [rel] if ty == "Self" else sorted(impls.get(ty, ())):
                if callee in mod(target).fns:
                    work.append((target, callee, chain + (f"{target}::{ty}::{callee}",)))
        for p in PLAIN_RE.finditer(body):
            callee = p.group(1)
            if callee in KEYWORDS:
                continue
            if callee in m.fns:
                work.append((rel, callee, chain + (f"{rel}::{callee}",)))
            elif callee in m.imports:
                target = module_file(m.imports[callee])
                if target and callee in mod(target).fns:
                    work.append((target, callee, chain + (f"{target}::{callee}",)))
    if len(seen) < 50:
        raise SystemExit(f"only {len(seen)} functions reached — the walk is broken, not clean")
    return findings


def self_test() -> None:
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "grpc_server.rs").write_text(
            "use crate::helper::{indirect};\n"
            "fn handler() { crate::shard::run(); indirect(); local(); Cfg::state(); }\n"
            "fn local() { /* KwaaiNetConfig::load_or_create() */ let s = \"load_or_create()\"; }\n"
            "#[cfg(test)]\nmod tests { fn t() { KwaaiNetConfig::load_or_create(); } }\n"
            + "".join(f"fn pad{i}() {{ pad{i + 1}(); }}\n" for i in range(60))
            + "fn pad60() {}\n"
        )
        (root / "node.rs").write_text("fn run_node() {}\n")
        (root / "node_native.rs").write_text("fn run_native_node() { let c = config_live::current_or_load(); }\n")
        (root / "config_live.rs").write_text("pub fn current_or_load() { KwaaiNetConfig::load_or_create() }\n")
        (root / "shard.rs").write_text("pub fn run() { inner() }\nfn inner() { let c = KwaaiNetConfig::load_or_create()?; }\n")
        (root / "helper.rs").write_text("pub fn indirect() { let k = load_rag_config_for(&kb); }\n")
        (root / "cfg.rs").write_text(
            "impl Cfg {\n pub fn state() -> i32 { Self::read() }\n"
            " fn read() -> i32 { KwaaiNetConfig::load_or_create().is_ok() as i32 }\n}\n"
        )
        found = check(root)
        text = "\n".join(found)
        assert any("load_or_create" in f and "shard.rs::inner" in f for f in found), text
        assert any("load_rag_config_for" in f and "helper.rs::indirect" in f for f in found), text
        assert not any("grpc_server.rs::local" in f.split("\n")[0] for f in found), "comment/string matched: " + text
        assert not any("tests" in f or "::t\n" in f for f in found), "cfg(test) scanned: " + text
        assert not any("config_live.rs" in f.split("\n")[0] for f in found), "allowed gate reported: " + text
        assert any("cfg.rs::read" in f and "Cfg::state" in f for f in found), text
        assert len(found) == 3, text

        # A root that has gone away must fail loudly, not pass.
        (root / "node.rs").write_text("fn renamed() {}\n")
        try:
            check(root)
        except SystemExit as e:
            assert "not found" in str(e), e
        else:
            raise AssertionError("a missing root passed")
    print("self-test passed")


def main() -> int:
    if "--self-test" in sys.argv:
        self_test()
        return 0
    findings = check()
    if findings:
        print("Config reads behind the snapshot, reachable from the running node:\n")
        for f in findings:
            print("  " + f)
        print("\nTake config from the node's snapshot instead — see config_live.rs.")
        return 1
    print("no config.yaml reads reachable from the running node")
    return 0


if __name__ == "__main__":
    sys.exit(main())
