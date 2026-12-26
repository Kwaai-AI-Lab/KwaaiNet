//! Edits to config.yaml that keep its set/unset semantics (#316 T4).
//!
//! config.yaml is the operator's intent: a key present in the file is a
//! concrete value, an absent key means the built-in default. Writing the
//! whole [`KwaaiNetConfig`] back (what [`KwaaiNetConfig::save`] does) folds
//! every default into the file and erases that distinction, so every live
//! writer goes through here instead. An edit is applied to the YAML
//! *document*, and only the keys whose value actually changes are touched:
//!
//! 1. parse the file as a document and as a typed config;
//! 2. apply the edit to a copy of the typed config (key/value entries, with
//!    `config set`'s validation) and copy across only the leaves that
//!    changed — plus any key named explicitly, so `config set blocks 8`
//!    writes `blocks: 8` even when 8 is the default;
//! 3. merge a partial document, if one was given, and remove unset keys;
//! 4. re-parse the result exactly as the loader does — an edit that does not
//!    produce a loadable config is rejected and the file is left alone;
//! 5. write it atomically (temp file + rename), so a reader never sees half
//!    a file.
//!
//! The daemon's `config_set` handler and the CLI's direct path (no daemon
//! running) share this code, so both validate and write the same way.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use serde_yaml::{Mapping, Value};

use crate::config::KwaaiNetConfig;

/// Serialises config.yaml writers inside one process (the daemon's
/// `config_set` / `config_reload` handlers, and the CLI's direct path).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Take the in-process config write lock. A panic while it was held leaves
/// nothing half-done in memory (the file write is atomic), so poisoning is
/// ignored.
pub fn write_lock() -> MutexGuard<'static, ()> {
    WRITE_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// An edit that is the operator's mistake, not the node's: a bad value, an
/// unknown key, a document that does not parse. The gRPC handler maps it to
/// INVALID_ARGUMENT; anything else (I/O) is INTERNAL.
#[derive(Debug)]
pub struct Invalid(pub String);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

fn invalid(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Invalid(msg.into()))
}

/// Is this error the operator's mistake (see [`Invalid`])?
pub fn is_invalid(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Invalid>().is_some()
}

/// One change to config.yaml, applied all-or-nothing. The three parts apply
/// in field order. Mirrors `kwaai.v1.ConfigSetRequest`.
#[derive(Debug, Clone, Default)]
pub struct Edit {
    /// `config set` key/value pairs, validated by [`KwaaiNetConfig::set_key`].
    pub entries: Vec<(String, String)>,
    /// A partial document merged into the file. `null` removes a key.
    pub document: Option<Value>,
    /// Keys to remove, so their defaults apply.
    pub unset: Vec<String>,
}

impl Edit {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.document.is_none() && self.unset.is_empty()
    }

    /// The edit as `config set` sends it: one key, one value.
    pub fn set(key: &str, value: &str) -> Self {
        Self {
            entries: vec![(key.to_string(), value.to_string())],
            ..Self::default()
        }
    }
}

/// What applying an [`Edit`] did.
#[derive(Debug, Clone)]
pub struct Applied {
    /// The file's document after the edit.
    pub doc: Value,
    /// The config the file now loads as.
    pub config: KwaaiNetConfig,
    /// Dotted keys whose value in the file changed (leaf paths).
    pub changed: Vec<String>,
    /// The subset of `changed` whose effective value changed and that a
    /// running node only picks up on restart.
    pub restart_required: Vec<String>,
}

// ---------------------------------------------------------------------------
// Which keys a running node applies without a restart
// ---------------------------------------------------------------------------

/// Keys the running daemon reads per operation, so a change applies from the
/// next operation without a restart. Each is backed by code, not intent:
///
/// * `shard.max_tokens`, `shard.forward_chain.originate`,
///   `reputation.enabled` — read per run by the daemon's `shard_run`
///   (`shard_cmd::run_streaming_inner`, `RouteMode::resolve`).
/// * `rag_kbs`, `rag` — the daemon's RAG handlers load config per operation
///   (see "Config freshness" in `grpc_server.rs`).
///
/// Everything else — the p2p stack, announce, ports, the model the node
/// serves, log level, vpk, storage, the shard children's settings — is read
/// once at start-up, so it needs a restart. An unknown key is restart-only:
/// claiming a change applied when it did not is the failure this avoids.
///
/// [`merge_live`] must copy exactly these.
const LIVE_KEYS: &[&str] = &[
    "shard.max_tokens",
    "shard.forward_chain.originate",
    "reputation.enabled",
    "rag_kbs",
    "rag",
];

