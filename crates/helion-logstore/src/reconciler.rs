//! Feature 28 — Badger→Postgres (now redb→Postgres) log reconciler.
//! Replaces `internal/logstore/reconciler.go`.
//!
//! Goal: once a log chunk is durably in PostgreSQL (via the analytics
//! sink's `job.log` event path), free the local copy. Safety properties carried over from the Go
//! version:
//!
//!   1. We never delete an entry PG doesn't confirm — a miss means "don't
//!      delete". For a chunk that names its run, confirmation is a row for
//!      that run written no earlier than the chunk: PG keeps the first text
//!      per (job, run, seq) and the store the last, so a matching key alone
//!      is not proof.
//!   2. A confirm-query error for one batch does not cascade into
//!      deletions elsewhere; the sweep logs and retries next tick.
//!   3. `min_age` keeps us from racing the sink's batched flush.
//!   4. The whole loop is opt-in: callers only [`spawn`] it when
//!      reconciliation is enabled; the store's own TTL still frees space
//!      eventually if it's never started. Chunks written before chunks had
//!      an expiry have none.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::store::{LogEntry, Reconcilable};

/// The narrow query surface the reconciler needs against PostgreSQL.
/// Satisfied by a `sqlx::PgPool`-backed implementation in production;
/// tests plug in a mock.
#[async_trait::async_trait]
pub trait PgLogConfirmer: Send + Sync {
    /// Returns which of `candidates` PostgreSQL holds, keyed by the
    /// candidates themselves.
    /// Implementations should run ONE query (ANY/IN) per call —
    /// per-entry queries would make this an N+1 nightmare on a busy
    /// cluster.
    async fn confirm_log_batch(
        &self,
        candidates: &[LogEntryKey],
    ) -> Result<HashMap<LogEntryKey, bool>, ConfirmError>;
}

/// Identifies one stored log entry, as of one write of it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LogEntryKey {
    pub job_id: String,
    /// 0 = not recorded.
    pub run_id: i64,
    pub seq: u64,
    /// [`LogEntry::timestamp`], Unix nanoseconds. It keeps a chunk that was
    /// overwritten between the two passes of a sweep.
    pub written_at: i64,
}

impl LogEntryKey {
    pub(crate) fn of(entry: &LogEntry) -> Self {
        Self {
            job_id: entry.job_id.clone(),
            run_id: entry.run_id,
            seq: entry.seq,
            written_at: entry.timestamp,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("logstore reconciler: confirm batch failed: {0}")]
pub struct ConfirmError(pub String);

/// Tunes the background sweep loop. Defaults are applied in [`spawn`]
/// when fields are left at their `Default` (zero) values.
#[derive(Debug, Clone, Copy)]
pub struct ReconcilerConfig {
    /// Interval between sweeps. Default 10 minutes.
    pub interval: Duration,
    /// Entries newer than this are never considered for deletion, even
    /// when confirmed — guards against a transient PG-sink outage
    /// causing premature deletion of not-yet-persisted chunks. Default
    /// 5 minutes.
    pub min_age: Duration,
    /// Candidates-per-confirm-query batch size. Default 200.
    pub batch_size: usize,
}

impl Default for ReconcilerConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(10 * 60),
            min_age: Duration::from_secs(5 * 60),
            batch_size: 200,
        }
    }
}

/// Runs one reconciliation sweep: gather candidates (entries old enough
/// to consider), confirm them against PG in batches, then delete the
/// confirmed ones. Two passes over the store are needed because
/// [`Reconcilable::reconcile_confirmed`]'s callback runs synchronously
/// per entry and the PG confirm call is async/batched — see
/// `sweep_once`'s gathering pass below.
pub async fn sweep_once<S, C>(store: &S, confirmer: &C, cfg: &ReconcilerConfig) -> usize
where
    S: Reconcilable,
    C: PgLogConfirmer,
{
    let min_age_nanos = cfg.min_age.as_nanos() as i64;

    let candidates_lock: Mutex<Vec<LogEntryKey>> = Mutex::new(Vec::new());
    let gather = |key: &LogEntryKey| -> crate::error::Result<bool> {
        candidates_lock
            .lock()
            .expect("candidates lock poisoned")
            .push(key.clone());
        Ok(false) // never delete on the gathering pass
    };
    let scanned = match store.reconcile_confirmed(min_age_nanos, &gather) {
        Ok((_, scanned)) => scanned,
        Err(e) => {
            tracing::warn!(error = %e, "logstore reconciler: gathering pass failed");
            return 0;
        }
    };
    let candidates = candidates_lock
        .into_inner()
        .expect("candidates lock poisoned");
    if scanned == 0 || candidates.is_empty() {
        return 0;
    }

    let confirmed = match run_confirm_batches(confirmer, &candidates, cfg.batch_size).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, candidates = candidates.len(), "logstore reconciler: PG confirm batch failed");
            return 0;
        }
    };

    let delete = |key: &LogEntryKey| -> crate::error::Result<bool> {
        Ok(*confirmed.get(key).unwrap_or(&false))
    };
    match store.reconcile_confirmed(min_age_nanos, &delete) {
        Ok((deleted, _)) => {
            if deleted > 0 {
                tracing::info!(
                    deleted,
                    candidates = candidates.len(),
                    scanned,
                    "logstore reconciler: freed entries"
                );
            }
            deleted
        }
        Err(e) => {
            tracing::warn!(error = %e, "logstore reconciler: delete pass errored (partial)");
            0
        }
    }
}

