//! Feature 28 — retention cron. Replaces `internal/analytics/retention.go`.
//!
//! The analytics store is the operational-window record; the audit log is
//! the forever-record. This module owns the once-a-day sweep that prunes
//! rows older than the configured retention window from every feature-28
//! table. Audit data is untouched.
//!
//! `spawn` returns a `RetentionHandle` whose `stop` consumes `self` — unlike
//! the Go version's `Stop()`, which had to guard against being called twice
//! or before `Start`, double-stop is a compile error here rather than a
//! runtime no-op.

use std::time::Duration;

use sqlx::PgPool;

/// `retainedTables` from the Go version: every feature-28 table the cron
/// prunes when retention is explicitly enabled.
///
/// NOTABLY ABSENT: `job_log_entries` and `job_log_run_entries`. PostgreSQL is the long-term home for
/// per-job logs, not a retention-bounded mirror — pruning it here would
/// defeat the point of storing logs in Postgres at all. See
/// `docs/architecture/persistence.md`.
pub const RETAINED_TABLES: &[&str] = &[
    "artifact_transfers",
    "auth_events",
    "registry_mutations",
    "service_probe_events",
    "submission_history",
    "unschedulable_events",
    "events",
];

/// The TIMESTAMPTZ column each table compares against `NOW() - interval`.
/// Most feature-28 tables use `occurred_at`; these two are exceptions.
fn time_column(table: &str) -> &'static str {
    match table {
        "submission_history" => "submitted_at",
        "events" => "timestamp",
        _ => "occurred_at",
    }
}

/// The narrow Exec-capable surface the cron needs, so tests can plug in a
/// mock without a live PostgreSQL.
#[async_trait::async_trait]
pub trait RetentionDb: Send + Sync {
    async fn exec(&self, sql: &str) -> Result<u64, sqlx::Error>;
}

#[async_trait::async_trait]
impl RetentionDb for PgPool {
    async fn exec(&self, sql: &str) -> Result<u64, sqlx::Error> {
        let result = sqlx::raw_sql(sql).execute(self).await?;
        Ok(result.rows_affected())
    }
}

/// One outcome of pruning a single table during a sweep.
pub struct SweepResult {
    pub table: &'static str,
    pub outcome: Result<u64, sqlx::Error>,
}

/// Runs one round of DELETEs across every table in [`RETAINED_TABLES`].
/// A failure on one table is reported in its `SweepResult` but does not
/// stop the sweep — a permission issue on one table shouldn't starve the
/// rest.
pub async fn sweep_once(db: &impl RetentionDb, retention_days: i64) -> Vec<SweepResult> {
    let mut results = Vec::with_capacity(RETAINED_TABLES.len());
    for &table in RETAINED_TABLES {
        let col = time_column(table);
        // Table/column names come from the compile-time constant list
        // above, not user input — safe to interpolate. `retention_days`
        // is an i64 interpolated directly into the interval literal.
        let sql =
            format!("DELETE FROM {table} WHERE {col} < NOW() - INTERVAL '{retention_days} days'");
        let outcome = db.exec(&sql).await;
        if let Ok(rows) = &outcome {
            if *rows > 0 {
                tracing::info!(
                    table,
                    rows_deleted = rows,
                    retention_days,
                    "analytics retention prune"
                );
            }
        } else if let Err(err) = &outcome {
            tracing::error!(table, %err, "analytics retention prune failed");
        }
        results.push(SweepResult { table, outcome });
    }
    results
}

/// Handle to a running retention cron. Dropping it without calling
/// [`stop`](Self::stop) aborts the background task.
pub struct RetentionHandle {
    task: tokio::task::JoinHandle<()>,
}

