//! Job log storage. Replaces `internal/logstore/store.go`.
//!
//! Log chunks are stored under the `logs/{job_id}/` key prefix (see
//! `helion_persistence::keys`): as `logs/{job_id}/{seq}` when no run is
//! recorded, and as `logs/{job_id}/{run_id}.{seq}` otherwise, so that one
//! attempt's output never overwrites another's. A prefix scan on a job ID
//! returns each run's chunks in sequence order.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use helion_persistence::Store as PersistenceStore;
use serde::{Deserialize, Serialize};

use crate::error::Result;

/// A single chunk of job output (stdout or stderr).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub job_id: String,
    pub seq: u64,
    /// UTF-8 (or base64-wrapped) text.
    pub data: String,
    /// Unix nanoseconds.
    pub timestamp: i64,
    /// Which attempt printed it. 0 = not recorded, as entries written before
    /// this field have.
    #[serde(default)]
    pub run_id: i64,
}

/// The `.` (not `/`) keeps a tagged key from colliding with the
/// `logs/{job}/{seq}` key of a job whose id extends this one's.
fn entry_key(entry: &LogEntry) -> Vec<u8> {
    if entry.run_id == 0 {
        return helion_persistence::log_key(&entry.job_id, entry.seq);
    }
    let mut key = helion_persistence::log_prefix(&entry.job_id);
    key.extend_from_slice(format!("{:020}.{:020}", entry.run_id, entry.seq).as_bytes());
    key
}

/// The output of one run of a job, picked by [`select_run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLog {
    /// The run shown.
    pub run_id: i64,
    /// Every run with stored output, ascending.
    pub runs: Vec<i64>,
    pub entries: Vec<LogEntry>,
}

/// Picks one run out of everything stored for a job, since attempts printed
/// under one job id must not be read as one stream.
///
/// `requested` wins. Without it, a job that has `ended` shows its `current`
/// run even if that printed nothing. While a retry or re-run is still going,
/// the newest run that printed stays readable. Output with no run recorded
/// (all 0) is shown whatever `current` says.
pub fn select_run(
    mut entries: Vec<LogEntry>,
    current: Option<i64>,
    ended: bool,
    requested: Option<i64>,
) -> RunLog {
    let runs: Vec<i64> = entries
        .iter()
        .map(|e| e.run_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let newest = runs.last().copied().unwrap_or(0);
    let shown = requested.unwrap_or(match current {
        Some(r) if ended && newest != 0 => r,
        _ => newest,
    });
    entries.retain(|e| e.run_id == shown);
    RunLog {
        run_id: shown,
        runs,
        entries,
    }
}

/// Job log persistence. Implemented by [`PersistentLogStore`] (production,
/// `redb`-backed) and [`MemLogStore`] (tests).
pub trait LogStore: Send + Sync {
    /// Adds a log entry for a job. Entries are ordered by `seq`.
    fn append(&self, entry: LogEntry) -> Result<()>;

    /// Retrieves all log entries for a job, ordered by `seq`.
    fn get(&self, job_id: &str) -> Result<Vec<LogEntry>>;
}

/// The feature-28 extension capability: a store that can safely drop
/// entries confirmed durably stored elsewhere (PostgreSQL's
/// `job_log_entries` table). Only entries with no run recorded can be
/// confirmed, see [`Reconcilable::reconcile_confirmed`]. Kept separate from
/// [`LogStore`] so the production path wires it but stores that don't care
/// about reconciliation aren't forced to implement it.
///
/// Split-brain guarantee: the reconciler MUST NOT call this with a
/// `confirmed_fn` that reports `true` for an entry it hasn't actually
/// observed in the downstream store — a wrongly-reported confirmation
/// would permanently lose data (the log store is the only copy until PG
/// has it).
pub trait Reconcilable: LogStore {
    /// Walks every stored entry, calls `confirmed_fn(job_id, seq)` for
    /// each, and deletes the entry if BOTH:
    ///
    ///   (a) `confirmed_fn` returns `Ok(true)`, AND
    ///   (b) the entry's timestamp is at least `min_age` old.
    ///
    /// An entry with a `run_id` is kept and `confirmed_fn` is not asked:
    /// PostgreSQL rows are keyed (job_id, seq) with no run, so a row there
    /// may be another run's and is not evidence that this chunk is stored.
    /// The retention TTL still bounds the cache.
    ///
    /// The age check prevents deleting a chunk that has just arrived and
    /// the PG sink hasn't flushed yet.
    ///
    /// Returns `(deleted, scanned)`. A per-entry delete failure is
    /// counted toward `scanned` but does not abort the scan; the caller
    /// gets the first error encountered, if any, alongside the counts
    /// gathered so far.
    fn reconcile_confirmed(
        &self,
        min_age_nanos: i64,
        confirmed_fn: &dyn Fn(&str, u64) -> Result<bool>,
    ) -> Result<(usize, usize)>;
}

/// How long a chunk stays in the local cache. It bounds the disk that job
/// output takes; PostgreSQL, where configured, is the long-term home.
pub const LOG_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);

