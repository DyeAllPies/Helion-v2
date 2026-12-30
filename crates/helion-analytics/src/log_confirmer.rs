//! Feature 28 — implementation of [`helion_logstore::PgLogConfirmer`]
//! backed by the `job_log_entries` table and, for lines that name their run,
//! `job_log_run_entries`. Replaces
//! `internal/analytics/log_confirmer.go`. The `helion-logstore`
//! reconciler calls `confirm_log_batch` to learn which log-store
//! entries have already been durably persisted to PostgreSQL so they
//! can be freed from the local store.
//!
//! Kept in `helion-analytics` (not `helion-logstore`) so the log store
//! itself does not need to depend on `sqlx`/Postgres — mirrors the Go
//! package split, which kept this out of `internal/logstore` to avoid
//! an import cycle; here it's purely a dependency-weight boundary.

use std::collections::{HashMap, HashSet};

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

    /// The `job_log_run_entries` rows matching the positionally-paired
    /// arrays, as `(job_id, run_id, seq, occurred_at in Unix microseconds)`.
    async fn confirm_runs(
        &self,
        job_ids: &[String],
        run_ids: &[i64],
        seqs: &[i64],
    ) -> Result<Vec<(String, i64, i64, i64)>, sqlx::Error>;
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

    async fn confirm_runs(
        &self,
        job_ids: &[String],
        run_ids: &[i64],
        seqs: &[i64],
    ) -> Result<Vec<(String, i64, i64, i64)>, sqlx::Error> {
        sqlx::query_as(
            r#"
            SELECT input.job_id, input.run_id, input.seq,
                   (EXTRACT(EPOCH FROM j.occurred_at) * 1000000)::bigint
              FROM (
                SELECT UNNEST($1::text[])   AS job_id,
                       UNNEST($2::bigint[]) AS run_id,
                       UNNEST($3::bigint[]) AS seq
              ) AS input
              JOIN job_log_run_entries j
                ON j.job_id = input.job_id
               AND j.run_id = input.run_id
               AND j.seq = input.seq
            "#,
        )
        .bind(job_ids)
        .bind(run_ids)
        .bind(seqs)
        .fetch_all(self)
        .await
    }
}

/// Implements [`PgLogConfirmer`] against the live log tables.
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
    /// At most one query per table per call: `UNNEST` pairs the arrays
    /// positionally so the whole batch rides the wire in a single
    /// round-trip. A candidate with no proof is simply absent from the
    /// returned map — the reconciler's default-false lookup handles it.
    /// A candidate with a run needs a row written no earlier than itself
    /// (the column holds microseconds).
    async fn confirm_log_batch(
        &self,
        candidates: &[LogEntryKey],
    ) -> Result<HashMap<LogEntryKey, bool>, ConfirmError> {
        let query_error = |e| ConfirmError(format!("ConfirmLogBatch query: {e}"));
        let (untagged, tagged): (Vec<&LogEntryKey>, Vec<&LogEntryKey>) =
            candidates.iter().partition(|k| k.run_id == 0);
        let mut confirmed = HashMap::new();

        if !untagged.is_empty() {
            let job_ids: Vec<String> = untagged.iter().map(|k| k.job_id.clone()).collect();
            let seqs: Vec<i64> = untagged.iter().map(|k| k.seq as i64).collect();
            let rows: HashSet<(String, i64)> = self
                .db
                .confirm(&job_ids, &seqs)
                .await
                .map_err(query_error)?
                .into_iter()
                .collect();
            for k in untagged {
                if rows.contains(&(k.job_id.clone(), k.seq as i64)) {
                    confirmed.insert(k.clone(), true);
                }
            }
        }

        if !tagged.is_empty() {
            let job_ids: Vec<String> = tagged.iter().map(|k| k.job_id.clone()).collect();
            let run_ids: Vec<i64> = tagged.iter().map(|k| k.run_id).collect();
            let seqs: Vec<i64> = tagged.iter().map(|k| k.seq as i64).collect();
            let rows: HashMap<(String, i64, i64), i64> = self
                .db
                .confirm_runs(&job_ids, &run_ids, &seqs)
                .await
                .map_err(query_error)?
                .into_iter()
                .map(|(job_id, run_id, seq, micros)| ((job_id, run_id, seq), micros))
                .collect();
            for k in tagged {
                let row = rows.get(&(k.job_id.clone(), k.run_id, k.seq as i64));
                if row.is_some_and(|&row_micros| row_micros >= k.written_at / 1000) {
                    confirmed.insert(k.clone(), true);
                }
            }
        }

        Ok(confirmed)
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
        run_rows: Vec<(String, i64, i64, i64)>,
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

        async fn confirm_runs(
            &self,
            _job_ids: &[String],
            _run_ids: &[i64],
            _seqs: &[i64],
        ) -> Result<Vec<(String, i64, i64, i64)>, sqlx::Error> {
            Ok(self.run_rows.clone())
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
                run_id: 0,
                written_at: 0,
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
                run_id: 0,
                written_at: 0,
            },
            LogEntryKey {
                job_id: "j-2".into(),
                seq: 42,
                run_id: 0,
                written_at: 0,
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
                run_id: 0,
                written_at: 0,
            },
            LogEntryKey {
                job_id: "j-2".into(),
                seq: 2,
                run_id: 0,
                written_at: 0,
            },
        ];
        let got = confirmer.confirm_log_batch(&candidates).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got.get(&LogEntryKey {
                job_id: "j-1".into(),
                seq: 1,
                run_id: 0,
                written_at: 0,
            }),
            Some(&true)
        );
        assert!(!got.contains_key(&LogEntryKey {
            job_id: "j-2".into(),
            seq: 2,
            run_id: 0,
            written_at: 0,
        }));
    }

    fn tagged(seq: u64) -> LogEntryKey {
        LogEntryKey {
            job_id: "j-1".into(),
            run_id: 10,
            seq,
            written_at: 5_000_000_999,
        }
    }

    #[tokio::test]
    async fn tagged_entry_is_confirmed_only_by_a_row_written_after_it() {
        let row = |run_id, seq, micros| ("j-1".to_string(), run_id, seq, micros);
        let confirmer = LogConfirmer::new(MockDb {
            run_rows: vec![
                row(10, 1, 4_999_999),
                row(10, 2, 5_000_000),
                row(10, 3, 5_000_001),
                row(11, 4, 5_000_001),
            ],
            ..Default::default()
        });
        let candidates = [tagged(1), tagged(2), tagged(3), tagged(4)];

        let got = confirmer.confirm_log_batch(&candidates).await.unwrap();

        assert_eq!(got, HashMap::from([(tagged(2), true), (tagged(3), true)]));
        assert!(confirmer.db.captured.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn untagged_entry_is_confirmed_under_its_own_key() {
        let key = LogEntryKey {
            job_id: "j-1".into(),
            run_id: 0,
            seq: 1,
            written_at: 5,
        };
        let confirmer = LogConfirmer::new(MockDb {
            confirmed: vec![("j-1".to_string(), 1)],
            ..Default::default()
        });

        let got = confirmer
            .confirm_log_batch(std::slice::from_ref(&key))
            .await
            .unwrap();

        assert_eq!(got, HashMap::from([(key, true)]));
    }
}
