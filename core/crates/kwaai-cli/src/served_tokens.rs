//! Tokens this node has generated over KwaaiNet, counted once and
//! kept across restarts, so the network's work can be measured rather than
//! inferred from announced capacity.
//!
//! # What counts
//!
//! One token per kept step that ends a forward pass at the model's head: a
//! sampled-token ([`ResponseType::TokenId`](crate::block_rpc::ResponseType))
//! reply from the node holding the last block, to a request whose sampling
//! parameters say the requester keeps the token (`SamplingParams::keep`). A
//! middle hop replies with hidden states, and a prefill is sent in chunks of
//! which only the last is kept, so each generated token is counted once, on
//! one node. Synthetic benchmark shards never count.
//!
//! Counted: every requester's kept tokens, including this node's own requests
//! routed through the network (its own shard is called like any other peer's).
//! Not counted: requests from older requesters, which send no `keep`; the
//! local bypass, which samples on the client; whole-model serving through the
//! llama.cpp fast path; and `mux://` / `p2p://` requests served by a local
//! Ollama (follow-ups).
//!
//! Counted twice, rarely: a step whose reply is lost after the last node has
//! counted it, then retried (or re-sent by star after a chain run falls back).
//! It is the one way the total can read high rather than low.
//!
//! # Where the count lives
//!
//! The block server runs in the `shard serve` process; the DHT announce runs
//! in the node process. They share it through files, as they already share the
//! shard-ready sentinel: each counting source owns one file,
//! `{KWAAINET_HOME}/stats/served_tokens.{source}`, holding a decimal total, and
//! is its only writer. The announcer sums every such file
//! ([`total`]). Files live outside `run/` because `run/` is per-run state and
//! this is a lifetime total.
//!
//! Writes are batched: [`record`] bumps an in-memory counter, and a background
//! thread rewrites the file (temp file + rename, so a reader never sees a torn
//! value) at most every [`FLUSH_SECS`] while there is something new. A crash
//! loses at most that window, as does a stop that skips `shard serve`'s exit
//! path (on Windows the stop is `taskkill`).
//!
//! # Trust
//!
//! The announced figure is self-reported and the DHT has no record validators,
//! so a reader must treat it as a claim, as it already treats `throughput`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How often a dirty counter is written out.
pub const FLUSH_SECS: u64 = 10;

/// The source name for tokens counted by the block server.
pub const SOURCE_BLOCKS: &str = "blocks";

const PREFIX: &str = "served_tokens.";

/// Directory holding the per-source count files.
pub fn stats_dir() -> PathBuf {
    crate::config::kwaainet_dir().join("stats")
}

/// A lifetime counter backed by one file, written by this process only.
pub struct Counter {
    path: PathBuf,
    /// The total already on disk when this process started, plus everything flushed since.
    flushed: AtomicU64,
    /// Counted since the last flush.
    pending: AtomicU64,
    /// Serialises flushes: the periodic thread and the exit flush must not
    /// both read `flushed` and race their renames.
    flushing: Mutex<()>,
    /// Set when the file exists but could not be read as a number. Writing
    /// would replace a lifetime total we could not read with a count from
    /// zero, so every flush refuses until someone repairs or removes the file.
    unreadable: Option<String>,
}