/// Does a change to `key` need a restart to reach the running node?
pub fn restart_required(key: &str) -> bool {
    !LIVE_KEYS.iter().any(|live| {
        key == *live
            || key
                .strip_prefix(live)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// The running snapshot after a config change: `running` with the
/// [`LIVE_KEYS`] taken from `fresh`. Restart-only keys keep the values the
/// node is running with (so `status` keeps reporting the model it serves),
/// and the start flags — which only ever touch restart-only keys — stay
/// applied.
pub fn merge_live(running: &KwaaiNetConfig, fresh: &KwaaiNetConfig) -> KwaaiNetConfig {
    let mut next = running.clone();
    next.shard.max_tokens = fresh.shard.max_tokens;
    next.shard.forward_chain.originate = fresh.shard.forward_chain.originate;
    next.reputation.enabled = fresh.reputation.enabled;
    next.rag_kbs = fresh.rag_kbs.clone();
    next.rag = fresh.rag.clone();
    next
}

/// Restart-only keys whose effective value differs between two file states
/// (what the node started with, and what the file says now).
pub fn restart_pending(started: &KwaaiNetConfig, now: &KwaaiNetConfig) -> Result<Vec<String>> {
    let a = effective_value(started)?;
    let b = effective_value(now)?;
    Ok(diff_paths(&a, &b)
        .into_iter()
        .filter(|p| restart_required(p))
        .collect())
}

/// The config as a YAML value with every field present: what the node
/// effectively runs with. Every comparison of two typed configs goes through
/// this, never plain `to_value`.
///
/// Plain serialization skips some structs while they equal their default
/// (`shard`, `shard.forward_chain`, `reputation`, `contribute`) and writes
/// all their fields the moment one differs. Diffing that shows the default
/// siblings as changed too — `shard.max_tokens` going from unset to 99 would
/// also report `shard.backend`. Expanding them on both sides makes a diff
/// list only what really changed. A struct given a new skip-when-default
/// attribute must be added here.
pub fn effective_value(cfg: &KwaaiNetConfig) -> Result<Value> {
    let mut v = serde_yaml::to_value(cfg).context("serializing config")?;
    let mut shard = serde_yaml::to_value(&cfg.shard).context("serializing config")?;
    shard
        .as_mapping_mut()
        .context("shard serializes as a mapping")?
        .insert(
            Value::String("forward_chain".into()),
            serde_yaml::to_value(&cfg.shard.forward_chain).context("serializing config")?,
        );
    let reputation = serde_yaml::to_value(&cfg.reputation).context("serializing config")?;
    let contribute = serde_yaml::to_value(&cfg.contribute).context("serializing config")?;
    let map = v
        .as_mapping_mut()
        .context("config serializes as a mapping")?;
    // Replace, not fill: a struct that is present may still have skipped a
    // default sub-struct (`shard.forward_chain`).
    map.insert(Value::String("shard".into()), shard);
    map.insert(Value::String("reputation".into()), reputation);
    map.insert(Value::String("contribute".into()), contribute);
    Ok(v)
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// The config file as a YAML document. A missing or empty file is an empty
/// mapping: nothing set, every default applies.
pub fn read_doc(path: &Path) -> Result<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_doc()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    parse_doc(&text).map_err(|e| invalid(format!("{} does not parse: {e:#}", path.display())))
}

fn empty_doc() -> Value {
    Value::Mapping(Mapping::new())
}

/// Parse config text into a document, the BOM handling matching the loader.
pub fn parse_doc(text: &str) -> Result<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_yaml::from_str::<Value>(text)? {
        Value::Null => Ok(empty_doc()),
        v @ Value::Mapping(_) => Ok(v),
        _ => anyhow::bail!("the top level is not a mapping"),
    }
}

/// Load a document the way [`KwaaiNetConfig::load_or_create`] would parse
/// it, without its side effects (creating the file, migrations that save).
pub fn load_doc(doc: &Value) -> Result<KwaaiNetConfig> {
    let text = serde_yaml::to_string(doc).context("serializing config")?;
    crate::config::parse_config_text(&text).map_err(|e| invalid(format!("{e:#}")))
}

/// The config in `path`, parsed without creating or migrating the file.
/// Defaults when there is no file.
pub fn load_file(path: &Path) -> Result<KwaaiNetConfig> {
    load_doc(&read_doc(path)?)
}

/// The value at a dotted key in a document, rendered as YAML; `None` when
/// the document does not hold it.
pub fn render_key(doc: &Value, key: &str) -> Option<String> {
    get_path(doc, key).map(|v| {
        serde_yaml::to_string(v)
            .unwrap_or_default()
            .trim_end()
            .to_string()
    })
}

// ---------------------------------------------------------------------------
// Applying
// ---------------------------------------------------------------------------

/// Apply `edit` to the document `doc` without touching disk.
pub fn apply(doc: &Value, edit: &Edit) -> Result<Applied> {
    if edit.is_empty() {
        return Err(invalid("nothing to change"));
    }
    let before = load_doc(doc)?;
    let before_val = effective_value(&before)?;
    let mut out = doc.clone();

    // 1. Key/value entries, through `config set`'s validation.
    if !edit.entries.is_empty() {
        let mut typed = before.clone();
        for (key, value) in &edit.entries {
            typed
                .set_key(key, value)
                .map_err(|e| invalid(format!("{key}: {e:#}")))?;
        }
        let typed_val = effective_value(&typed)?;
        let mut paths = diff_paths(&before_val, &typed_val);
        for (key, _) in &edit.entries {
            if !paths.contains(key) {
                paths.push(key.clone());
            }
        }
        for path in &paths {
            match get_path(&typed_val, path) {
                Some(v) if !v.is_null() => set_path(&mut out, path, v.clone()),
                _ => match edit.entries.iter().find(|(k, _)| k == path) {
                    // Named explicitly but serialized away (a default inside
                    // a struct that is skipped when default): write what was
                    // typed. The round-trip check below proves it loads as
                    // the validated value.
                    Some((_, raw)) => set_path(&mut out, path, scalar(raw)),
                    None => remove_path(&mut out, path),
                },
            }
        }
        let named: Vec<String> = edit.entries.iter().map(|(k, _)| k.clone()).collect();
        prune_defaults(doc, &mut out, &named)?;
        let reloaded = load_doc(&out)?;
        if effective_value(&reloaded)? != typed_val {
            return Err(invalid(format!(
                "{} could not be written as a value that loads back unchanged",
                edit.entries
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }

    // 2. A partial document. Scalars for keys `config set` knows get its
    //    validation; the rest are checked by the whole-document parse below.
    if let Some(partial) = &edit.document {
        let Value::Mapping(_) = partial else {
            return Err(invalid("document must be a YAML mapping"));
        };
        let mut scratch = before.clone();
        for (path, value) in leaves(partial) {
            let Some(text) = scalar_text(value) else {
                continue;
            };
            if let Err(e) = scratch.set_key(&path, &text) {
                if e.downcast_ref::<crate::config::UnknownKey>().is_none() {
                    return Err(invalid(format!("{path}: {e:#}")));
                }
            }
        }
        merge(&mut out, partial, "");
    }

    // 3. Unset keys.
    for key in &edit.unset {
        if key.trim().is_empty() {
            return Err(invalid("empty key in unset"));
        }
        remove_path(&mut out, key);
    }

    // 4. The result must load as a config, exactly as the loader parses it.
    let config = load_doc(&out)?;
    let after_val = effective_value(&config)?;

    let changed = diff_paths(doc, &out);
    let restart_required = changed
        .iter()
        .filter(|p| restart_required(p) && get_path(&before_val, p) != get_path(&after_val, p))
        .cloned()
        .collect();
    Ok(Applied {
        doc: out,
        config,
        changed,
        restart_required,
    })
}

/// Read `path`, apply `edit`, and write the result atomically — unless it
/// changes nothing, when the file is left alone (and not created). The
/// caller holds [`write_lock`] (the guard proves it), so it can keep it for
/// whatever must happen in write order — the daemon's snapshot swap.
pub fn apply_to_file(
    path: &Path,
    edit: &Edit,
    _locked: &MutexGuard<'static, ()>,
) -> Result<Applied> {
    let doc = read_doc(path)?;
    let applied = apply(&doc, edit)?;
    if applied.doc != doc {
        let text = serde_yaml::to_string(&applied.doc).context("serializing config")?;
        write_atomic(path, &text)?;
    }
    Ok(applied)
}

/// The [`Edit`] that makes the file match what `mutate` does to the config
/// it loads as: only the leaves `mutate` changed, as a partial document
/// (`null` for a value it removed). For the writers that set structured
/// values `config set` has no key for (vpk, storage, a RAG KB).
pub fn edit_from_mutation(
    doc: &Value,
    mutate: impl FnOnce(&mut KwaaiNetConfig) -> Result<()>,
) -> Result<Edit> {
    let before = load_doc(doc)?;
    let mut after = before.clone();
    mutate(&mut after)?;
    let a = effective_value(&before)?;
    let b = effective_value(&after)?;
    let mut merged = doc.clone();
    for path in diff_paths(&a, &b) {
        match get_path(&b, &path) {
            Some(v) if !v.is_null() => set_path(&mut merged, &path, v.clone()),
            _ => remove_path(&mut merged, &path),
        }
    }
    prune_defaults(doc, &mut merged, &[])?;
    let mut partial = empty_doc();
    for path in diff_paths(doc, &merged) {
        let v = get_path(&merged, &path).cloned().unwrap_or(Value::Null);
        set_path(&mut partial, &path, v);
    }
    Ok(Edit {
        document: Some(partial),
        ..Edit::default()
    })
}

/// Drop every leaf `out` gained over `original` that the loader would supply
/// anyway: if removing it leaves the loaded config unchanged, it is a default
/// and does not belong in the file. Keys in `keep` were named by the operator
/// and stay even when they equal the default.
///
/// This is what stops a struct that is skipped when default (`shard`,
/// `contribute`, …) from dragging all its default fields into the file the
/// first time one of its fields changes.
fn prune_defaults(original: &Value, out: &mut Value, keep: &[String]) -> Result<()> {
    let target = effective_value(&load_doc(out)?)?;
    let added: Vec<String> = leaves(out)
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| get_path(original, p).is_none() && !keep.contains(p))
        .collect();
    for path in added {
        let mut trial = out.clone();
        remove_path(&mut trial, &path);
        let same = load_doc(&trial)
            .ok()
            .and_then(|c| effective_value(&c).ok())
            .is_some_and(|v| v == target);
        if same {
            *out = trial;
        }
    }
    Ok(())
}

/// Write `text` to `path` through a temp file in the same directory and a
/// rename, so readers see the old file or the new one, never a torn write.
/// Keeps the existing file's permissions.
pub fn write_atomic(path: &Path, text: &str) -> Result<()> {
    use std::io::Write as _;
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.yaml".into());
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<()> {
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(text.as_bytes())
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("syncing {}", tmp.display()))?;
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

// ---------------------------------------------------------------------------
// Document helpers
// ---------------------------------------------------------------------------

fn key_text(k: &Value) -> String {
    match k {
        Value::String(s) => s.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
    }
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

/// Dotted leaf paths whose values differ between two documents. Mappings are
/// compared key by key — a mapping on one side and nothing on the other
/// counts as an empty mapping, so the paths are always leaves (`shard` going
/// from absent to `{max_tokens: 5}` is `shard.max_tokens`, not `shard`).
pub fn diff_paths(a: &Value, b: &Value) -> Vec<String> {
    let mut out = Vec::new();
    diff_into(Some(a), Some(b), "", &mut out);
    out
}

fn diff_into(a: Option<&Value>, b: Option<&Value>, prefix: &str, out: &mut Vec<String>) {
    let empty = Mapping::new();
    let as_map = |v: Option<&Value>| match v {
        Some(Value::Mapping(m)) => Some(m.clone()),
        None => Some(empty.clone()),
        _ => None,
    };
    let either_map = matches!(a, Some(Value::Mapping(_))) || matches!(b, Some(Value::Mapping(_)));
    if either_map {
        if let (Some(ma), Some(mb)) = (as_map(a), as_map(b)) {
            let mut keys: Vec<&Value> = ma.keys().collect();
            for k in mb.keys() {
                if !ma.contains_key(k) {
                    keys.push(k);
                }
            }
            for k in keys {
                diff_into(ma.get(k), mb.get(k), &join(prefix, &key_text(k)), out);
            }
            return;
        }
    }
    if a != b && !prefix.is_empty() {
        out.push(prefix.to_string());
    }
}

/// `(dotted path, value)` for every non-mapping value in a document.
fn leaves(doc: &Value) -> Vec<(String, &Value)> {
    fn walk<'a>(v: &'a Value, prefix: &str, out: &mut Vec<(String, &'a Value)>) {
        match v {
            Value::Mapping(m) => {
                for (k, v) in m {
                    walk(v, &join(prefix, &key_text(k)), out);
                }
            }
            other => {
                if !prefix.is_empty() {
                    out.push((prefix.to_string(), other));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(doc, "", &mut out);
    out
}

fn scalar_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A typed value as YAML would read it (`8` a number, `true` a bool).
fn scalar(raw: &str) -> Value {
    match serde_yaml::from_str::<Value>(raw) {
        Ok(v @ (Value::Bool(_) | Value::Number(_) | Value::String(_))) => v,
        _ => Value::String(raw.to_string()),
    }
}

fn get_path<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = doc;
    for part in path.split('.') {
        cur = cur.as_mapping()?.get(part)?;
    }
    Some(cur)
}

fn set_path(doc: &mut Value, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = doc;
    for part in &parts[..parts.len() - 1] {
        if !cur.is_mapping() {
            *cur = empty_doc();
        }
        let map = cur.as_mapping_mut().expect("just made a mapping");
        let key = Value::String((*part).to_string());
        if !map.get(&key).is_some_and(Value::is_mapping) {
            map.insert(key.clone(), empty_doc());
        }
        cur = map.get_mut(&key).expect("just inserted");
    }
    if !cur.is_mapping() {
        *cur = empty_doc();
    }
    cur.as_mapping_mut()
        .expect("just made a mapping")
        .insert(Value::String(parts[parts.len() - 1].to_string()), value);
}

/// Remove a dotted key, then any mapping the removal left empty, so an
/// unset key is absent rather than an empty `{}` block.
fn remove_path(doc: &mut Value, path: &str) {
    fn go(cur: &mut Value, parts: &[&str]) {
        let Some(map) = cur.as_mapping_mut() else {
            return;
        };
        let key = Value::String(parts[0].to_string());
        if parts.len() == 1 {
            map.remove(&key);
            return;
        }
        if let Some(child) = map.get_mut(&key) {
            go(child, &parts[1..]);
            if child.as_mapping().is_some_and(Mapping::is_empty) {
                map.remove(&key);
            }
        }
    }
    let parts: Vec<&str> = path.split('.').collect();
    go(doc, &parts);
}

/// Merge a partial document into `doc`: mappings merge key by key, any other
/// value replaces, and `null` removes the key.
fn merge(doc: &mut Value, partial: &Value, prefix: &str) {
    let Value::Mapping(pm) = partial else {
        return;
    };
    for (k, v) in pm {
        let path = join(prefix, &key_text(k));
        match v {
            Value::Null => remove_path(doc, &path),
            Value::Mapping(_) => merge(doc, v, &path),
            other => set_path(doc, &path, other.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(yaml: &str) -> Value {
        parse_doc(yaml).expect("test YAML parses")
    }

    fn yaml(v: &Value) -> String {
        serde_yaml::to_string(v).unwrap()
    }

    fn set(doc_in: &Value, key: &str, value: &str) -> Result<Applied> {
        apply(doc_in, &Edit::set(key, value))
    }

    // --- set/unset semantics ------------------------------------------------

    #[test]
    fn a_set_on_an_empty_file_writes_only_that_key() {
        let a = set(&doc(""), "blocks", "4").unwrap();
        assert_eq!(a.doc, doc("blocks: 4\n"), "got:\n{}", yaml(&a.doc));
        assert_eq!(a.changed, vec!["blocks".to_string()]);
        assert_eq!(a.config.blocks, 4);
    }

    #[test]
    fn a_value_equal_to_the_default_is_still_written_when_named() {
        let default_blocks = KwaaiNetConfig::default().blocks.to_string();
        let a = set(&doc(""), "blocks", &default_blocks).unwrap();
        assert_eq!(
            a.doc,
            doc(&format!("blocks: {default_blocks}\n")),
            "a named key is the operator's intent, default or not"
        );
        // Present in the file now, but the node runs with the same value.
        assert_eq!(a.changed, vec!["blocks".to_string()]);
        assert!(a.restart_required.is_empty(), "{:?}", a.restart_required);
    }

    /// Regression: the first version wrote `shard.backend: auto` alongside
    /// `shard.max_tokens`, because `shard` is skipped while default and
    /// serializes every field once it is not.
    #[test]
    fn a_nested_key_does_not_drag_its_struct_defaults_into_the_file() {
        let a = set(&doc(""), "shard.max_tokens", "77").unwrap();
        assert_eq!(
            a.doc,
            doc("shard:\n  max_tokens: 77\n"),
            "got:\n{}",
            yaml(&a.doc)
        );
        assert_eq!(a.changed, vec!["shard.max_tokens".to_string()]);
    }

    #[test]
    fn a_named_default_inside_a_skipped_struct_is_written() {
        let backend = serde_yaml::to_value(KwaaiNetConfig::default().shard.backend)
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        let a = set(&doc(""), "shard.backend", &backend).unwrap();
        assert_eq!(
            get_path(&a.doc, "shard.backend").and_then(Value::as_str),
            Some(backend.as_str())
        );
    }

    #[test]
    fn other_keys_and_keys_this_binary_does_not_know_are_kept() {
        let before = doc("port: 9000\nsome_future_key: keep me\nblocks: 2\n");
        let a = set(&before, "blocks", "3").unwrap();
        assert_eq!(
            a.doc,
            doc("port: 9000\nsome_future_key: keep me\nblocks: 3\n")
        );
        assert_eq!(a.changed, vec!["blocks".to_string()]);
    }

    #[test]
    fn a_side_effect_of_set_key_is_written_too() {
        // `start_block` by hand also clears `start_block_auto`.
        let a = set(
            &doc("start_block: 4\nstart_block_auto: true\n"),
            "start_block",
            "0",
        )
        .unwrap();
        assert_eq!(a.doc, doc("start_block: 0\n"), "got:\n{}", yaml(&a.doc));
        assert!(!a.config.start_block_auto);
    }

    #[test]
    fn unset_removes_the_key_and_any_mapping_it_leaves_empty() {
        let a = apply(
            &doc("blocks: 3\nshard:\n  max_tokens: 5\n"),
            &Edit {
                unset: vec!["shard.max_tokens".into()],
                ..Edit::default()
            },
        )
        .unwrap();
        assert_eq!(a.doc, doc("blocks: 3\n"), "got:\n{}", yaml(&a.doc));
        assert_eq!(a.changed, vec!["shard.max_tokens".to_string()]);
        assert_eq!(a.config.shard.max_tokens, None);
    }

    #[test]
    fn unsetting_an_absent_key_changes_nothing() {
        let before = doc("blocks: 3\n");
        let a = apply(
            &before,
            &Edit {
                unset: vec!["port".into()],
                ..Edit::default()
            },
        )
        .unwrap();
        assert_eq!(a.doc, before);
        assert!(a.changed.is_empty());
    }

    #[test]
    fn a_document_merges_key_by_key_and_null_removes() {
        let a = apply(
            &doc("blocks: 3\nshard:\n  max_tokens: 5\n  backend: candle\n"),
            &Edit {
                document: Some(doc("shard:\n  max_tokens: null\nport: 9001\n")),
                ..Edit::default()
            },
        )
        .unwrap();
        assert_eq!(
            a.doc,
            doc("blocks: 3\nshard:\n  backend: candle\nport: 9001\n"),
            "got:\n{}",
            yaml(&a.doc)
        );
        let mut changed = a.changed.clone();
        changed.sort();
        assert_eq!(changed, vec!["port", "shard.max_tokens"]);
    }

    #[test]
    fn the_three_parts_of_an_edit_apply_in_order() {
        let a = apply(
            &doc("port: 9000\n"),
            &Edit {
                entries: vec![("blocks".into(), "3".into())],
                document: Some(doc("blocks: 5\n")),
                unset: vec!["port".into()],
            },
        )
        .unwrap();
        assert_eq!(a.doc, doc("blocks: 5\n"));
    }

    // --- validation -----------------------------------------------------------

    #[test]
    fn a_bad_value_is_invalid_and_says_why() {
        let e = set(&doc(""), "max_connections", "3").unwrap_err();
        assert!(is_invalid(&e), "{e:#}");
        let msg = format!("{e:#}");
        assert!(
            msg.contains("max_connections") && msg.contains("at least 8"),
            "{msg}"
        );
    }

    #[test]
    fn an_unknown_key_is_invalid() {
        let e = set(&doc(""), "no_such_key", "1").unwrap_err();
        assert!(is_invalid(&e));
        assert!(format!("{e:#}").contains("Unknown config key 'no_such_key'"));
    }

    #[test]
    fn one_bad_entry_rejects_the_whole_edit() {
        let e = apply(
            &doc(""),
            &Edit {
                entries: vec![
                    ("blocks".into(), "3".into()),
                    ("port".into(), "not-a-port".into()),
                ],
                ..Edit::default()
            },
        )
        .unwrap_err();
        assert!(is_invalid(&e), "{e:#}");
    }

    #[test]
    fn a_document_scalar_gets_config_sets_validation() {
        let e = apply(
            &doc(""),
            &Edit {
                document: Some(doc("max_connections: 3\n")),
                ..Edit::default()
            },
        )
        .unwrap_err();
        assert!(is_invalid(&e), "{e:#}");
        assert!(format!("{e:#}").contains("at least 8"));
    }

    #[test]
    fn a_document_value_of_the_wrong_type_is_invalid() {
        let e = apply(
            &doc(""),
            &Edit {
                document: Some(doc("health_monitoring:\n  enabled: [1, 2]\n")),
                ..Edit::default()
            },
        )
        .unwrap_err();
        assert!(is_invalid(&e), "{e:#}");
    }

    #[test]
    fn a_document_that_is_not_a_mapping_is_invalid() {
        let e = apply(
            &doc(""),
            &Edit {
                document: Some(Value::Sequence(vec![])),
                ..Edit::default()
            },
        )
        .unwrap_err();
        assert!(is_invalid(&e));
    }

    #[test]
    fn an_empty_edit_is_invalid() {
        assert!(is_invalid(&apply(&doc(""), &Edit::default()).unwrap_err()));
    }

    #[test]
    fn a_file_that_does_not_parse_is_invalid() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, "blocks: [unterminated\n").unwrap();
        let e = read_doc(&path).unwrap_err();
        assert!(is_invalid(&e), "{e:#}");
        assert!(is_invalid(
            &load_doc(&doc("blocks: not-a-number\n")).unwrap_err()
        ));
    }

    // --- the file -------------------------------------------------------------

    #[test]
    fn an_invalid_edit_leaves_the_file_byte_for_byte_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        let original = "# operator's comment\nblocks: 3\n";
        std::fs::write(&path, original).unwrap();
        let guard = write_lock();
        for edit in [
            Edit::set("max_connections", "3"),
            Edit::set("nope", "1"),
            Edit {
                document: Some(doc("port: not-a-port\n")),
                ..Edit::default()
            },
        ] {
            assert!(apply_to_file(&path, &edit, &guard).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn an_unparseable_file_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        let original = "blocks: [unterminated\n";
        std::fs::write(&path, original).unwrap();
        let guard = write_lock();
        assert!(apply_to_file(&path, &Edit::set("blocks", "3"), &guard).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn a_valid_edit_is_written_and_loads_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, "blocks: 3\n").unwrap();
        let guard = write_lock();
        apply_to_file(&path, &Edit::set("shard.max_tokens", "64"), &guard).unwrap();
        let back = load_file(&path).unwrap();
        assert_eq!(back.blocks, 3);
        assert_eq!(back.shard.max_tokens, Some(64));
    }

    #[test]
    fn an_edit_that_changes_nothing_does_not_create_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        let edit = edit_from_mutation(&empty_doc(), |_| Ok(())).unwrap();
        let guard = write_lock();
        let a = apply_to_file(&path, &edit, &guard).unwrap();
        assert!(a.changed.is_empty());
        assert!(!path.exists(), "a no-op must not create config.yaml");
    }

    #[test]
    fn a_missing_file_reads_as_nothing_set() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        assert_eq!(read_doc(&path).unwrap(), empty_doc());
        // Serde's defaults, not `Default::default()` (which also fills in
        // `public_name` from the host name).
        assert_eq!(
            effective_value(&load_file(&path).unwrap()).unwrap(),
            effective_value(&load_doc(&empty_doc()).unwrap()).unwrap()
        );
    }

    #[test]
    fn a_bom_and_an_empty_file_parse() {
        assert_eq!(
            parse_doc("\u{feff}blocks: 2\n").unwrap(),
            doc("blocks: 2\n")
        );
        assert_eq!(parse_doc("").unwrap(), empty_doc());
        assert!(parse_doc("- a list\n").is_err());
    }

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temp_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, "old\n").unwrap();
        write_atomic(&path, "blocks: 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "blocks: 1\n");
        let names: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["config.yaml".to_string()],
            "temp file left behind"
        );
    }

    #[test]
    fn write_atomic_creates_missing_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a/b/config.yaml");
        write_atomic(&path, "blocks: 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "blocks: 1\n");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_atomic(&path, "new\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // --- mutations (the structured writers) -------------------------------------

    #[test]
    fn a_mutation_becomes_an_edit_of_only_the_leaves_it_changed() {
        let edit = edit_from_mutation(&empty_doc(), |c| {
            c.vpk_enabled = true;
            c.vpk_mode = Some("eve".into());
            c.vpk_local_port = Some(7555);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            edit.document,
            Some(doc(
                "vpk_enabled: true\nvpk_mode: eve\nvpk_local_port: 7555\n"
            ))
        );
    }

    #[test]
    fn a_mutation_inside_a_struct_does_not_fold_its_other_defaults() {
        let edit = edit_from_mutation(&empty_doc(), |c| {
            c.health_monitoring.enabled = false;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            edit.document,
            Some(doc("health_monitoring:\n  enabled: false\n")),
            "api_endpoint, check_interval, … must stay absent"
        );
    }

    #[test]
    fn a_mutation_that_clears_an_option_removes_the_key() {
        let before = doc("vpk_enabled: true\nvpk_mode: eve\nvpk_local_port: 7432\n");
        let edit = edit_from_mutation(&before, |c| {
            c.vpk_enabled = false;
            c.vpk_mode = None;
            c.vpk_local_port = None;
            Ok(())
        })
        .unwrap();
        let a = apply(&before, &edit).unwrap();
        // vpk_enabled was present, so it stays as a concrete `false`.
        assert_eq!(a.doc, doc("vpk_enabled: false\n"), "got:\n{}", yaml(&a.doc));
    }

    #[test]
    fn a_mutation_error_is_returned_and_nothing_is_built() {
        let e = edit_from_mutation(&empty_doc(), |_| anyhow::bail!("KB 'x' not initialised"))
            .unwrap_err();
        assert!(format!("{e:#}").contains("not initialised"));
    }

    #[test]
    fn a_mutation_of_a_rag_kb_touches_only_that_kb() {
        let before = doc(
            "rag_kbs:\n  docs:\n    tenant_id: t1\n    storage_url: local\n  other:\n    tenant_id: t2\n",
        );
        let edit = edit_from_mutation(&before, |c| {
            let kb = c.rag_kbs.get_mut("docs").unwrap();
            kb.eve_peer_id = Some("peer".into());
            kb.storage_url = None;
            Ok(())
        })
        .unwrap();
        let a = apply(&before, &edit).unwrap();
        assert_eq!(
            a.doc,
            doc("rag_kbs:\n  docs:\n    tenant_id: t1\n    eve_peer_id: peer\n  other:\n    tenant_id: t2\n"),
            "got:\n{}",
            yaml(&a.doc)
        );
        assert!(a.restart_required.is_empty(), "RAG KBs apply live");
    }

    // --- restart classification -------------------------------------------------

    #[test]
    fn live_keys_need_no_restart_and_everything_else_does() {
        for live in [
            "shard.max_tokens",
            "shard.forward_chain.originate",
            "reputation.enabled",
            "rag_kbs",
            "rag_kbs.docs.eve_peer_id",
            "rag.storage_url",
        ] {
            assert!(!restart_required(live), "{live} applies live");
        }
        for restart in [
            "blocks",
            "model",
            "port",
            "log_level",
            "vpk_enabled",
            "storage.capacity_gb",
            "shard.kv_idle_secs",
            "shard.forward_chain.serve",
            "shard",
            // A prefix match is on whole segments, not characters.
            "shard.max_tokens_extra",
            "rag_kbsx",
            "a_key_nobody_has_classified",
        ] {
            assert!(restart_required(restart), "{restart} needs a restart");
        }
    }

    #[test]
    fn apply_reports_only_restart_keys_whose_value_changed() {
        let live = set(&doc(""), "shard.max_tokens", "99").unwrap();
        assert!(
            live.restart_required.is_empty(),
            "{:?}",
            live.restart_required
        );

        let restart = set(&doc("blocks: 4\n"), "blocks", "3").unwrap();
        assert_eq!(restart.restart_required, vec!["blocks".to_string()]);

        let same = set(&doc("blocks: 3\n"), "blocks", "3").unwrap();
        assert!(same.changed.is_empty() && same.restart_required.is_empty());
    }

    #[test]
    fn merge_live_takes_live_keys_and_keeps_the_running_rest() {
        let running = KwaaiNetConfig {
            blocks: 10,
            model: "running-model".into(),
            ..KwaaiNetConfig::default()
        };
        let fresh = load_doc(&doc(
            "blocks: 3\nmodel: other\nshard:\n  max_tokens: 99\n  forward_chain:\n    originate: true\nreputation:\n  enabled: false\nrag_kbs:\n  docs:\n    tenant_id: t1\n",
        ))
        .unwrap();
        let next = merge_live(&running, &fresh);
        assert_eq!(next.blocks, 10);
        assert_eq!(next.model, "running-model");
        assert_eq!(next.shard.max_tokens, Some(99));
        assert!(next.shard.forward_chain.originate);
        assert!(!next.reputation.enabled);
        assert!(next.rag_kbs.contains_key("docs"));
    }

    /// `merge_live` and `LIVE_KEYS` must agree: every key merge_live copies
    /// is classified live, and a change to anything it does not copy is not.
    #[test]
    fn merge_live_copies_exactly_what_live_keys_names() {
        let running = load_doc(&empty_doc()).unwrap();
        let fresh = load_doc(&doc(
            "blocks: 3\nport: 1234\nshard:\n  max_tokens: 99\n  kv_idle_secs: 600\n  forward_chain:\n    originate: true\n    serve: false\nreputation:\n  enabled: false\nrag_kbs:\n  docs:\n    tenant_id: t1\n",
        ))
        .unwrap();
        let next = merge_live(&running, &fresh);
        let a = effective_value(&running).unwrap();
        let b = effective_value(&next).unwrap();
        let copied = diff_paths(&a, &b);
        assert!(!copied.is_empty());
        for p in &copied {
            assert!(!restart_required(p), "merge_live copied restart-only {p}");
        }
        let c = effective_value(&fresh).unwrap();
        for p in diff_paths(&b, &c) {
            assert!(restart_required(&p), "live key {p} was not copied");
        }
    }

    /// Regression: a skipped-when-default struct turning non-default made
    /// every default sibling look changed.
    #[test]
    fn effective_value_diffs_report_only_real_changes() {
        let a = load_doc(&empty_doc()).unwrap();
        let b = load_doc(&doc("shard:\n  max_tokens: 9\nreputation:\n  enabled: false\ncontribute:\n  storage: false\n")).unwrap();
        let mut d = diff_paths(&effective_value(&a).unwrap(), &effective_value(&b).unwrap());
        d.sort();
        assert_eq!(
            d,
            vec![
                "contribute.storage",
                "reputation.enabled",
                "shard.max_tokens"
            ]
        );
    }

    #[test]
    fn restart_pending_lists_restart_keys_that_differ_from_start() {
        let started = load_doc(&doc("blocks: 4\n")).unwrap();
        let now = load_doc(&doc("blocks: 3\nshard:\n  max_tokens: 9\n")).unwrap();
        assert_eq!(restart_pending(&started, &now).unwrap(), vec!["blocks"]);
        assert!(restart_pending(&started, &started).unwrap().is_empty());
    }

    // --- document helpers ---------------------------------------------------------

    #[test]
    fn diff_paths_reports_leaves() {
        let mut d = diff_paths(
            &doc("a: 1\nb:\n  c: 2\n  d: 3\n"),
            &doc("a: 1\nb:\n  c: 5\ne:\n  f: true\n"),
        );
        d.sort();
        assert_eq!(d, vec!["b.c", "b.d", "e.f"]);
    }

    #[test]
    fn render_key_gives_yaml_or_none() {
        let d = doc("shard:\n  max_tokens: 7\n");
        assert_eq!(render_key(&d, "shard.max_tokens").as_deref(), Some("7"));
        assert_eq!(render_key(&d, "shard.backend"), None);
    }
}
