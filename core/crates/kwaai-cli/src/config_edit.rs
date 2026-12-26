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
    let a = serde_yaml::to_value(started).context("serializing config")?;
    let b = serde_yaml::to_value(now).context("serializing config")?;
    Ok(diff_paths(&a, &b)
        .into_iter()
        .filter(|p| restart_required(p))
        .collect())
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
    let before_val = serde_yaml::to_value(&before).context("serializing config")?;
    let mut out = doc.clone();

    // 1. Key/value entries, through `config set`'s validation.
    if !edit.entries.is_empty() {
        let mut typed = before.clone();
        for (key, value) in &edit.entries {
            typed
                .set_key(key, value)
                .map_err(|e| invalid(format!("{key}: {e:#}")))?;
        }
        let typed_val = serde_yaml::to_value(&typed).context("serializing config")?;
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
        if serde_yaml::to_value(&reloaded).context("serializing config")? != typed_val {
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
    let after_val = serde_yaml::to_value(&config).context("serializing config")?;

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
    let a = serde_yaml::to_value(&before).context("serializing config")?;
    let b = serde_yaml::to_value(&after).context("serializing config")?;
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
    let target = serde_yaml::to_value(load_doc(out)?).context("serializing config")?;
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
            .and_then(|c| serde_yaml::to_value(c).ok())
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
