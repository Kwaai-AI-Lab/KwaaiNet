//! What the config commands do: read keys, set and remove them, and check
//! or replace the whole file. Each returns a report that serializes to the
//! JSON the commands print, for the GUI and for scripts.
//!
//! # `config get [KEY…]`
//!
//! Every key [`config set`](set) accepts, or the keys named:
//!
//! ```json
//! {
//!   "file": "/home/a/.kwaainet/config.yaml",
//!   "exists": true,
//!   "keys": {
//!     "port":      { "set": true,  "value": 9000, "default": 8080, "restart_required": true },
//!     "public_ip": { "set": false, "value": null, "default": null, "restart_required": true },
//!     "shard.max_tokens": { "set": false, "value": null, "default": null, "restart_required": false }
//!   },
//!   "errors": [
//!     { "key": "no_such_key", "kind": "unknown_key", "message": "Unknown config key 'no_such_key'" }
//!   ]
//! }
//! ```
//!
//! `value` is what the file holds, `null` when `set` is false. `default` is
//! what applies when the key is not set (`null` when that is "none"). A key
//! that is not a config key goes in `errors`, not `keys`.
//!
//! # `config set KEY=VALUE… [--unset KEY…]`
//!
//! One write for all of them, all or nothing:
//!
//! ```json
//! {
//!   "file": "/home/a/.kwaainet/config.yaml",
//!   "written": true,
//!   "changed": ["port", "shard.max_tokens"],
//!   "restart_required": ["port"],
//!   "errors": []
//! }
//! ```
//!
//! `changed` lists the keys whose value in the file changed (a key set to
//! the value it already had is not changed). `restart_required` is the part
//! of `changed` a running node only picks up when it restarts; the rest it
//! takes on reload. With any error nothing is written, `written` is false,
//! and each error names its key: `unknown_key`, `invalid_value`, or for the
//! file as a whole `invalid_file`, `would_lose_comments`, `io`, or
//! `node_running` when a node is running and the edit waits for `kwaainet stop`.
//! A problem the file already had in a key this edit leaves alone (say
//! `log_level: verbose`, which a node starts with and only warns about) does
//! not stop the edit: it is listed under `warnings`, omitted when empty.
//!
//! # `config check [FILE|-]` and `config replace FILE|-`
//!
//! ```json
//! { "file": "…", "ok": false, "errors": [ { "key": "", "kind": "invalid_file", "message": "…" } ], "warnings": [] }
//! ```
//!
//! `replace` checks first and writes only a file that passes, atomically;
//! its report adds `written`, `changed` and `restart_required` as above.
//! `warnings` lists keys the file holds that this version does not know:
//! they are kept (a newer version may use them) but do nothing here.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use serde::Serialize;
use serde_yaml::Value;

use crate::edit::{self, Op};
use crate::keys::{self, diff_paths, effective_value};
use crate::KwaaiNetConfig;

/// What kind of problem an error is. Serialized in snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Not a key `config.yaml` can hold.
    UnknownKey,
    /// A known key with a value it cannot take.
    InvalidValue,
    /// A key the file can hold, but that `config set` does not change; use
    /// `--unset`, or edit the file.
    NotSettable,
    /// The file as a whole: it does not parse, or does not load as a config.
    InvalidFile,
    /// The edit would have dropped the file's comments, so it was not made.
    WouldLoseComments,
    /// Reading or writing the file failed.
    Io,
    /// A node is running, so the file was not edited (`kwaainet stop` first).
    NodeRunning,
}

/// One problem, tied to the key it is about (`""` for the whole file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyError {
    pub key: String,
    pub kind: ErrorKind,
    pub message: String,
}

impl KeyError {
    pub fn new(key: &str, kind: ErrorKind, message: impl std::fmt::Display) -> Self {
        Self {
            key: key.to_string(),
            kind,
            message: message.to_string(),
        }
    }
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.key.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.key, self.message)
        }
    }
}