/// Production [`LogStore`] backed by [`helion_persistence::Store`].
pub struct PersistentLogStore {
    db: Arc<PersistenceStore>,
    retention: Duration,
}

impl PersistentLogStore {
    pub fn new(db: Arc<PersistenceStore>) -> Self {
        Self {
            db,
            retention: LOG_RETENTION,
        }
    }

    /// Replaces [`LOG_RETENTION`], so that expiry can be seen without waiting
    /// a week.
    pub fn with_retention(mut self, retention: Duration) -> Self {
        self.retention = retention;
        self
    }
}

impl LogStore for PersistentLogStore {
    fn append(&self, entry: LogEntry) -> Result<()> {
        let key = entry_key(&entry);
        let data = serde_json::to_vec(&entry)?;
        self.db.put_raw_with_ttl(&key, &data, self.retention)?;
        Ok(())
    }

    fn get(&self, job_id: &str) -> Result<Vec<LogEntry>> {
        let prefix = helion_persistence::log_prefix(job_id);
        let raw = self.db.scan_raw(&prefix, 0)?;
        // A workflow job's id is `workflow/name`, so another job's keys can
        // share this prefix.
        let mut entries = decode_entries(&raw);
        entries.retain(|e| e.job_id == job_id);
        Ok(entries)
    }
}

impl Reconcilable for PersistentLogStore {
    fn reconcile_confirmed(
        &self,
        min_age_nanos: i64,
        confirmed_fn: &dyn Fn(&str, u64) -> Result<bool>,
    ) -> Result<(usize, usize)> {
        let raw = self
            .db
            .scan_raw(helion_persistence::PREFIX_LOGS.as_bytes(), 0)?;
        let age_cutoff = now_nanos() - min_age_nanos;

        let mut deleted = 0;
        let mut scanned = 0;
        let mut first_err = None;
        for data in &raw {
            scanned += 1;
            let Ok(entry) = serde_json::from_slice::<LogEntry>(data) else {
                // Corrupt entries are left in place — skip rather than
                // delete something we can't positively identify.
                continue;
            };
            // PG does not record the run, see `Reconcilable`.
            if entry.run_id != 0 {
                continue;
            }
            // Safety margin: entries newer than min_age might not be in
            // PG yet.
            if entry.timestamp > age_cutoff {
                continue;
            }
            match confirmed_fn(&entry.job_id, entry.seq) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(e) => {
                    first_err.get_or_insert(e);
                    continue;
                }
            }
            let key = entry_key(&entry);
            if let Err(e) = self.db.delete(&key) {
                first_err.get_or_insert(e.into());
                continue;
            }
            deleted += 1;
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok((deleted, scanned)),
        }
    }
}

fn decode_entries(raw: &[Vec<u8>]) -> Vec<LogEntry> {
    raw.iter()
        .filter_map(|data| serde_json::from_slice::<LogEntry>(data).ok())
        .collect()
}

pub(crate) fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as i64
}

/// In-memory [`LogStore`] for tests.
#[derive(Default)]
pub struct MemLogStore {
    entries: Mutex<HashMap<String, Vec<LogEntry>>>,
}

impl MemLogStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl LogStore for MemLogStore {
    fn append(&self, entry: LogEntry) -> Result<()> {
        self.entries
            .lock()
            .expect("mem log store lock poisoned")
            .entry(entry.job_id.clone())
            .or_default()
            .push(entry);
        Ok(())
    }

    fn get(&self, job_id: &str) -> Result<Vec<LogEntry>> {
        Ok(self
            .entries
            .lock()
            .expect("mem log store lock poisoned")
            .get(job_id)
            .cloned()
            .unwrap_or_default())
    }
}

