//! Model downloads, visible across processes.
//!
//! Whoever downloads (the shard child, the media child, a CLI command) keeps
//! a [`DownloadJob`], which mirrors its progress into `run/downloads/`. The
//! daemon reads that directory with [`active`] to tell clients what is
//! downloading, whichever process is doing it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// How often a job rewrites its record while bytes flow.
const WRITE_EVERY: Duration = Duration::from_millis(500);

/// How long a failed download stays listed.
const KEEP_FAILED: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub pid: u32,
    pub label: String,
    pub file: String,
    pub file_index: u32,
    pub file_count: u32,
    pub done: u64,
    pub total: Option<u64>,
    pub started_unix: u64,
    pub updated_unix: u64,
    pub error: Option<String>,
}

pub fn downloads_dir() -> PathBuf {
    crate::config::run_dir().join("downloads")
}

/// One download in progress. Dropping it removes the record; [`fail`]
/// leaves it listed with the error instead.
///
/// [`fail`]: DownloadJob::fail
pub struct DownloadJob {
    path: Option<PathBuf>,
    rec: DownloadRecord,
    last_write: Instant,
}

impl DownloadJob {
    pub fn start(label: impl Into<String>, file_count: usize) -> Self {
        Self::start_in(&downloads_dir(), label, file_count)
    }

    fn start_in(dir: &Path, label: impl Into<String>, file_count: usize) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let pid = std::process::id();
        let now = unix_now();
        let path = std::fs::create_dir_all(dir).ok().map(|_| {
            dir.join(format!(
                "{pid}-{}.json",
                SEQ.fetch_add(1, Ordering::Relaxed)
            ))
        });
        let mut job = Self {
            path,
            rec: DownloadRecord {
                pid,
                label: label.into(),
                file: String::new(),
                file_index: 0,
                file_count: file_count as u32,
                done: 0,
                total: None,
                started_unix: now,
                updated_unix: now,
                error: None,
            },
            last_write: Instant::now(),
        };
        job.write();
        job
    }

    /// Moves on to file `index` (1-based) of the job.
    pub fn file(&mut self, index: usize, name: &str) {
        self.rec.file_index = index as u32;
        self.rec.file = name.to_string();
        self.rec.done = 0;
        self.rec.total = None;
        self.write();
    }

    /// Bytes of the current file so far; rewritten at most every 500 ms.
    pub fn progress(&mut self, done: u64, total: Option<u64>) {
        self.rec.done = done;
        self.rec.total = total;
        if self.last_write.elapsed() >= WRITE_EVERY || total == Some(done) {
            self.write();
        }
    }

    pub fn fail(mut self, error: impl std::fmt::Display) {
        self.rec.error = Some(format!("{error:#}"));
        self.write();
        // Keep the record: `active` expires it.
        self.path = None;
    }

    fn write(&mut self) {
        let Some(path) = &self.path else { return };
        self.rec.updated_unix = unix_now();
        self.last_write = Instant::now();
        let Ok(json) = serde_json::to_vec(&self.rec) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

impl Drop for DownloadJob {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Every listed download, oldest first. Records left by a dead process and
/// failures past [`KEEP_FAILED`] are deleted on the way.
pub fn active() -> Vec<DownloadRecord> {
    active_in(&downloads_dir(), &|pid| process_alive(pid))
}

fn active_in(dir: &Path, alive: &dyn Fn(u32) -> bool) -> Vec<DownloadRecord> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = unix_now();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(rec) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<DownloadRecord>(&b).ok())
        else {
            continue;
        };
        let expired = match rec.error {
            Some(_) => now.saturating_sub(rec.updated_unix) > KEEP_FAILED.as_secs(),
            None => !alive(rec.pid),
        };
        if expired {
            let _ = std::fs::remove_file(&path);
        } else {
            out.push(rec);
        }
    }
    out.sort_by_key(|r| (r.started_unix, r.pid));
    out
}

fn process_alive(pid: u32) -> bool {
    use sysinfo::{Pid, System};
    let mut sys = System::new();
    let pid = Pid::from_u32(pid);
    sys.refresh_process(pid);
    sys.process(pid).is_some()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn a_job_is_listed_until_dropped() {
        let dir = tmp();
        let mut job = DownloadJob::start_in(dir.path(), "model x", 2);
        job.file(2, "b.safetensors");
        job.progress(10, Some(100));
        job.write();
        let listed = active_in(dir.path(), &|_| true);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].label, "model x");
        assert_eq!((listed[0].file_index, listed[0].file_count), (2, 2));
        assert_eq!((listed[0].done, listed[0].total), (10, Some(100)));
        drop(job);
        assert!(active_in(dir.path(), &|_| true).is_empty());
    }

    #[test]
    fn a_dead_writer_is_reaped() {
        let dir = tmp();
        let job = DownloadJob::start_in(dir.path(), "orphan", 1);
        std::mem::forget(job);
        assert!(active_in(dir.path(), &|_| false).is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_failure_stays_listed_after_the_writer_exits() {
        let dir = tmp();
        DownloadJob::start_in(dir.path(), "broken", 1).fail("HTTP 404");
        let listed = active_in(dir.path(), &|_| false);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].error.as_deref(), Some("HTTP 404"));
    }

    #[test]
    fn progress_writes_are_throttled_but_the_last_byte_lands() {
        let dir = tmp();
        let mut job = DownloadJob::start_in(dir.path(), "x", 1);
        job.file(1, "f");
        job.progress(5, Some(10));
        assert_eq!(active_in(dir.path(), &|_| true)[0].done, 0);
        job.progress(10, Some(10));
        assert_eq!(active_in(dir.path(), &|_| true)[0].done, 10);
    }
}