/// The problems, one per line.
pub fn describe(errors: &[KeyError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Checking
// ---------------------------------------------------------------------------

/// Problems with a parsed config that loading does not catch: values
/// `config set` would refuse, and that would break the node that ran them.
pub fn validate(cfg: &KwaaiNetConfig) -> Vec<KeyError> {
    let mut out = Vec::new();
    let mut bad =
        |key: &str, msg: String| out.push(KeyError::new(key, ErrorKind::InvalidValue, msg));
    if cfg.model.trim().is_empty() {
        bad("model", "model is empty".into());
    }
    if crate::parse_log_level(&cfg.log_level).is_none() {
        bad(
            "log_level",
            format!(
                "log_level must be one of {}, got '{}'",
                crate::LOG_LEVELS.join(", "),
                cfg.log_level
            ),
        );
    }
    if cfg.max_connections < 8 {
        bad(
            "max_connections",
            "max_connections must be at least 8".into(),
        );
    }
    if cfg.dht_replication == 0 {
        bad(
            "dht_replication",
            "dht_replication must be at least 1".into(),
        );
    }
    #[cfg(feature = "synthetic")]
    if let Some(s) = &cfg.shard.synthetic {
        if let Err(e) = s.validate() {
            bad("shard.synthetic", format!("{e:#}"));
        }
    }
    out
}

/// Split problems from [`validate`] into those that touch a key in `changed`
/// and those the file already had. A node starts with a file that has such a
/// problem (start-up only warns), so a problem it already had must not block
/// an edit, or a reload, of some other key.
pub fn split_by_change(
    errors: Vec<KeyError>,
    changed: &[String],
) -> (Vec<KeyError>, Vec<KeyError>) {
    let touches = |key: &str| {
        key.is_empty()
            || changed.iter().any(|c| {
                c == key || c.starts_with(&format!("{key}.")) || key.starts_with(&format!("{c}."))
            })
    };
    errors.into_iter().partition(|e| touches(&e.key))
}

/// The result of checking a whole file.
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub file: String,
    pub ok: bool,
    pub errors: Vec<KeyError>,
    /// Keys this version does not know. Kept, but they do nothing here.
    pub warnings: Vec<KeyError>,
}

/// Check config text as a whole: it parses, loads as a config, and passes
/// [`validate`]. `file` is only for the report.
pub fn check_text(file: &str, text: &str) -> (CheckReport, Option<KwaaiNetConfig>) {
    let mut report = CheckReport {
        file: file.to_string(),
        ok: false,
        errors: Vec::new(),
        warnings: Vec::new(),
    };
    let doc = match edit::parse_doc(text) {
        Ok(d) => d,
        Err(e) => {
            report
                .errors
                .push(KeyError::new("", ErrorKind::InvalidFile, e));
            return (report, None);
        }
    };
    let cfg = match KwaaiNetConfig::from_text(text) {
        Ok(c) => c,
        Err(e) => {
            report
                .errors
                .push(KeyError::new("", ErrorKind::InvalidFile, format!("{e:#}")));
            return (report, None);
        }
    };
    report.errors = validate(&cfg);
    for key in leaf_keys(&doc) {
        if !keys::is_known(&key) {
            report.warnings.push(KeyError::new(
                &key,
                ErrorKind::UnknownKey,
                "not a key this version knows; it is kept but has no effect",
            ));
        }
    }
    report.ok = report.errors.is_empty();
    (report, Some(cfg))
}

/// Dotted paths to every leaf of a document, mappings descended.
fn leaf_keys(doc: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, prefix: &str, out: &mut Vec<String>) {
        match v {
            Value::Mapping(m) if !m.is_empty() => {
                for (k, v) in m {
                    let key = keys::key_text(k);
                    let p = if prefix.is_empty() {
                        key
                    } else {
                        format!("{prefix}.{key}")
                    };
                    walk(v, &p, out);
                }
            }
            _ if !prefix.is_empty() => out.push(prefix.to_string()),
            _ => {}
        }
    }
    walk(doc, "", &mut out);
    out
}

// ---------------------------------------------------------------------------
// Reading keys
// ---------------------------------------------------------------------------

/// One key's state, as `config get` reports it.
#[derive(Debug, Clone, Serialize)]
pub struct KeyState {
    /// Whether the file sets the key.
    pub set: bool,
    /// The value in the file; `null` when not set.
    pub value: serde_json::Value,
    /// The value that applies when the key is not set; `null` for none.
    pub default: serde_json::Value,
    /// Whether a running node needs a restart to pick up a change to it.
    pub restart_required: bool,
}

