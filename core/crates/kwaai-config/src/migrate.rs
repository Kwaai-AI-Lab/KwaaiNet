//! `kwaainet config migrate`: move what the node produces out of
//! `config.yaml` into its own state files.
//!
//! The list of [`STEPS`] is empty for now. R13 adds one that copies an
//! automatic block range into the shard's state, and R18 one that moves
//! `rag_kbs` (and the older `rag`) into the knowledge-base state. Each step
//! writes its state file first, then names the keys to take out of
//! `config.yaml`; the file is copied to a backup before anything is removed.
//! A step whose keys are already gone finds nothing to do, so running the
//! command twice is safe.
//!
//! `kwaainet start` runs it first, which also covers `restart`, the GUI and
//! auto-update. A service that launches `run-node` directly skips it: the
//! node then uses the old keys as they are, leaves the file alone, and logs
//! the command to run ([`pending`]).
//!
//! ```json
//! { "file": "…/config.yaml", "pending": [], "applied": [], "backup": null, "changed": [] }
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_yaml::Value;

use crate::edit::{self, Op};

/// One migration.
pub struct Step {
    /// A short name, shown in reports and logs.
    pub name: &'static str,
    /// Whether the document still holds what this step moves.
    pub needed: fn(&Value) -> bool,
    /// Move it: write the state file under `home` (the directory holding
    /// `config.yaml`), and return the edits that take the keys out of the
    /// file. Must be safe to run again after a failure part-way.
    pub run: fn(home: &Path, doc: &Value) -> Result<Vec<Op>>,
}

/// The migrations, in order. Empty until R13 and R18 add theirs.
pub const STEPS: &[Step] = &[];

/// What a migration did.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub file: String,
    /// Steps the file needed before this run.
    pub pending: Vec<String>,
    /// Steps this run applied.
    pub applied: Vec<String>,
    /// Where the file was copied before it was changed; `null` when nothing
    /// changed.
    pub backup: Option<String>,
    /// Keys taken out of the file.
    pub changed: Vec<String>,
}

/// Names of the steps the file at `path` still needs. Reads only; a missing
/// or unreadable file needs none.
pub fn pending(path: &Path) -> Vec<&'static str> {
    pending_in(path, STEPS)
}

fn pending_in(path: &Path, steps: &'static [Step]) -> Vec<&'static str> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(doc) = edit::parse_doc(&text) else {
        return Vec::new();
    };
    steps
        .iter()
        .filter(|s| (s.needed)(&doc))
        .map(|s| s.name)
        .collect()
}

/// Run every needed step against the file at `path`.
pub fn run(path: &Path) -> Result<Report> {
    run_steps(path, STEPS)
}

fn run_steps(path: &Path, steps: &[Step]) -> Result<Report> {
    let mut report = Report {
        file: path.display().to_string(),
        pending: Vec::new(),
        applied: Vec::new(),
        backup: None,
        changed: Vec::new(),
    };
    let _lock = edit::lock(path).with_context(|| format!("locking {}", path.display()))?;
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let doc = edit::parse_doc(&text)
        .map_err(|e| anyhow::anyhow!("{} does not parse: {e}", path.display()))?;
    let needed: Vec<&Step> = steps.iter().filter(|s| (s.needed)(&doc)).collect();
    report.pending = needed.iter().map(|s| s.name.to_string()).collect();
    if needed.is_empty() {
        return Ok(report);
    }
    let home = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut ops = Vec::new();
    for step in &needed {
        ops.extend((step.run)(&home, &doc).with_context(|| format!("migration {}", step.name))?);
        report.applied.push(step.name.to_string());
    }
    let new_text =
        edit::apply(&text, &ops).with_context(|| format!("editing {}", path.display()))?;
    if new_text != text {
        let backup = backup_path(path);
        std::fs::copy(path, &backup)
            .with_context(|| format!("backing up {} to {}", path.display(), backup.display()))?;
        report.backup = Some(backup.display().to_string());
        edit::write_atomic(path, &new_text)
            .with_context(|| format!("writing {}", path.display()))?;
        report.changed = ops.iter().map(Op::key).collect();
    }
    Ok(report)
}

/// `config.yaml.bak-<unix seconds>`, numbered if that exists already.
fn backup_path(path: &Path) -> PathBuf {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.yaml".into());
    let mut candidate = path.with_file_name(format!("{name}.bak-{secs}"));
    let mut n = 1;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{name}.bak-{secs}-{n}"));
        n += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_no_steps_nothing_is_pending_and_nothing_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "# mine\nrag_kbs:\n  a:\n    top_k: 3\n").unwrap();
        assert!(pending(&path).is_empty());
        let r = run(&path).unwrap();
        assert!(r.pending.is_empty() && r.applied.is_empty() && r.backup.is_none());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\nrag_kbs:\n  a:\n    top_k: 3\n"
        );
        // No file at all is fine too, and is not created.
        let none = dir.path().join("absent.yaml");
        run(&none).unwrap();
        assert!(!none.exists());
    }

    fn has_legacy(doc: &Value) -> bool {
        edit::get_path(doc, &edit::path("legacy")).is_some()
    }

    fn move_legacy(home: &Path, doc: &Value) -> Result<Vec<Op>> {
        let v = edit::get_path(doc, &edit::path("legacy"))
            .cloned()
            .unwrap_or(Value::Null);
        std::fs::write(home.join("legacy.state"), serde_yaml::to_string(&v)?)?;
        Ok(vec![Op::Remove(edit::path("legacy"))])
    }

    const TEST_STEPS: &[Step] = &[Step {
        name: "legacy",
        needed: has_legacy,
        run: move_legacy,
    }];

    /// The framework R13 and R18 build on: state written, a backup of the
    /// file as it was, the keys removed with comments kept, and a second run
    /// that finds nothing to do.
    #[test]
    fn a_step_backs_up_moves_and_is_safe_to_run_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let original = "# keep me\nport: 1\nlegacy: 7\n";
        std::fs::write(&path, original).unwrap();
        assert_eq!(pending_in(&path, TEST_STEPS), vec!["legacy"]);

        let r = run_steps(&path, TEST_STEPS).unwrap();
        assert_eq!(r.applied, vec!["legacy"]);
        assert_eq!(r.changed, vec!["legacy"]);
        let backup = r.backup.expect("a backup");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# keep me\nport: 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("legacy.state")).unwrap(),
            "7\n"
        );

        let again = run_steps(&path, TEST_STEPS).unwrap();
        assert!(again.pending.is_empty() && again.backup.is_none());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# keep me\nport: 1\n"
        );
    }
}
