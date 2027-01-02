use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use helion_authz::Principal;
use helion_persistence::Store;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::event::Event;
use crate::event_type::EventType;

/// Writes audit events to persistent storage.
///
/// Events are stored under the `audit/` key prefix (see
/// `helion_persistence::keys`) with time-ordered keys, so a prefix scan
/// returns them in chronological order; [`Logger::query_events`] reads the
/// keys last first for the common "most recent first" read.
pub struct Logger {
    store: Arc<Store>,
    ttl: Option<Duration>,
    signer: Option<Arc<crate::signing::AuditSigner>>,
}

impl Logger {
    /// `ttl` of `None` means audit events never expire.
    pub fn new(store: Arc<Store>, ttl: Option<Duration>) -> Self {
        Self {
            store,
            ttl,
            signer: None,
        }
    }

    /// Sets the signer that signs each daily root (`None`: roots stay unsigned).
    pub fn with_signer(mut self, signer: Option<Arc<crate::signing::AuditSigner>>) -> Self {
        self.signer = signer;
        self
    }

    pub(crate) fn signer(&self) -> Option<&Arc<crate::signing::AuditSigner>> {
        self.signer.as_ref()
    }

    pub(crate) fn ttl(&self) -> Option<Duration> {
        self.ttl
    }

    pub(crate) fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Records an audit event. `principal`, when `Some` and non-anonymous,
    /// stamps the event's typed identity alongside the legacy `actor`
    /// string; the two coexist, same as the Go original.
    pub fn log(
        &self,
        event_type: EventType,
        actor: &str,
        details: Value,
        principal: Option<&Principal>,
    ) -> Result<Event> {
        let (principal_id, principal_kind) = match principal {
            Some(p) if !matches!(p.kind(), helion_authz::PrincipalKind::Anonymous) => {
                (Some(p.id()), Some(p.kind_name().to_string()))
            }
            _ => (None, None),
        };

        let event = Event {
            id: Uuid::new_v4().to_string(),
            timestamp: now_nanos(),
            event_type,
            actor: actor.to_string(),
            principal: principal_id,
            principal_kind,
            details,
        };

        let data = serde_json::to_vec(&event).map_err(Error::Encode)?;
        let key = helion_persistence::audit_key(event.timestamp, &event.id);

        match self.ttl {
            Some(ttl) => self.store.put_raw_with_ttl(&key, &data, ttl)?,
            None => self.store.put_raw(&key, &data)?,
        }
        Ok(event)
    }

    pub fn log_node_register(&self, node_id: &str, address: &str) -> Result<Event> {
        self.log(
            EventType::NodeRegister,
            node_id,
            serde_json::json!({ "node_id": node_id, "address": address }),
            None,
        )
    }

    pub fn log_node_revoke(&self, revoked_by: &str, node_id: &str, reason: &str) -> Result<Event> {
        self.log(
            EventType::NodeRevoke,
            revoked_by,
            serde_json::json!({ "node_id": node_id, "reason": reason }),
            None,
        )
    }

    pub fn log_job_submit(&self, actor: &str, job_id: &str, command: &str) -> Result<Event> {
        self.log(
            EventType::JobSubmit,
            actor,
            serde_json::json!({ "job_id": job_id, "command": command }),
            None,
        )
    }

    /// State transitions fire from many internal paths (dispatch loop,
    /// workflow runner, retry loop, `ReportResult`); when the caller has no
    /// more specific principal to stamp, pass `None` and this attributes the
    /// event to [`helion_authz::service::coordinator`].
    pub fn log_job_state_transition(
        &self,
        job_id: &str,
        from_state: &str,
        to_state: &str,
        principal: Option<&Principal>,
    ) -> Result<Event> {
        let fallback = helion_authz::service::coordinator();
        let principal = principal.unwrap_or(&fallback);
        self.log(
            EventType::JobStateTransition,
            "system",
            serde_json::json!({
                "job_id": job_id,
                "from_state": from_state,
                "to_state": to_state,
            }),
            Some(principal),
        )
    }

    pub fn log_auth_failure(&self, reason: &str, remote_addr: &str) -> Result<Event> {
        self.log(
            EventType::AuthFailure,
            "unknown",
            serde_json::json!({ "reason": reason, "remote_addr": remote_addr }),
            None,
        )
    }