/// What `config get` prints.
#[derive(Debug, Clone, Serialize)]
pub struct GetReport {
    pub file: String,
    pub exists: bool,
    pub keys: BTreeMap<String, KeyState>,
    pub errors: Vec<KeyError>,
}

/// Report `keys` (every settable key when empty) from the file at `path`,
/// without creating or changing it.
pub fn get(path: &Path, keys: &[String]) -> GetReport {
    let mut report = GetReport {
        file: path.display().to_string(),
        exists: path.exists(),
        keys: BTreeMap::new(),
        errors: Vec::new(),
    };
    let doc = match std::fs::read_to_string(path) {
        Ok(text) => match edit::parse_doc(&text) {
            Ok(d) => d,
            Err(e) => {
                report
                    .errors
                    .push(KeyError::new("", ErrorKind::InvalidFile, e));
                return report;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => edit::parse_doc("").expect("empty"),
        Err(e) => {
            report.errors.push(KeyError::new("", ErrorKind::Io, e));
            return report;
        }
    };
    let defaults = effective_value(&KwaaiNetConfig::default());
    let wanted: Vec<String> = if keys.is_empty() {
        keys::SETTABLE_KEYS.iter().map(|k| k.to_string()).collect()
    } else {
        keys.to_vec()
    };
    for key in wanted {
        if !keys::is_known(&key) {
            report.errors.push(KeyError::new(
                &key,
                ErrorKind::UnknownKey,
                format!("Unknown config key '{key}'"),
            ));
            continue;
        }
        let path = edit::path(&key);
        let value = edit::get_path(&doc, &path).filter(|v| !v.is_null());
        report.keys.insert(
            key.clone(),
            KeyState {
                set: value.is_some(),
                value: value.map(to_json).unwrap_or(serde_json::Value::Null),
                default: default_of(&defaults, &path),
                restart_required: keys::restart_required(&key),
            },
        );
    }
    report
}

fn default_of(defaults: &Value, path: &[String]) -> serde_json::Value {
    if path.first().map(String::as_str) == Some("rag_kbs") && path.len() >= 2 {
        let kb = serde_yaml::to_value(crate::RagConfig::default()).unwrap_or(Value::Null);
        let rest = &path[2..];
        return if rest.is_empty() {
            to_json(&kb)
        } else {
            edit::get_path(&kb, rest).map(to_json).unwrap_or_default()
        };
    }
    edit::get_path(defaults, path)
        .map(to_json)
        .unwrap_or(serde_json::Value::Null)
}

fn to_json(v: &Value) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or_else(|_| {
        serde_json::Value::String(
            serde_yaml::to_string(v)
                .unwrap_or_default()
                .trim_end()
                .to_string(),
        )
    })
}

// ---------------------------------------------------------------------------
// Setting keys
// ---------------------------------------------------------------------------

/// A `config set`: keys to set, and keys to remove so their defaults apply.
#[derive(Debug, Clone, Default)]
pub struct SetRequest {
    pub entries: Vec<(String, String)>,
    pub unset: Vec<String>,
}

/// What `config set` and `config replace` print.
#[derive(Debug, Clone, Serialize)]
pub struct WriteReport {
    pub file: String,
    pub written: bool,
    pub changed: Vec<String>,
    pub restart_required: Vec<String>,
    pub errors: Vec<KeyError>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<KeyError>,
}

impl WriteReport {
    fn new(path: &Path) -> Self {
        Self {
            file: path.display().to_string(),
            written: false,
            changed: Vec::new(),
            restart_required: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// A report for a write refused before it began: nothing written.
    pub fn refused(path: &Path, kind: ErrorKind, message: impl std::fmt::Display) -> Self {
        Self::new(path).fail(KeyError::new("", kind, message))
    }

    fn fail(mut self, e: KeyError) -> Self {
        self.errors.push(e);
        self
    }
}

/// Apply a [`SetRequest`] to the file at `path` in one atomic write, under
/// the edit lock. Only the named keys, and any key their validation moves
/// with them (`start_block` clears `start_block_auto`), are written; the
/// rest of the file is left as it was, comments and order included.
pub fn set(path: &Path, req: &SetRequest) -> WriteReport {
    let report = WriteReport::new(path);
    if req.entries.is_empty() && req.unset.is_empty() {
        return report.fail(KeyError::new(
            "",
            ErrorKind::InvalidValue,
            "nothing to change",
        ));
    }
    let _lock = match edit::lock(path) {
        Ok(l) => l,
        Err(e) => return report.fail(KeyError::new("", ErrorKind::Io, format!("locking: {e}"))),
    };
    let text = match read_text(path) {
        Ok(t) => t,
        Err(e) => return report.fail(e),
    };
    let before = match KwaaiNetConfig::from_text(&text) {
        Ok(c) => c,
        Err(e) => {
            return report.fail(KeyError::new(
                "",
                ErrorKind::InvalidFile,
                format!("parsing {}: {e:#}", path.display()),
            ))
        }
    };

    let mut errors = Vec::new();
    let mut target = before.clone();
    for (key, value) in &req.entries {
        if let Err(e) = target.set_key(key, value) {
            let kind = if keys::SETTABLE_KEYS.contains(&key.as_str()) {
                ErrorKind::InvalidValue
            } else if keys::is_known(key) {
                ErrorKind::NotSettable
            } else {
                ErrorKind::UnknownKey
            };
            errors.push(KeyError::new(key, kind, format!("{e:#}")));
        }
    }
    for key in &req.unset {
        if !keys::is_known(key) {
            errors.push(KeyError::new(
                key,
                ErrorKind::UnknownKey,
                format!("Unknown config key '{key}'"),
            ));
        }
    }
    if !errors.is_empty() {
        let mut r = report;
        r.errors = errors;
        return r;
    }

    // What changed in the typed config, plus every key named: a person who
    // types `config set blocks 8` gets `blocks: 8` in the file even when 8 is
    // the default.
    let target_eff = effective_value(&target);
    let mut ops = diff_ops(&effective_value(&before), &target_eff);
    for (key, raw) in &req.entries {
        let p = edit::path(key);
        let value = edit::get_path(&target_eff, &p)
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| raw_scalar(raw));
        ops.retain(|op| op.key() != *key);
        ops.push(Op::Set(p, value));
    }
    for key in &req.unset {
        ops.retain(|op| op.key() != *key);
        ops.push(Op::Remove(edit::path(key)));
    }

    let mut report = report;
    let new_text = match edit::apply(&text, &ops) {
        Ok(t) => t,
        Err(e) => return report.fail(edit_error(&e)),
    };
    let (check, loaded) = check_text(&report.file, &new_text);
    let Some(loaded) = loaded else {
        report.errors = check.errors;
        return report;
    };
    // Refuse a problem this edit makes; report one the file already had.
    let loaded_eff = effective_value(&loaded);
    let mut changed = diff_paths(&effective_value(&before), &loaded_eff);
    changed.extend(req.entries.iter().map(|(k, _)| k.clone()));
    changed.extend(req.unset.iter().cloned());
    let (caused, had) = split_by_change(check.errors, &changed);
    if !caused.is_empty() {
        report.errors = caused;
        return report;
    }
    report.warnings = had;
    // Each named key must load back as the value validation produced.
    for (key, _) in &req.entries {
        let p = edit::path(key);
        let want = edit::get_path(&target_eff, &p).filter(|v| !v.is_null());
        let got = edit::get_path(&loaded_eff, &p).filter(|v| !v.is_null());
        if want != got {
            return report.fail(KeyError::new(
                key,
                ErrorKind::InvalidValue,
                "the value could not be written so that it loads back unchanged",
            ));
        }
    }
    commit(path, &text, &new_text, report)
}

/// Check `text` as a whole file and, when it passes, make it the file at
/// `path`, atomically and under the edit lock.
pub fn replace(path: &Path, text: &str) -> WriteReport {
    let mut report = WriteReport::new(path);
    let (check, _) = check_text(&report.file, text);
    report.warnings = check.warnings;
    if !check.ok {
        report.errors = check.errors;
        return report;
    }
    let _lock = match edit::lock(path) {
        Ok(l) => l,
        Err(e) => return report.fail(KeyError::new("", ErrorKind::Io, format!("locking: {e}"))),
    };
    let old = match read_text(path) {
        Ok(t) => t,
        Err(e) => return report.fail(e),
    };
    commit(path, &old, text, report)
}

/// Write `new` over `old` at `path` and fill in what changed.
fn commit(path: &Path, old: &str, new: &str, mut report: WriteReport) -> WriteReport {
    let before = edit::parse_doc(old).unwrap_or_else(|_| edit::parse_doc("").expect("empty"));
    let after = edit::parse_doc(new).unwrap_or_else(|_| edit::parse_doc("").expect("empty"));
    report.changed = diff_paths(&before, &after);
    report.restart_required = report
        .changed
        .iter()
        .filter(|k| keys::restart_required(k))
        .cloned()
        .collect();
    if new == old && path.exists() {
        return report;
    }
    match edit::write_atomic(path, new) {
        Ok(()) => report.written = true,
        Err(e) => {
            report.changed.clear();
            report.restart_required.clear();
            report.errors.push(KeyError::new(
                "",
                ErrorKind::Io,
                format!("writing {}: {e}", path.display()),
            ));
        }
    }
    report
}

fn read_text(path: &Path) -> Result<String, KeyError> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(KeyError::new(
            "",
            ErrorKind::Io,
            format!("reading {}: {e}", path.display()),
        )),
    }
}

