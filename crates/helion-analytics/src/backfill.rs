//! One-time backfill: reads the durable [`helion_audit::Logger`] trail
//! and inserts historical events into the analytics PostgreSQL
//! database via the same [`crate::sink::SinkDb`] flush path the live
//! sink uses. Replaces `internal/analytics/backfill.go`.
//!
//! Re-runs: [`crate::pg_sink::PgSink`] updates summaries only for events
//! its insert added, so a re-run counts no event again while `events`
//! still holds it; one that retention pruned is added and counted again.
//!
//! Structural difference from Go: the Go version re-parses raw
//! BadgerDB bytes into a hand-rolled `auditEvent` struct because the
//! audit package wasn't importable without a cycle. `helion-audit` has
//! no such constraint here — [`helion_audit::Logger::query_events`]
//! already returns typed [`helion_audit::Event`]s, so this module only
//! does the topic-name + field-shape mapping onto
//! [`helion_events::Event`], not JSON decoding.

use helion_audit::{Logger as AuditLogger, Query};
use helion_events::{topics, Event as BusEvent};
use serde_json::{Map, Value};
use thiserror::Error;
use time::OffsetDateTime;

use crate::sink::SinkDb;

const BATCH_SIZE: usize = 500;

#[derive(Debug, Error)]
pub enum BackfillError {
    #[error("scan audit trail: {0}")]
    Audit(#[from] helion_audit::Error),
    #[error("insert backfilled batch: {0}")]
    Db(#[from] sqlx::Error),
}

/// Maps an audit event's wire type to the analytics bus topic it
/// corresponds to. Audit types with no bus-topic equivalent are kept
/// under `audit.<type>` so they're still queryable, just not folded
/// into a summary table.
fn topic_for_audit_type(audit_type: &str) -> String {
    match audit_type {
        "node_register" => topics::NODE_REGISTERED.to_string(),
        "node_revoke" => topics::NODE_REVOKED.to_string(),
        "job_submit" => topics::JOB_SUBMITTED.to_string(),
        "job_state_transition" => topics::JOB_TRANSITION.to_string(),
        other => format!("audit.{other}"),
    }
}

/// Converts one durable audit event into the bus-event shape the
/// analytics sink expects.
fn audit_to_bus_event(ae: &helion_audit::Event) -> BusEvent {
    let topic = topic_for_audit_type(ae.event_type.as_str());

    let mut data: Map<String, Value> = match &ae.details {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    if !ae.actor.is_empty() {
        data.insert("actor".to_string(), Value::String(ae.actor.clone()));
    }

    // Audit uses "from_state"/"to_state"; bus events use
    // "from_status"/"to_status".
    if topic == topics::JOB_TRANSITION {
        if let Some(v) = data.remove("from_state") {
            data.insert("from_status".to_string(), v);
        }
        if let Some(v) = data.remove("to_state") {
            data.insert("to_status".to_string(), v);
        }
    }

    let timestamp = OffsetDateTime::from_unix_timestamp_nanos(ae.timestamp as i128)
        .unwrap_or_else(|_| OffsetDateTime::now_utc());

    BusEvent {
        id: if ae.id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            ae.id.clone()
        },
        topic,
        timestamp,
        data: Value::Object(data),
    }
}

/// Reads every durable audit event and inserts it into the analytics
/// database, batching `BATCH_SIZE` events per transaction. Returns the
/// number of events processed (not necessarily inserted — duplicates
/// are silently skipped by the same `ON CONFLICT` clauses the live
/// sink relies on).
pub async fn backfill(logger: &AuditLogger, db: &impl SinkDb) -> Result<usize, BackfillError> {
    tracing::info!("analytics backfill: scanning audit trail");

    // `Query::default()` returns every event, newest first. The flush skips
    // one that `events` already holds.
    let events = logger.query_events(Query::default())?;

    tracing::info!(
        count = events.len(),
        "analytics backfill: audit entries found"
    );
    if events.is_empty() {
        return Ok(0);
    }

    let mut processed = 0;
    for (offset, chunk) in events.chunks(BATCH_SIZE).enumerate() {
        let batch: Vec<BusEvent> = chunk.iter().map(audit_to_bus_event).collect();
        db.flush_batch(&batch).await?;
        processed += batch.len();
        tracing::info!(
            offset = offset * BATCH_SIZE,
            batch_size = batch.len(),
            total = processed,
            "analytics backfill: batch processed"
        );
    }

    tracing::info!(total_processed = processed, "analytics backfill: complete");
    Ok(processed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_audit::EventType;

    fn audit_event(event_type: EventType, actor: &str, details: Value) -> helion_audit::Event {
        helion_audit::Event {
            id: "evt-1".to_string(),
            timestamp: 1_700_000_000_000_000_000,
            event_type,
            actor: actor.to_string(),
            principal: None,
            principal_kind: None,
            details,
        }
    }

    #[test]
    fn maps_known_audit_types_to_bus_topics() {
        assert_eq!(
            topic_for_audit_type("node_register"),
            topics::NODE_REGISTERED
        );
        assert_eq!(
            topic_for_audit_type("job_state_transition"),
            topics::JOB_TRANSITION
        );
        assert_eq!(
            topic_for_audit_type("something_else"),
            "audit.something_else"
        );
    }

    #[test]
    fn carries_actor_into_data() {
        let ae = audit_event(
            EventType::JobSubmit,
            "alice",
            serde_json::json!({"job_id": "j1"}),
        );
        let evt = audit_to_bus_event(&ae);
        assert_eq!(evt.data["actor"], "alice");
        assert_eq!(evt.data["job_id"], "j1");
        assert_eq!(evt.topic, topics::JOB_SUBMITTED);
    }

    #[test]
    fn renames_transition_state_keys() {
        let ae = audit_event(
            EventType::JobStateTransition,
            "system",
            serde_json::json!({"job_id": "j1", "from_state": "queued", "to_state": "running"}),
        );
        let evt = audit_to_bus_event(&ae);
        assert_eq!(evt.data["from_status"], "queued");
        assert_eq!(evt.data["to_status"], "running");
        assert!(evt.data.get("from_state").is_none());
        assert!(evt.data.get("to_state").is_none());
    }

    #[test]
    fn empty_id_gets_a_fresh_uuid() {
        let mut ae = audit_event(EventType::JobSubmit, "a", serde_json::json!({}));
        ae.id = String::new();
        let evt = audit_to_bus_event(&ae);
        assert!(!evt.id.is_empty());
        assert!(uuid::Uuid::parse_str(&evt.id).is_ok());
    }
}