impl Reconcilable for MemLogStore {
    fn reconcile_confirmed(
        &self,
        min_age_nanos: i64,
        confirmed_fn: &dyn Fn(&str, u64) -> Result<bool>,
    ) -> Result<(usize, usize)> {
        let age_cutoff = now_nanos() - min_age_nanos;
        let mut guard = self.entries.lock().expect("mem log store lock poisoned");

        let mut deleted = 0;
        let mut scanned = 0;
        let mut first_err = None;
        for entries in guard.values_mut() {
            let mut kept = Vec::with_capacity(entries.len());
            for entry in entries.drain(..) {
                scanned += 1;
                // PG does not record the run, see `Reconcilable`.
                if entry.run_id != 0 {
                    kept.push(entry);
                    continue;
                }
                if entry.timestamp > age_cutoff {
                    kept.push(entry);
                    continue;
                }
                match confirmed_fn(&entry.job_id, entry.seq) {
                    Ok(true) => {
                        deleted += 1;
                    }
                    Ok(false) => kept.push(entry),
                    Err(e) => {
                        first_err.get_or_insert(e);
                        kept.push(entry);
                    }
                }
            }
            *entries = kept;
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok((deleted, scanned)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(job_id: &str, seq: u64, data: &str) -> LogEntry {
        LogEntry {
            job_id: job_id.to_string(),
            seq,
            data: data.to_string(),
            timestamp: now_nanos(),
            run_id: 0,
        }
    }

    fn run_entry(run_id: i64, seq: u64, data: &str) -> LogEntry {
        LogEntry {
            run_id,
            ..entry("j1", seq, data)
        }
    }

    /// Run 10 printed two chunks, run 20 one.
    fn two_runs() -> (tempfile::TempDir, PersistentLogStore) {
        let (dir, s) = open_temp_persistent();
        s.append(run_entry(10, 1, "first-1")).unwrap();
        s.append(run_entry(10, 2, "first-2")).unwrap();
        s.append(run_entry(20, 1, "second-1")).unwrap();
        (dir, s)
    }

    fn texts(log: &RunLog) -> Vec<&str> {
        log.entries.iter().map(|e| e.data.as_str()).collect()
    }

    #[test]
    fn persistent_second_run_does_not_overwrite_the_first() {
        let (_dir, s) = two_runs();
        assert_eq!(s.get("j1").unwrap().len(), 3);
    }

    #[test]
    fn rerun_printing_less_shows_only_its_own_output() {
        let (_dir, s) = two_runs();

        let current = select_run(s.get("j1").unwrap(), Some(20), true, None);
        assert_eq!(texts(&current), ["second-1"]);
        assert_eq!(current.run_id, 20);
        assert_eq!(current.runs, [10, 20]);

        let earlier = select_run(s.get("j1").unwrap(), Some(20), true, Some(10));
        assert_eq!(texts(&earlier), ["first-1", "first-2"]);
    }

    #[test]
    fn ended_run_that_printed_nothing_shows_nothing() {
        let stored = vec![run_entry(10, 1, "first")];

        let ended = select_run(stored.clone(), Some(20), true, None);
        assert!(ended.entries.is_empty());
        assert_eq!(ended.run_id, 20);
        assert_eq!(ended.runs, [10]);

        assert_eq!(select_run(stored.clone(), Some(20), false, None).run_id, 10);
        assert_eq!(select_run(stored, None, true, None).run_id, 10);
    }

    #[test]
    fn untagged_output_still_shows_for_a_tagged_job() {
        let stored = vec![run_entry(0, 1, "old")];
        let shown = select_run(stored, Some(20), true, None);
        assert_eq!(texts(&shown), ["old"]);
    }

    #[test]
    fn reconcile_keeps_tagged_entries() {
        let (_dir, persistent) = open_temp_persistent();
        let mem = MemLogStore::new();
        let stores: [&dyn Reconcilable; 2] = [&persistent, &mem];
        for s in stores {
            let mut old = run_entry(10, 1, "old");
            old.timestamp = now_nanos() - 10_000_000_000;
            s.append(old).unwrap();

            let (deleted, scanned) = s
                .reconcile_confirmed(1_000_000_000, &|_, _| Ok(true))
                .unwrap();
            assert_eq!(deleted, 0);
            assert_eq!(scanned, 1);
            assert_eq!(s.get("j1").unwrap().len(), 1);
        }
    }

    #[test]
    fn entry_without_run_id_decodes_as_untagged() {
        let old = br#"{"job_id":"j1","seq":1,"data":"x","timestamp":5}"#;
        let entry: LogEntry = serde_json::from_slice(old).unwrap();
        assert_eq!(entry.run_id, 0);
    }

    #[test]
    fn mem_append_and_get() {
        let s = MemLogStore::new();
        s.append(entry("j1", 1, "hello")).unwrap();
        s.append(entry("j1", 2, "world")).unwrap();

        let entries = s.get("j1").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].data, "hello");
        assert_eq!(entries[1].data, "world");
    }

    #[test]
    fn mem_get_empty() {
        let s = MemLogStore::new();
        assert!(s.get("nonexistent").unwrap().is_empty());
    }

    #[test]
    fn mem_separate_jobs() {
        let s = MemLogStore::new();
        s.append(entry("j1", 1, "j1-data")).unwrap();
        s.append(entry("j2", 1, "j2-data")).unwrap();

        assert_eq!(s.get("j1").unwrap()[0].data, "j1-data");
        assert_eq!(s.get("j2").unwrap()[0].data, "j2-data");
    }

    #[test]
    fn mem_reconcile_deletes_confirmed_old_entries() {
        let s = MemLogStore::new();
        let mut old = entry("j1", 1, "old");
        old.timestamp = now_nanos() - 10_000_000_000; // 10s ago
        s.append(old).unwrap();

        let (deleted, scanned) = s
            .reconcile_confirmed(1_000_000_000, &|_, _| Ok(true))
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(scanned, 1);
        assert!(s.get("j1").unwrap().is_empty());
    }

    #[test]
    fn mem_reconcile_skips_entries_younger_than_min_age() {
        let s = MemLogStore::new();
        s.append(entry("j1", 1, "fresh")).unwrap();

        let (deleted, scanned) = s
            .reconcile_confirmed(3_600_000_000_000, &|_, _| Ok(true))
            .unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(scanned, 1); // scanned counts every decoded entry, age check only gates deletion
        assert_eq!(s.get("j1").unwrap().len(), 1);
    }

    #[test]
    fn mem_reconcile_keeps_unconfirmed_entries() {
        let s = MemLogStore::new();
        let mut old = entry("j1", 1, "old");
        old.timestamp = now_nanos() - 10_000_000_000;
        s.append(old).unwrap();

        let (deleted, scanned) = s
            .reconcile_confirmed(1_000_000_000, &|_, _| Ok(false))
            .unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(scanned, 1);
        assert_eq!(s.get("j1").unwrap().len(), 1);
    }

    #[test]
    fn mem_reconcile_confirmed_fn_none_required_via_type_system() {
        // Rust's non-nullable-by-default trait signature makes the Go
        // version's `confirmedFn == nil` runtime check unrepresentable —
        // callers can't pass "no callback" at all.
        let s = MemLogStore::new();
        assert_eq!(s.reconcile_confirmed(0, &|_, _| Ok(false)).unwrap(), (0, 0));
    }

    fn open_temp_persistent() -> (tempfile::TempDir, PersistentLogStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(PersistenceStore::open(dir.path().join("db")).expect("open"));
        (dir, PersistentLogStore::new(db))
    }

    #[test]
    fn persistent_append_and_get() {
        let (_dir, s) = open_temp_persistent();
        s.append(entry("j1", 1, "hello")).unwrap();
        s.append(entry("j1", 2, "world")).unwrap();

        let entries = s.get("j1").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].data, "hello");
        assert_eq!(entries[1].data, "world");
    }

    #[test]
    fn persistent_chunk_expires_after_retention() {
        let (_dir, s) = open_temp_persistent();
        let s = s.with_retention(Duration::from_millis(50));
        s.append(entry("j1", 1, "hello")).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(s.get("j1").unwrap().is_empty());
    }

    #[test]
    fn persistent_new_retains_for_seven_days() {
        let (_dir, s) = open_temp_persistent();
        assert_eq!(s.retention, Duration::from_secs(604800));
    }

    #[test]
    fn persistent_get_excludes_a_job_sharing_the_prefix() {
        let (_dir, s) = open_temp_persistent();
        s.append(entry("wf1/build", 1, "workflow")).unwrap();
        s.append(entry("wf1", 1, "plain")).unwrap();

        let plain = s.get("wf1").unwrap();
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].data, "plain");
        let step = s.get("wf1/build").unwrap();
        assert_eq!(step.len(), 1);
        assert_eq!(step[0].data, "workflow");
    }

    #[test]
    fn persistent_reconcile_deletes_confirmed_old_entries() {
        let (_dir, s) = open_temp_persistent();
        let mut old = entry("j1", 1, "old");
        old.timestamp = now_nanos() - 10_000_000_000;
        s.append(old).unwrap();
        s.append(entry("j1", 2, "fresh")).unwrap();

        let (deleted, scanned) = s
            .reconcile_confirmed(1_000_000_000, &|_, seq| Ok(seq == 1))
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(scanned, 2); // both entries are scanned; "fresh" is just too young to delete

        let remaining = s.get("j1").unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].data, "fresh");
    }

    #[test]
    fn persistent_reconcile_corrupt_entry_is_skipped_not_deleted() {
        let (_dir, s) = open_temp_persistent();
        let key = helion_persistence::log_key("j1", 1);
        s.db.put_raw(&key, b"not json").unwrap();

        let (deleted, scanned) = s.reconcile_confirmed(0, &|_, _| Ok(true)).unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(scanned, 1); // counted as scanned even though undecodable, matching the Go original
                                // Still present — corrupt entries are left for the store's own TTL/GC.
        assert_eq!(s.db.get_raw(&key).unwrap(), b"not json");
    }
}
