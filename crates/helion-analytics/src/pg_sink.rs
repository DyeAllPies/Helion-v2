//! [`PgSink`]: the real [`crate::sink::SinkDb`] implementation — one
//! Postgres transaction per flush, inserting the raw event batch and
//! upserting the feature-28 summary tables. Replaces the per-event-type
//! upsert functions in `internal/analytics/sink.go` /
//! `sink_unified.go`.
//!
//! Every upsert here keeps the Go original's exact SQL text and NULL/
//! empty-string handling per column — this is a serialization-parity
//! surface (dashboard queries and the retention cron depend on the
//! existing column semantics), not a place for "cleaner" defaults.
//! Exception (#309): `upsert_job_submitted` binds a missing priority as
//! NULL and then only fills an empty `submitted_at`.

use std::collections::HashSet;

use helion_events::{topics, Event as BusEvent};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::extract::{extract_bool, extract_i32, extract_i64, extract_str, sanitise_ip, truncate};
use crate::sink::SinkDb;

/// The canonical string for the hash-actor PII mode (feature 28). Any
/// other [`PiiConfig::mode`] value — including the default empty
/// string — stores identity values in plaintext.
pub const PII_MODE_HASH_ACTOR: &str = "hash_actor";

/// The top-level event fields that name a person (or a node or service
/// principal, or a certificate). A new event field that names a person
/// goes here, so that hash-actor mode hashes it in `events.data`.
const IDENTITY_KEYS: &[&str] = &[
    "actor",
    "owner_principal",
    "resource_owner",
    "operator_cn",
    "common_name",
    "subject",
    "bound_to_cert_cn",
    "required_cn",
    "observed_cn",
    "registered_by",
    "revoked_by",
];

/// Feature 28 PII-hashing policy. When `mode == PII_MODE_HASH_ACTOR`,
/// [`PgSink`] writes `sha256(salt || raw)` instead of the raw value into
/// the `actor` and `operator_cn` columns,
/// `workflow_outcomes.owner_principal` and the identity fields of
/// `events.data`, and leaves an authz denial's `reason` out of
/// `events.data`. Other columns and fields, IP addresses among them, are
/// stored as they arrive. An empty `salt` still hashes
/// (bound-same-actor for trend graphs) but is trivially brute-forceable
/// against a short subject list — callers should warn on that
/// combination at startup, same as the Go original's boot log.
#[derive(Debug, Clone, Default)]
pub struct PiiConfig {
    pub mode: String,
    pub salt: String,
}