impl Counter {
    /// Open the counter for `source` in `dir`, continuing from the total on disk.
    /// A missing file starts from zero. A file that exists but cannot be read
    /// as a number is left alone: counting continues in memory, and every
    /// flush fails rather than overwrite it.
    pub fn open(dir: &Path, source: &str) -> Self {
        let path = dir.join(format!("{PREFIX}{source}"));
        let (start, unreadable) = match std::fs::read_to_string(&path) {
            Ok(text) => match text.trim().parse() {
                Ok(n) => (n, None),
                Err(_) => (0, Some(format!("{} is not a number", path.display()))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (0, None),
            Err(e) => (0, Some(format!("cannot read {}: {e}", path.display()))),
        };
        if let Some(why) = &unreadable {
            tracing::warn!(
                "served tokens: {why}; not saving the count until it is fixed or removed"
            );
        }
        Self {
            path,
            flushed: AtomicU64::new(start),
            pending: AtomicU64::new(0),
            flushing: Mutex::new(()),
            unreadable,
        }
    }

    pub fn add(&self, n: u64) {
        self.pending.fetch_add(n, Ordering::Relaxed);
    }

    /// The lifetime total, including what has not been written yet.
    #[cfg(test)]
    pub fn value(&self) -> u64 {
        self.flushed.load(Ordering::Relaxed) + self.pending.load(Ordering::Relaxed)
    }

    /// Write the total out if anything was counted since the last flush.
    /// On a failed write the pending count is kept for the next attempt.
    pub fn flush(&self) -> std::io::Result<()> {
        let _guard = self.flushing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(why) = &self.unreadable {
            return Err(std::io::Error::other(why.clone()));
        }
        let n = self.pending.swap(0, Ordering::Relaxed);
        if n == 0 {
            return Ok(());
        }
        let total = self.flushed.load(Ordering::Relaxed) + n;
        match write_count(&self.path, total) {
            Ok(()) => {
                self.flushed.store(total, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                self.pending.fetch_add(n, Ordering::Relaxed);
                Err(e)
            }
        }
    }
}

fn read_count(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_count(path: &Path, total: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // `with_extension` would map every source to one `served_tokens.tmp`;
    // name the temp file after the target and this process instead.
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{total}\n"))?;
    std::fs::rename(&tmp, path)
}

/// The sum of every source's count file in `dir`. Missing directory, unreadable
/// files and files that are not a plain number all count as zero.
pub fn total_in(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with(PREFIX) && !name.ends_with(".tmp")
        })
        .filter_map(|e| read_count(&e.path()))
        .fold(0u64, u64::saturating_add)
}

/// Lifetime tokens served by this node, across every source, as last flushed.
/// What the DHT announce publishes.
pub fn total() -> u64 {
    total_in(&stats_dir())
}

static BLOCKS: OnceLock<Counter> = OnceLock::new();

/// Count `n` tokens generated by the block server, and make sure the
/// background flusher is running.
pub fn record(n: u64) {
    let counter = BLOCKS.get_or_init(|| {
        std::thread::Builder::new()
            .name("served-tokens-flush".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_secs(FLUSH_SECS));
                if let Some(c) = BLOCKS.get() {
                    if let Err(e) = c.flush() {
                        tracing::warn!("served tokens: could not write {}: {e}", c.path.display());
                    }
                }
            })
            .ok();
        Counter::open(&stats_dir(), SOURCE_BLOCKS)
    });
    counter.add(n);
}

/// Write any pending count now; `shard serve` calls it on every exit.
pub fn flush() {
    if let Some(c) = BLOCKS.get() {
        let _ = c.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_home_counts_zero() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(total_in(&dir.path().join("stats")), 0);
        let c = Counter::open(&dir.path().join("stats"), SOURCE_BLOCKS);
        assert_eq!(c.value(), 0);
        c.flush().unwrap();
        assert!(
            !dir.path().join("stats").exists(),
            "nothing counted, nothing written"
        );
    }

    #[test]
    fn the_count_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let stats = dir.path().join("stats");
        let c = Counter::open(&stats, SOURCE_BLOCKS);
        c.add(5);
        c.add(2);
        assert_eq!(c.value(), 7);
        assert_eq!(total_in(&stats), 0, "not flushed yet");
        c.flush().unwrap();
        assert_eq!(total_in(&stats), 7);
        let leftovers: Vec<_> = std::fs::read_dir(&stats)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            leftovers,
            vec!["served_tokens.blocks".to_string()],
            "no temp file left behind"
        );

        let again = Counter::open(&stats, SOURCE_BLOCKS);
        assert_eq!(again.value(), 7);
        again.add(3);
        again.flush().unwrap();
        assert_eq!(total_in(&stats), 10);
    }

    #[test]
    fn the_announcer_sums_every_source_and_ignores_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let stats = dir.path();
        std::fs::write(stats.join("served_tokens.blocks"), "100\n").unwrap();
        std::fs::write(stats.join("served_tokens.mux"), "23").unwrap();
        std::fs::write(stats.join("served_tokens.garbled"), "not a number").unwrap();
        std::fs::write(stats.join("served_tokens.blocks.4242.tmp"), "999").unwrap();
        std::fs::write(stats.join("unrelated"), "5").unwrap();
        assert_eq!(total_in(stats), 123);
    }

    #[test]
    fn a_failed_write_keeps_the_pending_count() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the stats directory should be makes every write fail.
        let blocker = dir.path().join("stats");
        std::fs::write(&blocker, "").unwrap();
        let c = Counter::open(&blocker, SOURCE_BLOCKS);
        c.add(4);
        assert!(c.flush().is_err());
        assert_eq!(c.value(), 4, "the count is not lost on a failed write");
    }

    /// A lifetime total we cannot read must not be replaced by a count from zero.
    #[test]
    fn an_unreadable_count_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("served_tokens.blocks");
        std::fs::write(&file, "12345 garbled").unwrap();
        let c = Counter::open(dir.path(), SOURCE_BLOCKS);
        c.add(3);
        assert!(c.flush().is_err(), "refuses to write");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "12345 garbled");
        assert_eq!(c.value(), 3, "still counting in memory");

        // A missing file is a fresh start, not an error.
        let fresh = Counter::open(&dir.path().join("none"), SOURCE_BLOCKS);
        fresh.add(1);
        fresh.flush().unwrap();
    }
}