    pub fn log_rate_limit_hit(&self, node_id: &str, limit_rps: f64) -> Result<Event> {
        self.log(
            EventType::RateLimitHit,
            node_id,
            serde_json::json!({ "limit_rps": limit_rps }),
            None,
        )
    }

    pub fn log_coordinator_start(
        &self,
        version: &str,
        principal: Option<&Principal>,
    ) -> Result<Event> {
        let fallback = helion_authz::service::coordinator();
        let principal = principal.unwrap_or(&fallback);
        self.log(
            EventType::CoordinatorStart,
            "system",
            serde_json::json!({ "version": version }),
            Some(principal),
        )
    }

    pub fn log_coordinator_stop(
        &self,
        reason: &str,
        principal: Option<&Principal>,
    ) -> Result<Event> {
        let fallback = helion_authz::service::coordinator();
        let principal = principal.unwrap_or(&fallback);
        self.log(
            EventType::CoordinatorStop,
            "system",
            serde_json::json!({ "reason": reason }),
            Some(principal),
        )
    }

    /// Records a secretstore KEK-rotation sweep (feature 30, #149) — a
    /// critical security event, so logged whether or not the sweep
    /// succeeded (`error` is present in `details` on failure), mirroring
    /// Go's `handleSecretStoreRotate` auditing before returning.
    pub fn log_secretstore_rotate(
        &self,
        actor: &str,
        active_version: u32,
        loaded_versions: &[u32],
        rewrapped_envelopes: usize,
        scanned_records: usize,
        error: Option<&str>,
    ) -> Result<Event> {
        let mut details = serde_json::json!({
            "active_version": active_version,
            "loaded_versions": loaded_versions,
            "rewrapped_envelopes": rewrapped_envelopes,
            "scanned_records": scanned_records,
        });
        if let Some(err) = error {
            details["error"] = serde_json::Value::String(err.to_string());
        }
        self.log(EventType::SecretstoreRotate, actor, details, None)
    }

    pub fn log_security_violation(
        &self,
        node_id: &str,
        job_id: &str,
        violation: &str,
    ) -> Result<Event> {
        self.log(
            EventType::SecurityViolation,
            node_id,
            serde_json::json!({ "job_id": job_id, "violation": violation }),
            None,
        )
    }

    /// Records a refused `report` (result, log or service event) from a node
    /// an earlier attempt of the job was placed on. Its own type, so that late
    /// traffic does not raise the security-violation alert.
    pub fn log_stale_node_report(
        &self,
        node_id: &str,
        job_id: &str,
        report: &str,
    ) -> Result<Event> {
        self.log(
            EventType::StaleNodeReport,
            node_id,
            serde_json::json!({ "job_id": job_id, "report": report }),
            None,
        )
    }

    /// Records a feature-17 inference-service readiness flip. Edge-triggered
    /// — one row per ready/unhealthy transition, not one per probe tick.
    #[allow(clippy::too_many_arguments)]
    pub fn log_service_event(
        &self,
        node_id: &str,
        job_id: &str,
        ready: bool,
        port: u32,
        health_path: &str,
        consecutive_failures: u32,
    ) -> Result<Event> {
        let event_type = if ready {
            EventType::ServiceReady
        } else {
            EventType::ServiceUnhealthy
        };
        self.log(
            event_type,
            &format!("node:{node_id}"),
            serde_json::json!({
                "job_id": job_id,
                "port": port,
                "health_path": health_path,
                "consecutive_failures": consecutive_failures,
            }),
            None,
        )
    }

    /// Retrieves audit events matching `query`, newest first.
    pub fn query_events(&self, query: Query) -> Result<Vec<Event>> {
        Ok(self.query_page(query, 0)?.0)
    }

    /// The events matching `query`, newest first, after the newest `skip` of them and at most
    /// `query.limit` long (`0`: all), with the number of all matching events.
    ///
    /// Each call reads and decodes every stored audit row, to count the matches; only the
    /// returned events are held in memory.
    pub fn query_page(&self, query: Query, skip: usize) -> Result<(Vec<Event>, usize)> {
        let mut events = Vec::new();
        let mut total = 0;
        self.store
            .scan_raw_rev(helion_persistence::PREFIX_AUDIT.as_bytes(), |data| {
                let Ok(event) = serde_json::from_slice::<Event>(data) else {
                    return true;
                };
                if query.accepts(&event) {
                    if total >= skip && (query.limit == 0 || events.len() < query.limit) {
                        events.push(event);
                    }
                    total += 1;
                }
                true
            })?;
        Ok((events, total))
    }
}