fn edit_error(e: &edit::EditError) -> KeyError {
    match e {
        edit::EditError::Parse(_) => KeyError::new("", ErrorKind::InvalidFile, e),
        edit::EditError::WouldLoseComments { key } => {
            KeyError::new(key, ErrorKind::WouldLoseComments, e)
        }
    }
}

/// A value typed on the command line as YAML: `8`, `true`, `mlx`. A string
/// when it is not a scalar.
fn raw_scalar(raw: &str) -> Value {
    match serde_yaml::from_str::<Value>(raw) {
        Ok(v @ (Value::Bool(_) | Value::Number(_) | Value::String(_))) => v,
        _ => Value::String(raw.to_string()),
    }
}

/// The ops that turn a file holding `before` into one holding `after`,
/// both [`effective_value`]s: a changed leaf is set, a leaf `after` does not
/// hold (a skipped default, `None`) is removed.
pub fn diff_ops(before: &Value, after: &Value) -> Vec<Op> {
    keys::diff_segments(before, after)
        .into_iter()
        .map(
            |p| match edit::get_path(after, &p).filter(|v| !v.is_null()) {
                Some(v) => Op::Set(p, v.clone()),
                None => Op::Remove(p),
            },
        )
        .collect()
}

/// Write to `path` the keys in which `target` differs from `base`, under the
/// edit lock. The rest of the file stays as it is. Returns the ops written.
pub fn write_diff(
    path: &Path,
    base: &KwaaiNetConfig,
    target: &KwaaiNetConfig,
) -> anyhow::Result<Vec<Op>> {
    let _lock = edit::lock(path).with_context(|| format!("locking {}", path.display()))?;
    write_diff_locked(path, base, target)
}