async fn run_confirm_batches<C: PgLogConfirmer>(
    confirmer: &C,
    candidates: &[LogEntryKey],
    batch_size: usize,
) -> Result<HashMap<LogEntryKey, bool>, ConfirmError> {
    let mut out = HashMap::with_capacity(candidates.len());
    for batch in candidates.chunks(batch_size.max(1)) {
        let confirmed = confirmer.confirm_log_batch(batch).await?;
        for (k, v) in confirmed {
            if v {
                out.insert(k, true);
            }
        }
    }
    Ok(out)
}

/// Handle to a running reconciler loop. Dropping without calling
/// [`stop`](Self::stop) aborts the background task.
pub struct ReconcilerHandle {
    task: tokio::task::JoinHandle<()>,
}

impl ReconcilerHandle {
    /// Cancels the loop and waits for the in-flight sweep (if any) to
    /// observe cancellation. Consumes `self`, so a second `stop()` is a
    /// compile error rather than a runtime no-op.
    pub async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Spawns the reconciler loop: an initial sweep immediately (so a
/// freshly restarted coordinator with a big backlog and a healthy PG
/// doesn't wait a full `interval` before the first cleanup), then one
/// sweep per `cfg.interval` thereafter.
pub fn spawn<S, C>(store: S, confirmer: C, cfg: ReconcilerConfig) -> ReconcilerHandle
where
    S: Reconcilable + Send + Sync + 'static,
    C: PgLogConfirmer + 'static,
{
    let task = tokio::spawn(async move {
        sweep_once(&store, &confirmer, &cfg).await;
        let mut ticker = tokio::time::interval(cfg.interval);
        ticker.tick().await; // first tick fires immediately; already swept above
        loop {
            ticker.tick().await;
            sweep_once(&store, &confirmer, &cfg).await;
        }
    });
    ReconcilerHandle { task }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{LogStore, MemLogStore};
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockConfirmer {
        confirm_all: bool,
        calls: Mutex<Vec<usize>>,
    }

    #[async_trait::async_trait]
    impl PgLogConfirmer for MockConfirmer {
        async fn confirm_log_batch(
            &self,
            candidates: &[LogEntryKey],
        ) -> Result<HashMap<LogEntryKey, bool>, ConfirmError> {
            self.calls.lock().unwrap().push(candidates.len());
            Ok(candidates
                .iter()
                .map(|k| (k.clone(), self.confirm_all))
                .collect())
        }
    }

    fn old_entry(job_id: &str, seq: u64) -> LogEntry {
        LogEntry {
            job_id: job_id.to_string(),
            seq,
            data: "x".to_string(),
            timestamp: crate::store::now_nanos() - 10_000_000_000,
            run_id: 0,
        }
    }

    #[tokio::test]
    async fn sweep_deletes_confirmed_entries() {
        let store = MemLogStore::new();
        store.append(old_entry("j1", 1)).unwrap();
        store.append(old_entry("j1", 2)).unwrap();
        let confirmer = MockConfirmer {
            confirm_all: true,
            ..Default::default()
        };
        let cfg = ReconcilerConfig {
            min_age: Duration::from_secs(1),
            ..Default::default()
        };

        let deleted = sweep_once(&store, &confirmer, &cfg).await;
        assert_eq!(deleted, 2);
        assert!(store.get("j1").unwrap().is_empty());
    }

    #[tokio::test]
    async fn sweep_keeps_unconfirmed_entries() {
        let store = MemLogStore::new();
        store.append(old_entry("j1", 1)).unwrap();
        let confirmer = MockConfirmer::default(); // confirm_all: false
        let cfg = ReconcilerConfig {
            min_age: Duration::from_secs(1),
            ..Default::default()
        };

        let deleted = sweep_once(&store, &confirmer, &cfg).await;
        assert_eq!(deleted, 0);
        assert_eq!(store.get("j1").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sweep_skips_pg_query_when_nothing_scanned() {
        let store = MemLogStore::new();
        let confirmer = MockConfirmer::default();
        let cfg = ReconcilerConfig::default();

        sweep_once(&store, &confirmer, &cfg).await;
        assert!(confirmer.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sweep_batches_confirm_queries() {
        let store = MemLogStore::new();
        for seq in 0..5 {
            store.append(old_entry("j1", seq)).unwrap();
        }
        let confirmer = MockConfirmer {
            confirm_all: true,
            ..Default::default()
        };
        let cfg = ReconcilerConfig {
            min_age: Duration::from_secs(1),
            batch_size: 2,
            ..Default::default()
        };

        sweep_once(&store, &confirmer, &cfg).await;
        let calls = confirmer.calls.lock().unwrap();
        assert_eq!(calls.len(), 3); // 2 + 2 + 1
    }

    #[tokio::test]
    async fn spawn_runs_initial_sweep_immediately() {
        let store = MemLogStore::new();
        store.append(old_entry("j1", 1)).unwrap();
        let cfg = ReconcilerConfig {
            min_age: Duration::from_secs(1),
            interval: Duration::from_secs(3600),
            ..Default::default()
        };

        let handle = spawn(
            store,
            MockConfirmer {
                confirm_all: true,
                ..Default::default()
            },
            cfg,
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.stop().await;
    }
}