impl RetentionHandle {
    /// Cancels the cron and waits for the in-flight sweep (if any) to
    /// observe cancellation. Consumes `self`, so a second `stop()` call is
    /// a compile error rather than a runtime no-op.
    pub async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Spawns the retention cron: an initial sweep immediately (so a freshly
/// restarted coordinator with stale rows doesn't wait 24h to cull them),
/// then one sweep per `interval` thereafter.
///
/// `retention_days <= 0` means "retention disabled" — returns `None` and
/// logs a warning rather than spawning a no-op task.
pub fn spawn<DB>(db: DB, retention_days: i64) -> Option<RetentionHandle>
where
    DB: RetentionDb + 'static,
{
    spawn_with_interval(db, retention_days, Duration::from_secs(24 * 60 * 60))
}

fn spawn_with_interval<DB>(
    db: DB,
    retention_days: i64,
    interval: Duration,
) -> Option<RetentionHandle>
where
    DB: RetentionDb + 'static,
{
    if retention_days <= 0 {
        tracing::warn!("analytics retention cron disabled (retention_days <= 0)");
        return None;
    }

    let task = tokio::spawn(async move {
        sweep_once(&db, retention_days).await;
        let mut ticker = tokio::time::interval(interval);
        ticker.tick().await; // first tick fires immediately; already swept above
        loop {
            ticker.tick().await;
            sweep_once(&db, retention_days).await;
        }
    });

    Some(RetentionHandle { task })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockDb {
        execs: Mutex<Vec<String>>,
        fail_table: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl RetentionDb for MockDb {
        async fn exec(&self, sql: &str) -> Result<u64, sqlx::Error> {
            self.execs.lock().unwrap().push(sql.to_string());
            if let Some(fail) = self.fail_table {
                if sql.contains(&format!("DELETE FROM {fail} ")) {
                    return Err(sqlx::Error::RowNotFound);
                }
            }
            Ok(17)
        }
    }

    #[test]
    fn never_prunes_job_logs() {
        assert!(!RETAINED_TABLES.contains(&"job_log_entries"));
        assert!(!RETAINED_TABLES.contains(&"job_log_run_entries"));
    }

    #[tokio::test]
    async fn sweep_covers_every_table() {
        let db = MockDb::default();
        sweep_once(&db, 30).await;
        let execs = db.execs.lock().unwrap();
        for table in RETAINED_TABLES {
            assert!(
                execs
                    .iter()
                    .any(|s| s.contains(&format!("DELETE FROM {table} "))),
                "no DELETE for table {table}"
            );
        }
    }

    #[tokio::test]
    async fn uses_correct_time_column() {
        let db = MockDb::default();
        sweep_once(&db, 60).await;
        let execs = db.execs.lock().unwrap();
        let cases: &[(&str, &str)] = &[
            ("submission_history", "submitted_at"),
            ("events", "timestamp"),
            ("auth_events", "occurred_at"),
            ("artifact_transfers", "occurred_at"),
            ("service_probe_events", "occurred_at"),
            ("unschedulable_events", "occurred_at"),
            ("registry_mutations", "occurred_at"),
        ];
        for (table, col) in cases {
            assert!(
                execs
                    .iter()
                    .any(|s| s.contains(&format!("DELETE FROM {table} WHERE {col} < "))),
                "table {table}: no DELETE using time column {col}"
            );
        }
    }

    #[tokio::test]
    async fn error_on_one_table_continues() {
        let db = MockDb {
            fail_table: Some("events"),
            ..Default::default()
        };
        let results = sweep_once(&db, 30).await;
        for r in &results {
            if r.table == "events" {
                assert!(r.outcome.is_err());
            } else {
                assert!(r.outcome.is_ok(), "table {} should have succeeded", r.table);
            }
        }
    }

    #[tokio::test]
    async fn disabled_when_retention_days_not_positive() {
        let db = MockDb::default();
        assert!(spawn_with_interval(db, 0, Duration::from_millis(10)).is_none());
    }

    #[tokio::test]
    async fn spawn_runs_initial_sweep_immediately() {
        let db = std::sync::Arc::new(MockDb::default());
        // spawn_with_interval takes ownership; route through an Arc-wrapping
        // shim so the test can still inspect execs after stop().
        struct ArcDb(std::sync::Arc<MockDb>);
        #[async_trait::async_trait]
        impl RetentionDb for ArcDb {
            async fn exec(&self, sql: &str) -> Result<u64, sqlx::Error> {
                self.0.exec(sql).await
            }
        }
        let handle = spawn_with_interval(ArcDb(db.clone()), 30, Duration::from_secs(3600)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.stop().await;

        let execs = db.execs.lock().unwrap();
        assert!(
            !execs.is_empty(),
            "expected the initial sweep to run before the first tick"
        );
    }
}