/// [`write_diff`] for a caller already holding the edit lock.
pub fn write_diff_locked(
    path: &Path,
    base: &KwaaiNetConfig,
    target: &KwaaiNetConfig,
) -> anyhow::Result<Vec<Op>> {
    let ops = diff_ops(&effective_value(base), &effective_value(target));
    write_ops(path, &ops)?;
    Ok(ops)
}

/// Write `keys` from `cfg` into the file at `path`, whatever it holds now.
pub fn write_keys(path: &Path, cfg: &KwaaiNetConfig, keys: &[&str]) -> anyhow::Result<()> {
    let _lock = edit::lock(path).with_context(|| format!("locking {}", path.display()))?;
    let eff = effective_value(cfg);
    let ops: Vec<Op> = keys
        .iter()
        .map(|k| {
            let p = edit::path(k);
            match edit::get_path(&eff, &p).filter(|v| !v.is_null()) {
                Some(v) => Op::Set(p, v.clone()),
                None => Op::Remove(p),
            }
        })
        .collect();
    write_ops(path, &ops)
}

fn write_ops(path: &Path, ops: &[Op]) -> anyhow::Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let text = read_text(path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let new_text =
        edit::apply(&text, ops).with_context(|| format!("editing {}", path.display()))?;
    KwaaiNetConfig::from_text(&new_text)
        .with_context(|| format!("the edit to {} would not load", path.display()))?;
    edit::write_atomic(path, &new_text).with_context(|| format!("writing {}", path.display()))
}