impl PiiConfig {
    fn hash_actor_if_enabled(&self, raw: &str) -> String {
        if raw.is_empty() || self.mode != PII_MODE_HASH_ACTOR {
            return raw.to_string();
        }
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update(raw.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// The `events.data` value to store for an event. In hash-actor mode
    /// each [`IDENTITY_KEYS`] string is hashed as the columns are (top
    /// level only), and an authz denial loses its `reason`, which quotes
    /// principal ids.
    fn stored_event_data(&self, topic: &str, data: &Value) -> Value {
        let mut stored = data.clone();
        if self.mode != PII_MODE_HASH_ACTOR {
            return stored;
        }
        if let Some(map) = stored.as_object_mut() {
            for key in IDENTITY_KEYS {
                if let Some(Value::String(s)) = map.get_mut(*key) {
                    *s = self.hash_actor_if_enabled(s);
                }
            }
            if topic == "audit.authz_deny" {
                map.remove("reason");
            }
        }
        stored
    }
}

/// Writes analytics event batches to PostgreSQL.
pub struct PgSink {
    pool: PgPool,
    pii: PiiConfig,
}

impl PgSink {
    pub fn new(pool: PgPool, pii: PiiConfig) -> Self {
        Self { pool, pii }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[async_trait::async_trait]
impl SinkDb for PgSink {
    async fn flush_batch(&self, batch: &[BusEvent]) -> Result<(), sqlx::Error> {
        if batch.is_empty() {
            return Ok(());
        }
        // Taken once: `event_uuid` is random for an unparseable id.
        let ids: Vec<uuid::Uuid> = batch.iter().map(|e| event_uuid(&e.id)).collect();
        let mut tx = self.pool.begin().await?;
        let mut added = insert_events(&mut tx, &self.pii, batch, &ids).await?;
        for (evt, id) in batch.iter().zip(&ids) {
            // Counters add and `auth_events` appends on every call, so only a
            // newly inserted event gets a summary step. The insert and the
            // summaries share one transaction: an id already in `events` has
            // had its step, and a summary error rolls the insert back too.
            // `remove` gives an id that is twice in one batch a single step.
            if added.remove(id) {
                self.upsert_summary(&mut tx, evt).await?;
            }
        }
        tx.commit().await
    }
}

fn event_uuid(id: &str) -> uuid::Uuid {
    id.parse().unwrap_or_else(|_| uuid::Uuid::new_v4())
}

fn opt(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn opt_i32(n: i32) -> Option<i32> {
    if n == 0 {
        None
    } else {
        Some(n)
    }
}

fn opt_i64(n: i64) -> Option<i64> {
    if n == 0 {
        None
    } else {
        Some(n)
    }
}

/// The run a `job.log` event names, carried as a string; 0 = none.
fn log_run_id(data: &Value) -> i64 {
    data.get("run_id")
        .and_then(Value::as_str)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Batch-inserts rows into the `events` table via a single multi-row
/// `INSERT ... ON CONFLICT (id) DO NOTHING RETURNING id`, with `ids[i]` as
/// the id of `batch[i]`. Returns the ids of the rows it added, so that the
/// caller can leave the summaries of already stored events alone.
async fn insert_events(
    tx: &mut Transaction<'_, Postgres>,
    pii: &PiiConfig,
    batch: &[BusEvent],
    ids: &[uuid::Uuid],
) -> Result<HashSet<uuid::Uuid>, sqlx::Error> {
    let mut qb = QueryBuilder::<Postgres>::new(
        "INSERT INTO events (id, event_type, timestamp, data, job_id, node_id, workflow_id) ",
    );
    qb.push_values(batch.iter().zip(ids), |mut b, (evt, id)| {
        b.push_bind(*id)
            .push_bind(evt.topic.clone())
            .push_bind(evt.timestamp)
            .push_bind(pii.stored_event_data(&evt.topic, &evt.data))
            .push_bind(extract_str(&evt.data, "job_id"))
            .push_bind(extract_str(&evt.data, "node_id"))
            .push_bind(extract_str(&evt.data, "workflow_id"));
    });
    qb.push(" ON CONFLICT (id) DO NOTHING RETURNING id");
    let added = qb
        .build_query_scalar::<uuid::Uuid>()
        .fetch_all(&mut **tx)
        .await?;
    Ok(added.into_iter().collect())
}

impl PgSink {
    async fn upsert_summary(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        match evt.topic.as_str() {
            topics::JOB_SUBMITTED => self.upsert_job_submitted(tx, evt).await,
            topics::JOB_TRANSITION => self.upsert_job_transition(tx, evt).await,
            topics::JOB_COMPLETED => self.upsert_job_completed(tx, evt).await,
            topics::JOB_FAILED => self.upsert_job_failed(tx, evt).await,
            topics::JOB_RETRYING => self.upsert_job_retrying(tx, evt).await,
            topics::NODE_REGISTERED => self.upsert_node_registered(tx, evt).await,
            topics::NODE_STALE => self.upsert_node_stale(tx, evt).await,
            topics::NODE_REVOKED => self.upsert_node_revoked(tx, evt).await,

            topics::WORKFLOW_COMPLETED => self.upsert_workflow_outcome(tx, evt, "completed").await,
            topics::WORKFLOW_FAILED => self.upsert_workflow_outcome(tx, evt, "failed").await,
            topics::JOB_UNSCHEDULABLE => self.upsert_unschedulable(tx, evt).await,
            topics::ML_RESOLVE_FAILED => Ok(()), // raw event is enough for the Pipelines view today
            topics::DATASET_REGISTERED => {
                self.upsert_registry_mutation(tx, evt, "dataset", "registered")
                    .await
            }
            topics::DATASET_DELETED => {
                self.upsert_registry_mutation(tx, evt, "dataset", "deleted")
                    .await
            }
            topics::MODEL_REGISTERED => {
                self.upsert_registry_mutation(tx, evt, "model", "registered")
                    .await
            }
            topics::MODEL_DELETED => {
                self.upsert_registry_mutation(tx, evt, "model", "deleted")
                    .await
            }

            topics::SUBMISSION_RECORDED => self.upsert_submission_history(tx, evt).await,
            topics::AUTH_OK => self.upsert_auth_event(tx, evt, "login").await,
            topics::AUTH_FAIL => self.upsert_auth_event(tx, evt, "auth_fail").await,
            topics::AUTH_RATE_LIMIT => self.upsert_auth_event(tx, evt, "rate_limit").await,
            topics::AUTH_TOKEN_MINT => self.upsert_auth_event(tx, evt, "token_mint").await,
            topics::ARTIFACT_UPLOADED => self.upsert_artifact_transfer(tx, evt, "upload").await,
            topics::ARTIFACT_DOWNLOADED => self.upsert_artifact_transfer(tx, evt, "download").await,
            topics::SERVICE_PROBE_TRANSITION => self.upsert_service_probe_event(tx, evt).await,
            topics::JOB_LOG => self.upsert_job_log(tx, evt).await,

            _ => Ok(()),
        }
    }

    // ── job summary ──────────────────────────────────────────────────

    async fn upsert_job_submitted(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        // An event with no priority was rebuilt from the audit trail, whose
        // record holds no priority and carries its own time: bind NULL, and
        // let its time fill an empty `submitted_at` but not replace one.
        sqlx::query(
            r#"
            INSERT INTO job_summary (job_id, command, priority, submitted_at, final_status)
            VALUES ($1, $2, $3, $4, 'pending')
            ON CONFLICT (job_id) DO UPDATE SET
                command      = COALESCE(EXCLUDED.command, job_summary.command),
                priority     = COALESCE(EXCLUDED.priority, job_summary.priority),
                submitted_at = CASE
                    WHEN EXCLUDED.priority IS NULL
                        THEN COALESCE(job_summary.submitted_at, EXCLUDED.submitted_at)
                    ELSE EXCLUDED.submitted_at
                END
            "#,
        )
        .bind(job_id)
        .bind(extract_str(&evt.data, "command"))
        .bind(
            evt.data
                .get("priority")
                .map(|_| extract_i32(&evt.data, "priority")),
        )
        .bind(evt.timestamp)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_job_transition(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        let to_status = extract_str(&evt.data, "to_status");
        let node_id = opt(extract_str(&evt.data, "node_id"));

        if to_status == "running" {
            sqlx::query(
                r#"
                INSERT INTO job_summary (job_id, final_status, node_id, started_at)
                VALUES ($1, $2, $3, $4)
                ON CONFLICT (job_id) DO UPDATE SET
                    final_status = EXCLUDED.final_status,
                    node_id      = COALESCE(EXCLUDED.node_id, job_summary.node_id),
                    started_at   = COALESCE(job_summary.started_at, EXCLUDED.started_at)
                "#,
            )
            .bind(job_id)
            .bind(to_status)
            .bind(node_id)
            .bind(evt.timestamp)
            .execute(&mut **tx)
            .await?;
            return Ok(());
        }

        sqlx::query(
            r#"
            INSERT INTO job_summary (job_id, final_status, node_id)
            VALUES ($1, $2, $3)
            ON CONFLICT (job_id) DO UPDATE SET
                final_status = EXCLUDED.final_status,
                node_id      = COALESCE(EXCLUDED.node_id, job_summary.node_id)
            "#,
        )
        .bind(job_id)
        .bind(to_status)
        .bind(node_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_job_completed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        let node_id = extract_str(&evt.data, "node_id");

        sqlx::query(
            r#"
            INSERT INTO job_summary (job_id, final_status, node_id, completed_at, duration_ms)
            VALUES ($1, 'completed', $2, $3, $4)
            ON CONFLICT (job_id) DO UPDATE SET
                final_status = 'completed',
                node_id      = COALESCE(EXCLUDED.node_id, job_summary.node_id),
                completed_at = EXCLUDED.completed_at,
                duration_ms  = EXCLUDED.duration_ms
            "#,
        )
        .bind(&job_id)
        .bind(opt(node_id.clone()))
        .bind(evt.timestamp)
        .bind(extract_i64(&evt.data, "duration_ms"))
        .execute(&mut **tx)
        .await?;

        if !node_id.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO node_summary (node_id, first_seen, last_seen, jobs_completed)
                VALUES ($1, $2, $2, 1)
                ON CONFLICT (node_id) DO UPDATE SET
                    last_seen      = EXCLUDED.last_seen,
                    jobs_completed = node_summary.jobs_completed + 1
                "#,
            )
            .bind(node_id)
            .bind(evt.timestamp)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    async fn upsert_job_failed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        let node_id = extract_str(&evt.data, "node_id");

        sqlx::query(
            r#"
            INSERT INTO job_summary (job_id, final_status, completed_at, last_error, last_exit_code, attempts)
            VALUES ($1, 'failed', $2, $3, $4, $5)
            ON CONFLICT (job_id) DO UPDATE SET
                final_status   = 'failed',
                completed_at   = EXCLUDED.completed_at,
                last_error     = EXCLUDED.last_error,
                last_exit_code = EXCLUDED.last_exit_code,
                attempts       = EXCLUDED.attempts
            "#,
        )
        .bind(&job_id)
        .bind(evt.timestamp)
        .bind(extract_str(&evt.data, "error"))
        .bind(extract_i32(&evt.data, "exit_code"))
        .bind(extract_i32(&evt.data, "attempt"))
        .execute(&mut **tx)
        .await?;

        if !node_id.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO node_summary (node_id, first_seen, last_seen, jobs_failed)
                VALUES ($1, $2, $2, 1)
                ON CONFLICT (node_id) DO UPDATE SET
                    last_seen   = EXCLUDED.last_seen,
                    jobs_failed = node_summary.jobs_failed + 1
                "#,
            )
            .bind(node_id)
            .bind(evt.timestamp)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    async fn upsert_job_retrying(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        sqlx::query(
            r#"
            INSERT INTO job_summary (job_id, final_status, attempts)
            VALUES ($1, 'retrying', $2)
            ON CONFLICT (job_id) DO UPDATE SET
                final_status = 'retrying',
                attempts     = EXCLUDED.attempts
            "#,
        )
        .bind(job_id)
        .bind(extract_i32(&evt.data, "attempt"))
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    // ── node summary ─────────────────────────────────────────────────

    async fn upsert_node_registered(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let node_id = extract_str(&evt.data, "node_id");
        if node_id.is_empty() {
            return Ok(());
        }
        sqlx::query(
            r#"
            INSERT INTO node_summary (node_id, address, first_seen, last_seen)
            VALUES ($1, $2, $3, $3)
            ON CONFLICT (node_id) DO UPDATE SET
                address   = COALESCE(EXCLUDED.address, node_summary.address),
                last_seen = EXCLUDED.last_seen
            "#,
        )
        .bind(node_id)
        .bind(extract_str(&evt.data, "address"))
        .bind(evt.timestamp)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_node_stale(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let node_id = extract_str(&evt.data, "node_id");
        if node_id.is_empty() {
            return Ok(());
        }
        sqlx::query(
            r#"
            INSERT INTO node_summary (node_id, first_seen, last_seen, times_stale)
            VALUES ($1, $2, $2, 1)
            ON CONFLICT (node_id) DO UPDATE SET
                last_seen   = EXCLUDED.last_seen,
                times_stale = node_summary.times_stale + 1
            "#,
        )
        .bind(node_id)
        .bind(evt.timestamp)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_node_revoked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let node_id = extract_str(&evt.data, "node_id");
        if node_id.is_empty() {
            return Ok(());
        }
        sqlx::query(
            r#"
            INSERT INTO node_summary (node_id, first_seen, last_seen, times_revoked)
            VALUES ($1, $2, $2, 1)
            ON CONFLICT (node_id) DO UPDATE SET
                last_seen     = EXCLUDED.last_seen,
                times_revoked = node_summary.times_revoked + 1
            "#,
        )
        .bind(node_id)
        .bind(evt.timestamp)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    // ── workflow outcomes (feature 40) ──────────────────────────────

    async fn upsert_workflow_outcome(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
        outcome: &str,
    ) -> Result<(), sqlx::Error> {
        let workflow_id = extract_str(&evt.data, "workflow_id");
        if workflow_id.is_empty() {
            return Ok(());
        }
        let job_count = extract_i32(&evt.data, "job_count");
        let success_count = extract_i32(&evt.data, "success_count");
        let failed_count = extract_i32(&evt.data, "failed_count");
        let owner_principal = opt(self
            .pii
            .hash_actor_if_enabled(&extract_str(&evt.data, "owner_principal")));
        let failed_job = opt(extract_str(&evt.data, "failed_job"));

        let tags = evt
            .data
            .get("tags")
            .cloned()
            .filter(|v| !v.is_null())
            .unwrap_or_else(|| json!({}));

        let started_at_raw = extract_str(&evt.data, "started_at");
        let started_at: Option<OffsetDateTime> = if started_at_raw.is_empty() {
            None
        } else {
            OffsetDateTime::parse(&started_at_raw, &Rfc3339).ok()
        };

        let duration_ms = opt_i64(extract_i64(&evt.data, "duration_ms"));

        sqlx::query(
            r#"
            INSERT INTO workflow_outcomes (
                workflow_id, status, completed_at,
                job_count, success_count, failed_count,
                failed_job, owner_principal, tags,
                started_at, duration_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (workflow_id) DO UPDATE SET
                status          = EXCLUDED.status,
                completed_at    = EXCLUDED.completed_at,
                job_count       = EXCLUDED.job_count,
                success_count   = EXCLUDED.success_count,
                failed_count    = EXCLUDED.failed_count,
                failed_job      = EXCLUDED.failed_job,
                owner_principal = EXCLUDED.owner_principal,
                tags            = EXCLUDED.tags,
                started_at      = EXCLUDED.started_at,
                duration_ms     = EXCLUDED.duration_ms
            "#,
        )
        .bind(workflow_id)
        .bind(outcome)
        .bind(evt.timestamp)
        .bind(job_count)
        .bind(success_count)
        .bind(failed_count)
        .bind(failed_job)
        .bind(owner_principal)
        .bind(tags)
        .bind(started_at)
        .bind(duration_ms)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_unschedulable(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        let reason = extract_str(&evt.data, "reason");
        let selector = evt
            .data
            .get("unsatisfied_selector")
            .filter(|v| !v.is_null())
            .or_else(|| evt.data.get("selector").filter(|v| !v.is_null()))
            .cloned()
            .unwrap_or_else(|| json!({}));

        sqlx::query(
            r#"
            INSERT INTO unschedulable_events (occurred_at, job_id, selector, reason)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (job_id, occurred_at) DO NOTHING
            "#,
        )
        .bind(evt.timestamp)
        .bind(job_id)
        .bind(selector)
        .bind(reason)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_registry_mutation(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
        kind: &str,
        action: &str,
    ) -> Result<(), sqlx::Error> {
        let name = extract_str(&evt.data, "name");
        let version = extract_str(&evt.data, "version");
        if name.is_empty() || version.is_empty() {
            return Ok(());
        }
        let uri = opt(extract_str(&evt.data, "uri"));
        let actor = opt(self
            .pii
            .hash_actor_if_enabled(&extract_str(&evt.data, "actor")));
        let size_bytes = opt_i64(extract_i64(&evt.data, "size_bytes"));

        sqlx::query(
            r#"
            INSERT INTO registry_mutations (occurred_at, kind, action, name, version, uri, actor, size_bytes)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (kind, name, version, action, occurred_at) DO NOTHING
            "#,
        )
        .bind(evt.timestamp)
        .bind(kind)
        .bind(action)
        .bind(name)
        .bind(version)
        .bind(uri)
        .bind(actor)
        .bind(size_bytes)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_submission_history(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let resource_id = extract_str(&evt.data, "resource_id");
        let kind = extract_str(&evt.data, "kind");
        if resource_id.is_empty() || kind.is_empty() {
            return Ok(());
        }
        let actor = self
            .pii
            .hash_actor_if_enabled(&extract_str(&evt.data, "actor"));
        let operator_cn = opt(self
            .pii
            .hash_actor_if_enabled(&extract_str(&evt.data, "operator_cn")));
        let mut source = extract_str(&evt.data, "source");
        if source.is_empty() {
            source = topics::submission_source::UNKNOWN.to_string();
        }
        let dry_run = extract_bool(&evt.data, "dry_run");
        let accepted = extract_bool(&evt.data, "accepted");
        let reject_reason = opt(extract_str(&evt.data, "reject_reason"));
        let user_agent = opt(truncate(&extract_str(&evt.data, "user_agent"), 256));

        sqlx::query(
            r#"
            INSERT INTO submission_history
                (id, submitted_at, actor, operator_cn, source, kind, resource_id,
                 dry_run, accepted, reject_reason, user_agent)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (id) DO NOTHING
            "#,
        )
        .bind(event_uuid(&evt.id))
        .bind(evt.timestamp)
        .bind(actor)
        .bind(operator_cn)
        .bind(source)
        .bind(kind)
        .bind(resource_id)
        .bind(dry_run)
        .bind(accepted)
        .bind(reject_reason)
        .bind(user_agent)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_auth_event(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
        event_type: &str,
    ) -> Result<(), sqlx::Error> {
        let actor = opt(self
            .pii
            .hash_actor_if_enabled(&extract_str(&evt.data, "actor")));
        let remote_ip = opt(sanitise_ip(&extract_str(&evt.data, "remote_ip")));
        let user_agent = opt(truncate(&extract_str(&evt.data, "user_agent"), 256));
        let reason = opt(extract_str(&evt.data, "reason"));

        sqlx::query(
            r#"
            INSERT INTO auth_events (occurred_at, event_type, actor, remote_ip, user_agent, reason)
            VALUES ($1, $2, $3, $4::inet, $5, $6)
            "#,
        )
        .bind(evt.timestamp)
        .bind(event_type)
        .bind(actor)
        .bind(remote_ip)
        .bind(user_agent)
        .bind(reason)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_artifact_transfer(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
        direction: &str,
    ) -> Result<(), sqlx::Error> {
        let uri = extract_str(&evt.data, "uri");
        if uri.is_empty() {
            return Ok(());
        }
        let job_id = opt(extract_str(&evt.data, "job_id"));
        let bytes = extract_i64(&evt.data, "bytes");
        let duration_ms = opt_i32(extract_i32(&evt.data, "duration_ms"));

        // sha256_ok may be absent (upload) or present (download with
        // verify); NULL distinguishes "not checked" from "checked and
        // failed".
        let sha256_ok: Option<bool> = evt.data.get("sha256_ok").and_then(Value::as_bool);

        sqlx::query(
            r#"
            INSERT INTO artifact_transfers
                (occurred_at, direction, job_id, uri, bytes, sha256_ok, duration_ms)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            ON CONFLICT (occurred_at, job_id, direction, uri) DO NOTHING
            "#,
        )
        .bind(evt.timestamp)
        .bind(direction)
        .bind(job_id)
        .bind(uri)
        .bind(bytes)
        .bind(sha256_ok)
        .bind(duration_ms)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_service_probe_event(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        let new_state = extract_str(&evt.data, "new_state");
        if job_id.is_empty() || new_state.is_empty() {
            return Ok(());
        }
        let consecutive_fails = opt_i32(extract_i32(&evt.data, "consecutive_fails"));

        sqlx::query(
            r#"
            INSERT INTO service_probe_events (occurred_at, job_id, new_state, consecutive_fails)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (job_id, occurred_at) DO NOTHING
            "#,
        )
        .bind(evt.timestamp)
        .bind(job_id)
        .bind(new_state)
        .bind(consecutive_fails)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn upsert_job_log(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        evt: &BusEvent,
    ) -> Result<(), sqlx::Error> {
        let job_id = extract_str(&evt.data, "job_id");
        if job_id.is_empty() {
            return Ok(());
        }
        let seq = extract_i64(&evt.data, "seq");
        let data = extract_str(&evt.data, "data");
        let run_id = log_run_id(&evt.data);

        // Lines with a run have their own table, so that one run's line does
        // not stand in for another's under the same seq.
        let insert = if run_id == 0 {
            sqlx::query(
                r#"
                INSERT INTO job_log_entries (occurred_at, job_id, seq, data)
                VALUES ($1, $2, $3, $4)
                ON CONFLICT (job_id, seq) DO NOTHING
                "#,
            )
            .bind(evt.timestamp)
            .bind(job_id)
            .bind(seq)
            .bind(data)
        } else {
            sqlx::query(
                r#"
                INSERT INTO job_log_run_entries (occurred_at, job_id, run_id, seq, data)
                VALUES ($1, $2, $3, $4, $5)
                ON CONFLICT (job_id, run_id, seq) DO NOTHING
                "#,
            )
            .bind(evt.timestamp)
            .bind(job_id)
            .bind(run_id)
            .bind(seq)
            .bind(data)
        };
        insert.execute(&mut **tx).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_run_id_reads_the_string_field() {
        let run_id = |data| log_run_id(&data);
        assert_eq!(
            run_id(serde_json::json!({"run_id": "1790000000000000001"})),
            1_790_000_000_000_000_001
        );
        assert_eq!(run_id(serde_json::json!({})), 0);
        assert_eq!(run_id(serde_json::json!({"run_id": "junk"})), 0);
    }

    #[test]
    fn hash_actor_disabled_by_default() {
        let pii = PiiConfig::default();
        assert_eq!(pii.hash_actor_if_enabled("alice"), "alice");
    }

    #[test]
    fn hash_actor_hashes_when_enabled() {
        let pii = PiiConfig {
            mode: PII_MODE_HASH_ACTOR.to_string(),
            salt: "pepper".to_string(),
        };
        let hashed = pii.hash_actor_if_enabled("alice");
        assert_ne!(hashed, "alice");
        assert_eq!(hashed.len(), 64); // sha256 hex
                                      // deterministic for the same salt+actor
        assert_eq!(hashed, pii.hash_actor_if_enabled("alice"));
    }

    #[test]
    fn hash_actor_empty_stays_empty() {
        let pii = PiiConfig {
            mode: PII_MODE_HASH_ACTOR.to_string(),
            salt: "s".to_string(),
        };
        assert_eq!(pii.hash_actor_if_enabled(""), "");
    }

    #[test]
    fn event_uuid_falls_back_on_invalid_id() {
        let u1 = event_uuid("not-a-uuid");
        let u2 = event_uuid("not-a-uuid");
        assert_ne!(
            u1, u2,
            "invalid ids should each get a fresh uuid, not collide"
        );
    }

    #[test]
    fn event_uuid_parses_valid_id() {
        let id = uuid::Uuid::new_v4();
        assert_eq!(event_uuid(&id.to_string()), id);
    }

    fn hashing() -> PiiConfig {
        PiiConfig {
            mode: PII_MODE_HASH_ACTOR.to_string(),
            salt: "pepper".to_string(),
        }
    }

    #[test]
    fn stored_event_data_hashes_identity_fields_only_in_hash_mode() {
        let pii = hashing();
        let mut data = json!({
            "job_id": "j1",
            "reason": "alice may not read it",
            "remote_ip": "10.0.0.1",
            "nested": {"actor": "nested-name"},
        });
        // Spelled out here, so that a name dropped from `IDENTITY_KEYS` fails.
        let identity_fields = [
            "actor",
            "owner_principal",
            "resource_owner",
            "operator_cn",
            "common_name",
            "subject",
            "bound_to_cert_cn",
            "required_cn",
            "observed_cn",
            "registered_by",
            "revoked_by",
        ];
        for key in identity_fields {
            data[key] = json!(format!("name-of-{key}"));
        }

        let stored = pii.stored_event_data("audit.authz_deny", &data);
        let mut expected = data.clone();
        for key in identity_fields {
            let raw = format!("name-of-{key}");
            let hashed = pii.hash_actor_if_enabled(&raw);
            assert_ne!(hashed, raw);
            expected[key] = json!(hashed);
        }
        expected.as_object_mut().unwrap().remove("reason");
        assert_eq!(stored, expected);

        // Only an authz denial loses its reason.
        let other = pii.stored_event_data(topics::AUTH_FAIL, &data);
        assert_eq!(other["reason"], data["reason"]);

        assert_eq!(
            PiiConfig::default().stored_event_data("audit.authz_deny", &data),
            data
        );
    }

    // The tests below need a live PostgreSQL. `HELION_TEST_PG_DSN` names a
    // server and a role that may create and drop databases.

    /// Runs `body` on a fresh, migrated database and drops it afterwards,
    /// also when `body` panics.
    async fn with_db<F, Fut>(body: F)
    where
        F: FnOnce(PgPool) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let dsn =
            std::env::var("HELION_TEST_PG_DSN").expect("needs PostgreSQL: set HELION_TEST_PG_DSN");
        let options: sqlx::postgres::PgConnectOptions = dsn.parse().unwrap();
        let admin = PgPool::connect_with(options.clone()).await.unwrap();
        let name = format!("helion_test_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPool::connect_with(options.database(&name)).await.unwrap();
        crate::migrations::migrate(&pool).await.unwrap();

        let outcome = tokio::spawn(body(pool.clone())).await;

        pool.close().await;
        sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .execute(&admin)
            .await
            .unwrap();
        if let Err(err) = outcome {
            std::panic::resume_unwind(err.into_panic());
        }
    }

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_700_000_000 + seconds).unwrap()
    }

    fn event(topic: &str, seconds: i64, data: Value) -> BusEvent {
        BusEvent {
            id: uuid::Uuid::new_v4().to_string(),
            topic: topic.to_string(),
            timestamp: at(seconds),
            data,
        }
    }

    async fn times_revoked(pool: &PgPool, node_id: &str) -> i32 {
        sqlx::query_scalar("SELECT times_revoked FROM node_summary WHERE node_id = $1")
            .bind(node_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn priority_and_submitted_at(
        pool: &PgPool,
        job_id: &str,
    ) -> (Option<i32>, Option<OffsetDateTime>) {
        sqlx::query_as("SELECT priority, submitted_at FROM job_summary WHERE job_id = $1")
            .bind(job_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_workflow_owner_is_hashed_only_in_hash_mode() {
        with_db(|pool| async move {
            for (pii, workflow_id) in [(hashing(), "wf-on"), (PiiConfig::default(), "wf-off")] {
                PgSink::new(pool.clone(), pii)
                    .flush_batch(&[event(
                        topics::WORKFLOW_COMPLETED,
                        0,
                        json!({"workflow_id": workflow_id, "owner_principal": "user:alice"}),
                    )])
                    .await
                    .unwrap();
            }
            let owner = |workflow_id: &'static str| {
                sqlx::query_scalar::<_, String>(
                    "SELECT owner_principal FROM workflow_outcomes WHERE workflow_id = $1",
                )
                .bind(workflow_id)
                .fetch_one(&pool)
            };
            let hashed = hashing().hash_actor_if_enabled("user:alice");
            assert_eq!(owner("wf-on").await.unwrap(), hashed);
            assert_eq!(owner("wf-off").await.unwrap(), "user:alice");

            let in_data = |workflow_id: &'static str| {
                sqlx::query_scalar::<_, String>(
                    "SELECT data->>'owner_principal' FROM events WHERE workflow_id = $1",
                )
                .bind(workflow_id)
                .fetch_one(&pool)
            };
            assert_eq!(in_data("wf-on").await.unwrap(), hashed);
            assert_eq!(in_data("wf-off").await.unwrap(), "user:alice");
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_event_flushed_twice_is_counted_once() {
        with_db(|pool| async move {
            let sink = PgSink::new(pool.clone(), PiiConfig::default());
            let batch = [event(topics::NODE_REVOKED, 0, json!({"node_id": "n1"}))];
            sink.flush_batch(&batch).await.unwrap();
            sink.flush_batch(&batch).await.unwrap();
            assert_eq!(times_revoked(&pool, "n1").await, 1);
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_backfill_run_twice_counts_once() {
        with_db(|pool| async move {
            let dir = tempfile::tempdir().unwrap();
            let store = helion_persistence::Store::open(dir.path().join("audit")).unwrap();
            let logger = helion_audit::Logger::new(std::sync::Arc::new(store), None);
            logger.log_node_revoke("admin", "n1", "retired").unwrap();

            let sink = PgSink::new(pool.clone(), PiiConfig::default());
            assert_eq!(crate::backfill(&logger, &sink).await.unwrap(), 1);
            assert_eq!(crate::backfill(&logger, &sink).await.unwrap(), 1);
            assert_eq!(times_revoked(&pool, "n1").await, 1);
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_failed_summary_step_rolls_the_event_back_for_a_retry() {
        with_db(|pool| async move {
            let sink = PgSink::new(pool.clone(), PiiConfig::default());
            let batch = [event(topics::NODE_REVOKED, 0, json!({"node_id": "n1"}))];
            let rename = |sql: &'static str| sqlx::query(sql).execute(&pool);

            rename("ALTER TABLE node_summary RENAME TO node_summary_away")
                .await
                .unwrap();
            sink.flush_batch(&batch).await.unwrap_err();
            let events: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(events, 0);

            rename("ALTER TABLE node_summary_away RENAME TO node_summary")
                .await
                .unwrap();
            sink.flush_batch(&batch).await.unwrap();
            assert_eq!(times_revoked(&pool, "n1").await, 1);
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_submit_with_priority_replaces_priority_and_submitted_at() {
        with_db(|pool| async move {
            let sink = PgSink::new(pool.clone(), PiiConfig::default());
            for (seconds, priority) in [(0, 3), (60, 9)] {
                sink.flush_batch(&[event(
                    topics::JOB_SUBMITTED,
                    seconds,
                    json!({"job_id": "j1", "priority": priority}),
                )])
                .await
                .unwrap();
            }
            assert_eq!(
                priority_and_submitted_at(&pool, "j1").await,
                (Some(9), Some(at(60)))
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_submit_without_priority_keeps_stored_priority_and_submitted_at() {
        with_db(|pool| async move {
            let sink = PgSink::new(pool.clone(), PiiConfig::default());
            for (seconds, data) in [
                (0, json!({"job_id": "j1", "priority": 3})),
                (60, json!({"job_id": "j1"})),
            ] {
                sink.flush_batch(&[event(topics::JOB_SUBMITTED, seconds, data)])
                    .await
                    .unwrap();
            }
            assert_eq!(
                priority_and_submitted_at(&pool, "j1").await,
                (Some(3), Some(at(0)))
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_submit_without_priority_for_a_new_job_stores_null_priority() {
        with_db(|pool| async move {
            PgSink::new(pool.clone(), PiiConfig::default())
                .flush_batch(&[event(topics::JOB_SUBMITTED, 0, json!({"job_id": "j1"}))])
                .await
                .unwrap();
            assert_eq!(
                priority_and_submitted_at(&pool, "j1").await,
                (None, Some(at(0)))
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL: set HELION_TEST_PG_DSN"]
    async fn pg_submit_without_priority_fills_an_empty_submitted_at() {
        with_db(|pool| async move {
            let sink = PgSink::new(pool.clone(), PiiConfig::default());
            // A running transition makes the job row without a submit time.
            for (topic, seconds, data) in [
                (
                    topics::JOB_TRANSITION,
                    0,
                    json!({"job_id": "j2", "to_status": "running"}),
                ),
                (topics::JOB_SUBMITTED, 60, json!({"job_id": "j2"})),
            ] {
                sink.flush_batch(&[event(topic, seconds, data)])
                    .await
                    .unwrap();
            }
            assert_eq!(
                priority_and_submitted_at(&pool, "j2").await,
                (None, Some(at(60)))
            );
        })
        .await;
    }
}