/// Filter criteria for [`Logger::query_events`].
#[derive(Debug, Default, Clone, Copy)]
pub struct Query {
    /// Inclusive lower bound, unix nanos.
    pub start_nanos: Option<i64>,
    /// Exclusive upper bound, unix nanos.
    pub end_nanos: Option<i64>,
    pub event_type: Option<EventType>,
    /// `0` means no limit.
    pub limit: usize,
}

impl Query {
    /// Whether `e` passes the time-range and type filters.
    fn accepts(&self, e: &Event) -> bool {
        self.start_nanos.is_none_or(|s| e.timestamp >= s)
            && self.end_nanos.is_none_or(|end| e.timestamp < end)
            && self.event_type.is_none_or(|t| e.event_type == t)
    }
}

pub(crate) fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_nanos() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_authz::Principal;

    fn open_temp() -> (tempfile::TempDir, Logger) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        (dir, Logger::new(store, None))
    }

    #[test]
    fn log_creates_event_with_required_fields() {
        let (_dir, logger) = open_temp();
        let before = now_nanos();

        let event = logger
            .log(
                EventType::JobSubmit,
                "user-1",
                serde_json::json!({ "job_id": "j1" }),
                None,
            )
            .unwrap();

        assert!(!event.id.is_empty());
        assert_eq!(event.event_type, EventType::JobSubmit);
        assert_eq!(event.actor, "user-1");
        assert!(event.timestamp >= before);

        let events = logger.query_events(Query::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, event.id);
    }

    #[test]
    fn log_stamps_non_anonymous_principal_but_keeps_legacy_actor() {
        let (_dir, logger) = open_temp();
        let p = Principal::user("alice", "admin");

        let event = logger
            .log(
                EventType::AuthzDeny,
                "legacy-actor",
                serde_json::json!({}),
                Some(&p),
            )
            .unwrap();

        assert_eq!(event.actor, "legacy-actor");
        assert_eq!(event.principal, Some("user:alice".to_string()));
        assert_eq!(event.principal_kind, Some("user".to_string()));
    }

    #[test]
    fn log_does_not_stamp_anonymous_principal() {
        let (_dir, logger) = open_temp();
        let event = logger
            .log(
                EventType::AuthFailure,
                "unknown",
                serde_json::json!({}),
                Some(&Principal::anonymous()),
            )
            .unwrap();

        assert_eq!(event.principal, None);
        assert_eq!(event.principal_kind, None);
    }

    #[test]
    fn query_events_returns_newest_first() {
        let (_dir, logger) = open_temp();
        for i in 0..3 {
            logger
                .log_job_submit("actor", &format!("job-{i}"), "cmd")
                .unwrap();
        }
        let events = logger.query_events(Query::default()).unwrap();
        assert_eq!(events.len(), 3);
        assert!(events[0].timestamp >= events[1].timestamp);
        assert!(events[1].timestamp >= events[2].timestamp);
    }

    #[test]
    fn query_events_filters_by_type() {
        let (_dir, logger) = open_temp();
        logger.log_job_submit("a", "j1", "cmd").unwrap();
        logger.log_auth_failure("bad token", "1.2.3.4").unwrap();

        let events = logger
            .query_events(Query {
                event_type: Some(EventType::AuthFailure),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, EventType::AuthFailure);
    }

    #[test]
    fn query_events_respects_limit() {
        let (_dir, logger) = open_temp();
        for i in 0..5 {
            logger.log_job_submit("a", &format!("j{i}"), "cmd").unwrap();
        }
        let events = logger
            .query_events(Query {
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn query_page_returns_newest_page_and_total() {
        let (_dir, logger) = open_temp();
        for i in 0..5 {
            logger.log_job_submit("a", &format!("j{i}"), "cmd").unwrap();
        }
        logger
            .log(EventType::AuthzDeny, "a", serde_json::json!({}), None)
            .unwrap();
        let query = Query {
            limit: 2,
            ..Default::default()
        };

        let (events, total) = logger.query_page(query, 0).unwrap();
        assert_eq!(total, 6);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, EventType::AuthzDeny);
        assert_eq!(events[1].details["job_id"], "j4");

        let (events, total) = logger.query_page(query, 2).unwrap();
        assert_eq!(total, 6);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].details["job_id"], "j3");
        assert_eq!(events[1].details["job_id"], "j2");

        let (events, total) = logger.query_page(query, 6).unwrap();
        assert_eq!(total, 6);
        assert!(events.is_empty());
    }

    #[test]
    fn query_events_type_filter_searches_the_whole_log() {
        let (_dir, logger) = open_temp();
        let deny = logger
            .log(EventType::AuthzDeny, "a", serde_json::json!({}), None)
            .unwrap();
        for i in 0..5 {
            logger.log_job_submit("a", &format!("j{i}"), "cmd").unwrap();
        }
        let events = logger
            .query_events(Query {
                event_type: Some(EventType::AuthzDeny),
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, deny.id);
    }

    #[test]
    fn job_state_transition_defaults_to_coordinator_principal() {
        let (_dir, logger) = open_temp();
        let event = logger
            .log_job_state_transition("j1", "queued", "running", None)
            .unwrap();
        assert_eq!(event.principal, Some("service:coordinator".to_string()));
        assert_eq!(event.actor, "system");
    }

    #[test]
    fn service_event_picks_ready_vs_unhealthy_event_type() {
        let (_dir, logger) = open_temp();
        let ready = logger
            .log_service_event("node-1", "job-1", true, 8080, "/healthz", 0)
            .unwrap();
        assert_eq!(ready.event_type, EventType::ServiceReady);

        let unhealthy = logger
            .log_service_event("node-1", "job-1", false, 8080, "/healthz", 3)
            .unwrap();
        assert_eq!(unhealthy.event_type, EventType::ServiceUnhealthy);
    }

    #[test]
    fn ttl_zero_events_never_expire_uses_put_raw() {
        // Logger with TTL writes via put_raw_with_ttl; just confirm it doesn't error
        // and the event round-trips through a fresh query.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        let logger = Logger::new(store, Some(Duration::from_secs(3600)));
        logger.log_job_submit("a", "j1", "cmd").unwrap();
        assert_eq!(logger.query_events(Query::default()).unwrap().len(), 1);
    }

    #[test]
    fn every_required_event_is_written_and_read_back() {
        let (_dir, logger) = open_temp();
        logger.log_node_register("node-1", "10.0.0.1:9090").unwrap();
        logger.log_node_revoke("root", "node-1", "lost").unwrap();
        logger.log_job_submit("alice", "job-1", "true").unwrap();
        logger
            .log_job_state_transition("job-1", "pending", "running", None)
            .unwrap();
        logger.log_auth_failure("bad token", "1.2.3.4").unwrap();
        logger.log_rate_limit_hit("node-1", 5.0).unwrap();
        logger.log_coordinator_start("1.0.0", None).unwrap();
        logger.log_coordinator_stop("signal", None).unwrap();

        let expected = [
            (EventType::NodeRegister, "address", "10.0.0.1:9090".into()),
            (EventType::NodeRevoke, "reason", "lost".into()),
            (EventType::JobSubmit, "job_id", "job-1".into()),
            (EventType::JobStateTransition, "to_state", "running".into()),
            (EventType::AuthFailure, "reason", "bad token".into()),
            (EventType::RateLimitHit, "limit_rps", serde_json::json!(5.0)),
            (EventType::CoordinatorStart, "version", "1.0.0".into()),
            (EventType::CoordinatorStop, "reason", "signal".into()),
        ];
        assert_eq!(
            logger.query_events(Query::default()).unwrap().len(),
            expected.len()
        );
        for (event_type, key, value) in expected {
            let events = logger
                .query_events(Query {
                    event_type: Some(event_type),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(events.len(), 1, "{event_type:?}");
            let value: serde_json::Value = value;
            assert_eq!(events[0].details[key], value, "{event_type:?}");
        }
    }
}
