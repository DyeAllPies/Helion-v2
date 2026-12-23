//! Feature 28 — implementation of [`helion_logstore::PgLogConfirmer`]
//! backed by the `job_log_entries` table. Replaces
//! `internal/analytics/log_confirmer.go`. The `helion-logstore`
//! reconciler calls `confirm_log_batch` to learn which log-store
//! entries have already been durably persisted to PostgreSQL so they
//! can be freed from the local store.
//!
//! Kept in `helion-analytics` (not `helion-logstore`) so the log store
//! itself does not need to depend on `sqlx`/Postgres — mirrors the Go
//! package split, which kept this out of `internal/logstore` to avoid
//! an import cycle; here it's purely a dependency-weight boundary.

use std::collections::HashMap;

use helion_logstore::{ConfirmError, LogEntryKey, PgLogConfirmer};
use sqlx::PgPool;

/// The narrow query surface [`LogConfirmer`] needs, so tests can plug in
/// a mock without a live PostgreSQL — mirrors `retention::RetentionDb`.
#[async_trait::async_trait]
pub trait ConfirmDb: Send + Sync {
    /// Returns the `(job_id, seq)` pairs out of the positionally-paired
    /// `job_ids`/`seqs` arrays that exist in `job_log_entries`.
    async fn confirm(
        &self,
        job_ids: &[String],
        seqs: &[i64],
    ) -> Result<Vec<(String, i64)>, sqlx::Error>;
}

#[async_trait::async_trait]
impl ConfirmDb for PgPool {
    async fn confirm(
        &self,
        job_ids: &[String],
        seqs: &[i64],
    ) -> Result<Vec<(String, i64)>, sqlx::Error> {
        sqlx::query_as(
            r#"
            SELECT input.job_id, input.seq
              FROM (
                SELECT UNNEST($1::text[])   AS job_id,
                       UNNEST($2::bigint[]) AS seq
              ) AS input
              JOIN job_log_entries j
                ON j.job_id = input.job_id AND j.seq = input.seq
            "#,
        )
        .bind(job_ids)
        .bind(seqs)
        .fetch_all(self)
        .await
    }
}

/// Implements [`PgLogConfirmer`] against a live `job_log_entries` table.
pub struct LogConfirmer<DB: ConfirmDb = PgPool> {
    db: DB,
}

impl<DB: ConfirmDb> LogConfirmer<DB> {
    pub fn new(db: DB) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait]
impl<DB: ConfirmDb> PgLogConfirmer for LogConfirmer<DB> {
    /// One query per call: `UNNEST` pairs the job_id/seq arrays
    /// positionally so the whole batch rides the wire in a single
    /// round-trip, then joins against `job_log_entries`. Any input pair
    /// with no matching row is simply absent from the returned map —
    /// the reconciler's default-false lookup handles it.
    async fn confirm_log_batch(
        &self,
        candidates: &[LogEntryKey],
    ) -> Result<HashMap<LogEntryKey, bool>, ConfirmError> {
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }
        let job_ids: Vec<String> = candidates.iter().map(|k| k.job_id.clone()).collect();
        let seqs: Vec<i64> = candidates.iter().map(|k| k.seq as i64).collect();

        let rows = self
            .db
            .confirm(&job_ids, &seqs)
            .await
            .map_err(|e| ConfirmError(format!("ConfirmLogBatch query: {e}")))?;

        Ok(rows
            .into_iter()
            .map(|(job_id, seq)| {
                (
                    LogEntryKey {
                        job_id,
                        seq: seq as u64,
                    },
                    true,
                )
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockDb {
        confirmed: Vec<(String, i64)>,
        fail: bool,
        captured: Mutex<Option<(Vec<String>, Vec<i64>)>>,
    }

    #[async_trait::async_trait]
    impl ConfirmDb for MockDb {
        async fn confirm(
            &self,
            job_ids: &[String],
            seqs: &[i64],
        ) -> Result<Vec<(String, i64)>, sqlx::Error> {
            *self.captured.lock().unwrap() = Some((job_ids.to_vec(), seqs.to_vec()));
            if self.fail {
                return Err(sqlx::Error::RowNotFound);
            }
            Ok(self.confirmed.clone())
        }
    }

    #[tokio::test]
    async fn empty_candidates_short_circuits_without_query() {
        let confirmer = LogConfirmer::new(MockDb::default());
        let got = confirmer.confirm_log_batch(&[]).await.unwrap();
        assert!(got.is_empty());
    }

    #[tokio::test]
    async fn query_error_propagates() {
        let confirmer = LogConfirmer::new(MockDb {
            fail: true,
            ..Default::default()
        });
        let err = confirmer
            .confirm_log_batch(&[LogEntryKey {
                job_id: "j1".into(),
                seq: 1,
            }])
            .await
            .unwrap_err();
        assert!(err.0.contains("ConfirmLogBatch query"));
    }

    #[tokio::test]
    async fn sends_both_arrays_positionally() {
        let db = MockDb::default();
        let confirmer = LogConfirmer::new(db);
        let candidates = vec![
            LogEntryKey {
                job_id: "j-1".into(),
                seq: 1,
            },
            LogEntryKey {
                job_id: "j-2".into(),
                seq: 42,
            },
        ];
        confirmer.confirm_log_batch(&candidates).await.unwrap();

        let captured = confirmer.db.captured.lock().unwrap().clone().unwrap();
        assert_eq!(captured.0, vec!["j-1".to_string(), "j-2".to_string()]);
        assert_eq!(captured.1, vec![1, 42]);
    }

    #[tokio::test]
    async fn unconfirmed_pairs_absent_from_map() {
        let confirmer = LogConfirmer::new(MockDb {
            confirmed: vec![("j-1".to_string(), 1)],
            ..Default::default()
        });
        let candidates = vec![
            LogEntryKey {
                job_id: "j-1".into(),
                seq: 1,
            },
            LogEntryKey {
                job_id: "j-2".into(),
                seq: 2,
            },
        ];
        let got = confirmer.confirm_log_batch(&candidates).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got.get(&LogEntryKey {
                job_id: "j-1".into(),
                seq: 1
            }),
            Some(&true)
        );
        assert!(!got.contains_key(&LogEntryKey {
            job_id: "j-2".into(),
            seq: 2
        }));
    }
}
