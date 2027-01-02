//! Analytics-dashboard REST handlers — ports `internal/api/handlers_analytics.go`,
//! `handlers_analytics_unified.go`, and `handlers_analytics_federation.go`'s 15
//! `GET /api/analytics/*` routes, the REST-handler scope #69's Phase 5 close
//! comment flagged as still-unfiled (filed as #117). All read-only queries
//! against the feature-28 Postgres tables `helion_analytics::PgSink` (#100)
//! already writes.
//!
//! ## Narrower than the Go original
//!
//! Every admin-only route here (`job-logs`, the federation routes, `events`,
//! `submission-history` and `auth-events`) takes the admin role check plus the
//! WebAuthn tier through `admin_read_gate`. `federation-export` also rides the
//! shared rate limiter below: the Go original rides both `analyticsQueryAllow`
//! and `adminMiddleware`, not one instead of the other.
//!
//! SQL text/parameter binding for every query below is a direct port of the
//! Go original — untested against a live Postgres in this session (no local
//! instance available), same caveat #114 already tracks for `pg_sink.rs`.
//! Bucket width goes through `Bucket::from_query`'s closed enum before it
//! ever reaches `date_trunc`, same allowlist-not-raw-splice guard as the Go
//! `parseBucketParam`/`analyticsBuckets`.

use std::sync::Arc;

use axum::extract::{FromRef, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::routing::get;
use axum::Router;
use helion_audit::{EventType, Logger as AuditLogger};
use helion_authz::{Action, Principal, Resource};
use helion_pqcrypto::cosign_tls::CosignPolicy;
use serde::Serialize;
use serde_json::json;
use sqlx::{FromRow, PgPool};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::auth::{
    authz_check, webauthn_tier_check, AuthState, AuthenticatedClaims, AuthenticatedPrincipal,
};
use crate::rate_limit::RateLimiter;

/// Mirrors `analyticsMaxRange` (365 days).
const MAX_RANGE_DAYS: i64 = 365;
/// Mirrors `analyticsMaxLimit` (used by `/api/analytics/events`).
const MAX_EVENTS_LIMIT: i64 = 1000;
/// Mirrors `analyticsQueryRate`/`analyticsQueryBurst` (5 rps, burst 60 —
/// sized for the dashboard's 7-parallel-call reload + 2-5s polling cadence).
/// `pub` + `#[allow(dead_code)]`: no live-Postgres test in this session
/// constructs `AnalyticsApiState` (same #114 gap), and the binary that
/// assembles it for real is Phase 6 wiring, not yet in this crate.
pub const ANALYTICS_QUERY_RATE: f64 = 5.0;
pub const ANALYTICS_QUERY_BURST: f64 = 60.0;

#[derive(Clone)]
pub struct AnalyticsApiState {
    pub db: PgPool,
    pub auth: AuthState,
    /// `None` mirrors the Go original's `s.analyticsDB == nil` guard — every
    /// route in this module 501s rather than panicking when unwired.
    pub audit: Option<Arc<AuditLogger>>,
    /// Per-subject token bucket, mirrors `analyticsQueryAllow` (#118).
    pub rate_limiter: Arc<RateLimiter>,
    /// Whether the admin-only routes also demand a WebAuthn-backed
    /// session, as the other admin routes do.
    pub webauthn_tier: helion_webauthn::Tier,
    /// Clusters enrolled for the `federation/*` routes (#42). Filled from
    /// the sealed enrollment store (`federation_enrollment`) at boot and
    /// swapped in place on every admin enroll/rotate/remove, so each
    /// request's snapshot sees the current list without a restart. While
    /// it is empty (no keyring, or nothing enrolled) the aggregate routes
    /// 501 rather than querying nothing, same "unwired 501s" convention as
    /// `audit: None` above.
    pub clusters: Arc<crate::federation_enrollment::EnrolledClusters>,
    /// Outbound clients for `federation_aggregate`'s per-cluster fan-out.
    pub(crate) http: FederationHttp,
}

/// Per-request timeout for the federation fan-out; matches the webhook
/// `DELIVERY_TIMEOUT` (`helion-webhooks/src/dispatch.rs`) so a stalled
/// cluster cannot hold an admin request open.
const FEDERATION_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The one place a federation client is assembled, so every `tls` gets the
/// same guards. It is explicit, so the result does not depend on whether a
/// process default provider is installed yet. Redirects are never followed:
/// the SSRF guard in `fetch_cluster_json` checks only the first URL, so a 3xx
/// must surface as an HTTP error.
fn federation_client_builder(tls: rustls::ClientConfig) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(
            helion_webhooks::BlockedTargetFilterResolver,
        ))
        .timeout(FEDERATION_REQUEST_TIMEOUT)
}

/// The fan-out client for clusters read through the public roots.
fn federation_http_client(pqc_required: bool) -> reqwest::Client {
    federation_client_builder(
        helion_pqcrypto::outbound::client_config(pqc_required).expect("outbound TLS config"),
    )
    .build()
    .expect("build federation http client")
}

/// Picks the outbound client for a cluster: the shared one, or one that
/// trusts only the CA given at the cluster's enrolment.
#[derive(Clone)]
pub(crate) struct FederationHttp {
    pqc_required: bool,
    public: reqwest::Client,
    cosign: CosignPolicy,
    /// A test peer's name and loopback address. A `.resolve()` override is
    /// consulted before the blocking resolver, so no shipped build has one.
    #[cfg(test)]
    pin: Option<(String, std::net::SocketAddr)>,
}

impl FederationHttp {
    fn new(pqc_required: bool) -> Self {
        Self {
            pqc_required,
            public: federation_http_client(pqc_required),
            cosign: CosignPolicy::deduplicating(pqc_required, |event| tracing::warn!("{event}")),
            #[cfg(test)]
            pin: None,
        }
    }

    #[cfg(test)]
    fn pinned(pqc_required: bool, name: &str, addr: std::net::SocketAddr) -> Self {
        let mut http = Self::new(pqc_required);
        http.pin = Some((name.to_string(), addr));
        http.public = http.build(
            helion_pqcrypto::outbound::client_config(pqc_required).expect("outbound TLS config"),
        );
        http
    }

    fn build(&self, tls: rustls::ClientConfig) -> reqwest::Client {
        let builder = federation_client_builder(tls);
        #[cfg(test)]
        let builder = match &self.pin {
            Some((name, addr)) => builder.no_proxy().resolve(name, *addr),
            None => builder,
        };
        builder.build().expect("build federation http client")
    }

    /// The client that reads `cluster`. One with its own CA is built per
    /// fetch, so a rotated or cleared CA takes effect on the next request.
    fn client_for(&self, cluster: &ClusterConfig) -> Result<reqwest::Client, String> {
        let Some(pem) = cluster.ca_cert_pem.as_deref() else {
            return Ok(self.public.clone());
        };
        let tls =
            helion_pqcrypto::outbound::client_config_for_ca(self.pqc_required, pem, &self.cosign)
                .map_err(|e| format!("cluster ca_cert cannot be used: {e}"))?;
        Ok(self.build(tls))
    }
}

impl AnalyticsApiState {
    /// Go's `analyticsQueryAllow` bucket (`ANALYTICS_QUERY_RATE`/
    /// `ANALYTICS_QUERY_BURST`) and an empty cluster list, so the
    /// federation routes 501 until [`Self::with_clusters`] attaches the
    /// enrollment store's live list.
    pub fn new(db: PgPool, auth: AuthState, audit: Option<Arc<AuditLogger>>) -> Self {
        Self {
            db,
            auth,
            audit,
            rate_limiter: Arc::new(RateLimiter::new(
                ANALYTICS_QUERY_RATE,
                ANALYTICS_QUERY_BURST,
            )),
            webauthn_tier: helion_webauthn::Tier::Off,
            clusters: Arc::new(crate::federation_enrollment::EnrolledClusters::empty()),
            http: FederationHttp::new(false),
        }
    }

    /// Shares the enrollment store's live cluster list, so an admin
    /// enroll/rotate/remove reaches the federation routes on the next
    /// request.
    pub fn with_clusters(
        mut self,
        clusters: Arc<crate::federation_enrollment::EnrolledClusters>,
    ) -> Self {
        self.clusters = clusters;
        self
    }

    /// Sets the WebAuthn tier of the admin-only routes.
    pub fn with_webauthn_tier(mut self, tier: helion_webauthn::Tier) -> Self {
        self.webauthn_tier = tier;
        self
    }

    /// Rebuilds the federation client with the outbound TLS config for the
    /// given strictness. The coordinator passes `HELION_PQC_REQUIRED` here;
    /// `false` keeps the classical fallback.
    pub fn with_pqc_required(mut self, pqc_required: bool) -> Self {
        self.http = FederationHttp::new(pqc_required);
        self
    }

    /// Runs the `analyticsQueryAllow` preflight for `principal`. Returns a
    /// 429 response if the caller's bucket is empty.
    #[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
    fn rate_check(&self, principal: &Principal) -> Result<(), axum::response::Response> {
        if self.rate_limiter.allow(&principal.id()) {
            Ok(())
        } else {
            Err(err(
                StatusCode::TOO_MANY_REQUESTS,
                "analytics query rate limit exceeded",
            ))
        }
    }

    /// Admits only an admin, under the WebAuthn tier, to an admin-only
    /// analytics route. `path` names the route in the tier's audit row.
    #[allow(clippy::result_large_err)] // as `rate_check`
    async fn admin_read_gate(
        &self,
        principal: &Principal,
        auth_method: &str,
        path: &str,
    ) -> Result<(), axum::response::Response> {
        authz_check(principal, Action::Admin, &Resource::system())?;
        webauthn_tier_check(
            self.webauthn_tier,
            self.audit.as_ref(),
            principal,
            auth_method,
            path,
        )
        .await
    }
}

impl FromRef<AnalyticsApiState> for AuthState {
    fn from_ref(state: &AnalyticsApiState) -> AuthState {
        state.auth.clone()
    }
}

pub fn router(state: AnalyticsApiState) -> Router {
    Router::new()
        .route("/api/analytics/throughput", get(throughput))
        .route("/api/analytics/node-reliability", get(node_reliability))
        .route(
            "/api/analytics/retry-effectiveness",
            get(retry_effectiveness),
        )
        .route("/api/analytics/queue-wait", get(queue_wait))
        .route("/api/analytics/workflow-outcomes", get(workflow_outcomes))
        .route("/api/analytics/events", get(events))
        .route("/api/analytics/submission-history", get(submission_history))
        .route("/api/analytics/auth-events", get(auth_events))
        .route("/api/analytics/unschedulable", get(unschedulable))
        .route("/api/analytics/registry-growth", get(registry_growth))
        .route("/api/analytics/service-probe", get(service_probe))
        .route(
            "/api/analytics/artifact-throughput",
            get(artifact_throughput),
        )
        .route("/api/analytics/job-logs", get(job_logs))
        .route("/api/analytics/ml-runs", get(ml_runs))
        .route("/api/analytics/federation-export", get(federation_export))
        .route(
            "/api/analytics/federation-aggregate",
            get(federation_aggregate),
        )
        .route(
            "/api/analytics/federation-clusters",
            get(federation_clusters),
        )
        .route(
            "/api/analytics/federation/throughput",
            get(throughput_federation_aggregate),
        )
        .route(
            "/api/analytics/federation/queue-wait",
            get(queue_wait_federation_aggregate),
        )
        .route(
            "/api/analytics/federation/node-reliability",
            get(node_reliability_federation_aggregate),
        )
        .route(
            "/api/analytics/federation/retry-effectiveness",
            get(retry_effectiveness_federation_aggregate),
        )
        .route(
            "/api/analytics/federation/workflow-outcomes",
            get(workflow_outcomes_federation_aggregate),
        )
        .with_state(state)
}

// ── Shared error/response helpers ───────────────────────────────────────────

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

fn err(status: StatusCode, message: impl Into<String>) -> axum::response::Response {
    (
        status,
        Json(ErrorBody {
            error: message.into(),
        }),
    )
        .into_response()
}

fn internal_error(context: &str, cause: sqlx::Error) -> axum::response::Response {
    tracing::error!(error = %cause, context, "analytics query failed");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

fn ok_json(body: impl Serialize) -> axum::response::Response {
    Json(body).into_response()
}

// ── Bucket allowlist ─────────────────────────────────────────────────────────

/// Mirrors `analyticsBuckets`/`parseBucketParam`: a closed set of
/// `date_trunc` widths, so caller-supplied `?bucket=` values never reach the
/// SQL text directly (it isn't parameterisable in this position).
#[derive(Clone, Copy)]
enum Bucket {
    Second,
    Minute,
    Hour,
    Day,
}

impl Bucket {
    /// `default_to_day = false` matches `parseBucketParam`'s "hour" default
    /// (the original throughput/queue-wait endpoints); `true` matches
    /// `bucketFromQuery`'s "minute" default used by artifact-throughput.
    /// Neither Go helper accepted "day" *and* defaulted to it, so the two
    /// defaults stay distinct rather than merged into one shared default.
    fn from_query(params: &std::collections::HashMap<String, String>, default: Bucket) -> Bucket {
        match params.get("bucket").map(String::as_str) {
            Some("second") => Bucket::Second,
            Some("minute") => Bucket::Minute,
            Some("hour") => Bucket::Hour,
            Some("day") => Bucket::Day,
            _ => default,
        }
    }

    fn as_sql(self) -> &'static str {
        match self {
            Bucket::Second => "second",
            Bucket::Minute => "minute",
            Bucket::Hour => "hour",
            Bucket::Day => "day",
        }
    }
}

// ── Time range parsing ───────────────────────────────────────────────────────

/// Formats an envelope timestamp as RFC 3339, the shape Go's `time.Time`
/// marshalled and the dashboard parses (#192).
fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

/// Mirrors `parseTimeRange`: defaults to the last 7 days, rejects malformed/
/// inverted ranges or ranges wider than [`MAX_RANGE_DAYS`].
#[allow(clippy::result_large_err)] // the Err side is an already-built axum::response::Response; every caller returns it immediately rather than storing it
fn parse_time_range(
    params: &std::collections::HashMap<String, String>,
) -> Result<(OffsetDateTime, OffsetDateTime), axum::response::Response> {
    let now = OffsetDateTime::now_utc();
    let from = match params.get("from") {
        Some(v) if !v.is_empty() => OffsetDateTime::parse(v, &Rfc3339).map_err(|_| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid 'from' timestamp: must be RFC3339",
            )
        })?,
        _ => now - Duration::days(7),
    };
    let to = match params.get("to") {
        Some(v) if !v.is_empty() => OffsetDateTime::parse(v, &Rfc3339).map_err(|_| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid 'to' timestamp: must be RFC3339",
            )
        })?,
        _ => now,
    };
    if to <= from {
        return Err(err(StatusCode::BAD_REQUEST, "'to' must be after 'from'"));
    }
    if to - from > Duration::days(MAX_RANGE_DAYS) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "time range exceeds 365-day maximum",
        ));
    }
    Ok((from, to))
}

/// Mirrors `parseLimit`/`parseIntParam`: defaults to `def`, clamps to `max`,
/// falls back to `def` on anything non-numeric or non-positive rather than
/// 400ing (matches the Go originals' "never fail a query over a bad limit"
/// stance for this endpoint family).
fn parse_limit(
    params: &std::collections::HashMap<String, String>,
    key: &str,
    def: i64,
    max: i64,
) -> i64 {
    params
        .get(key)
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .map(|n| n.min(max))
        .unwrap_or(def)
}

/// Audits an analytics read, mirroring `analyticsPreflight`'s step 4. Errors
/// are logged, not surfaced — an audit-write failure shouldn't 500 a read.
async fn audit_query(
    state: &AnalyticsApiState,
    principal: &Principal,
    event: EventType,
    actor: &str,
    details: serde_json::Value,
) {
    let Some(audit) = &state.audit else { return };
    if let Err(e) = audit.log(event, actor, details, Some(principal)) {
        tracing::warn!(error = %e, "analytics audit log failed");
    }
}

// ── throughput ───────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize, serde::Deserialize)]
struct ThroughputRow {
    #[serde(with = "time::serde::rfc3339")]
    hour: OffsetDateTime,
    final_status: String,
    job_count: i64,
    avg_duration_ms: f64,
    p95_duration_ms: f64,
}

async fn throughput(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "throughput"}),
    )
    .await;

    let bucket = Bucket::from_query(&params, Bucket::Hour).as_sql();
    let sql = format!(
        r#"
        SELECT
            date_trunc('{bucket}', completed_at) AS hour,
            final_status,
            COUNT(*)                         AS job_count,
            COALESCE(AVG(duration_ms), 0)::float8    AS avg_duration_ms,
            COALESCE(PERCENTILE_CONT(0.95) WITHIN GROUP (ORDER BY duration_ms), 0)::float8 AS p95_duration_ms
        FROM job_summary
        WHERE completed_at IS NOT NULL
          AND completed_at >= $1
          AND completed_at < $2
        GROUP BY 1, 2
        ORDER BY 1
        "#
    );
    let rows: Vec<ThroughputRow> = match sqlx::query_as(&sql)
        .bind(from)
        .bind(to)
        .fetch_all(&state.db)
        .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("throughput", e),
    };
    ok_json(json!({"from": rfc3339(from), "to": rfc3339(to), "data": rows}))
}

// ── node-reliability ─────────────────────────────────────────────────────────

#[derive(FromRow, Serialize, serde::Deserialize)]
struct NodeReliabilityRow {
    node_id: String,
    address: String,
    jobs_completed: i32,
    jobs_failed: i32,
    failure_rate_pct: f64,
    times_stale: i32,
    times_revoked: i32,
}

async fn node_reliability(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "node-reliability"}),
    )
    .await;

    let rows: Vec<NodeReliabilityRow> = match sqlx::query_as(
        r#"
        SELECT
            node_id,
            COALESCE(address, '')         AS address,
            jobs_completed,
            jobs_failed,
            COALESCE(ROUND(
                jobs_failed::numeric / NULLIF(jobs_completed + jobs_failed, 0) * 100, 2
            ), 0)::float8                         AS failure_rate_pct,
            times_stale,
            times_revoked
        FROM node_summary
        ORDER BY failure_rate_pct DESC
        "#,
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("node-reliability", e),
    };
    ok_json(json!({"data": rows}))
}

// ── retry-effectiveness ───────────────────────────────────────────────────────

#[derive(FromRow, Serialize, serde::Deserialize)]
struct RetryEffectivenessRow {
    category: String,
    final_status: String,
    job_count: i64,
    avg_duration_ms: f64,
}

async fn retry_effectiveness(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "retry-effectiveness"}),
    )
    .await;

    let rows: Vec<RetryEffectivenessRow> = match sqlx::query_as(
        r#"
        SELECT
            CASE WHEN attempts > 1 THEN 'retried' ELSE 'first_attempt' END AS category,
            final_status,
            COUNT(*)            AS job_count,
            COALESCE(AVG(duration_ms), 0)::float8 AS avg_duration_ms
        FROM job_summary
        WHERE final_status IN ('completed', 'failed')
        GROUP BY 1, 2
        "#,
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("retry-effectiveness", e),
    };
    ok_json(json!({"data": rows}))
}

// ── queue-wait ────────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize, serde::Deserialize)]
struct QueueWaitRow {
    #[serde(with = "time::serde::rfc3339")]
    hour: OffsetDateTime,
    avg_wait_ms: f64,
    p95_wait_ms: f64,
    job_count: i64,
}

async fn queue_wait(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "queue-wait"}),
    )
    .await;

    let bucket = Bucket::from_query(&params, Bucket::Hour).as_sql();
    let sql = format!(
        r#"
        SELECT
            date_trunc('{bucket}', started_at) AS hour,
            COALESCE(AVG(EXTRACT(EPOCH FROM (started_at - submitted_at)) * 1000), 0)::float8 AS avg_wait_ms,
            COALESCE(PERCENTILE_CONT(0.95) WITHIN GROUP (
                ORDER BY EXTRACT(EPOCH FROM (started_at - submitted_at)) * 1000
            ), 0)::float8 AS p95_wait_ms,
            COUNT(*) AS job_count
        FROM job_summary
        WHERE started_at IS NOT NULL
          AND started_at >= $1
          AND started_at < $2
        GROUP BY 1
        ORDER BY 1
        "#
    );
    let rows: Vec<QueueWaitRow> = match sqlx::query_as(&sql)
        .bind(from)
        .bind(to)
        .fetch_all(&state.db)
        .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("queue-wait", e),
    };
    ok_json(json!({"from": rfc3339(from), "to": rfc3339(to), "data": rows}))
}

// ── workflow-outcomes ─────────────────────────────────────────────────────────

#[derive(FromRow, Serialize, serde::Deserialize)]
struct WorkflowOutcomeRow {
    event_type: String,
    #[serde(with = "time::serde::rfc3339")]
    day: OffsetDateTime,
    count: i64,
}

async fn workflow_outcomes(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "workflow-outcomes"}),
    )
    .await;

    let rows: Vec<WorkflowOutcomeRow> = match sqlx::query_as(
        r#"
        SELECT
            event_type,
            date_trunc('day', timestamp) AS day,
            COUNT(*) AS count
        FROM events
        WHERE event_type IN ('workflow.completed', 'workflow.failed')
          AND timestamp >= $1
          AND timestamp < $2
        GROUP BY 1, 2
        ORDER BY 2
        "#,
    )
    .bind(from)
    .bind(to)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("workflow-outcomes", e),
    };
    ok_json(json!({"from": rfc3339(from), "to": rfc3339(to), "data": rows}))
}

// ── events ────────────────────────────────────────────────────────────────────

/// Go's `analyticsEvent.Data` is a `[]byte` of the raw JSONB, which
/// `encoding/json` emits as a base64 string; the dashboard and specs decode
/// it with `atob` + `JSON.parse`, so keep that wire shape (#192).
fn json_as_base64<S: serde::Serializer>(v: &serde_json::Value, ser: S) -> Result<S::Ok, S::Error> {
    use base64::Engine as _;
    let bytes = serde_json::to_vec(v).map_err(serde::ser::Error::custom)?;
    ser.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
}

#[derive(FromRow, Serialize)]
struct EventRow {
    id: String,
    event_type: String,
    #[serde(with = "time::serde::rfc3339")]
    timestamp: OffsetDateTime,
    #[serde(serialize_with = "json_as_base64")]
    data: serde_json::Value,
    job_id: Option<String>,
    node_id: Option<String>,
    workflow_id: Option<String>,
}

async fn events(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(&principal, &auth_method, "/api/analytics/events")
        .await
    {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "events"}),
    )
    .await;

    let limit = parse_limit(&params, "limit", 100, MAX_EVENTS_LIMIT);
    let offset = parse_limit(&params, "offset", 0, i64::MAX);
    let event_type = params.get("type").filter(|v| !v.is_empty());

    let query = if let Some(event_type) = event_type {
        sqlx::query_as(
            r#"
            SELECT id::text AS id, event_type, timestamp, data, job_id, node_id, workflow_id
            FROM events
            WHERE event_type = $1
              AND timestamp >= $2
              AND timestamp < $3
            ORDER BY timestamp DESC
            LIMIT $4 OFFSET $5
            "#,
        )
        .bind(event_type)
        .bind(from)
        .bind(to)
        .bind(limit)
        .bind(offset)
    } else {
        sqlx::query_as(
            r#"
            SELECT id::text AS id, event_type, timestamp, data, job_id, node_id, workflow_id
            FROM events
            WHERE timestamp >= $1
              AND timestamp < $2
            ORDER BY timestamp DESC
            LIMIT $3 OFFSET $4
            "#,
        )
        .bind(from)
        .bind(to)
        .bind(limit)
        .bind(offset)
    };

    let rows: Vec<EventRow> = match query.fetch_all(&state.db).await {
        Ok(r) => r,
        Err(e) => return internal_error("events", e),
    };
    ok_json(
        json!({"from": rfc3339(from), "to": rfc3339(to), "limit": limit, "offset": offset, "data": rows}),
    )
}

// ── submission-history ───────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct SubmissionHistoryRow {
    id: String,
    #[serde(with = "time::serde::rfc3339")]
    submitted_at: OffsetDateTime,
    actor: String,
    operator_cn: String,
    source: String,
    kind: String,
    resource_id: String,
    dry_run: bool,
    accepted: bool,
    reject_reason: String,
    user_agent: String,
}

#[derive(Serialize)]
struct SubmissionHistoryResponse {
    rows: Vec<SubmissionHistoryRow>,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

async fn submission_history(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/submission-history",
        )
        .await
    {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.submission_history"}),
    )
    .await;

    let limit = parse_limit(&params, "limit", 50, 500);
    let actor_filter = params.get("actor").filter(|v| !v.is_empty());
    let kind_filter = params
        .get("kind")
        .filter(|v| v.as_str() == "job" || v.as_str() == "workflow");
    let accepted_filter = params.get("accepted").and_then(|v| match v.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    });

    // Same dynamic-predicate shape as the Go original (`sql += ...`
    // per active filter) — each clause still binds through `$n`, never
    // string-interpolates a caller value.
    let mut sql = String::from(
        "SELECT id::text AS id, submitted_at, actor, COALESCE(operator_cn, '') AS operator_cn, source, kind, resource_id, \
         dry_run, accepted, COALESCE(reject_reason, '') AS reject_reason, COALESCE(user_agent, '') AS user_agent \
         FROM submission_history WHERE submitted_at >= $1 AND submitted_at < $2",
    );
    let mut idx = 3;
    if actor_filter.is_some() {
        sql += &format!(" AND actor = ${idx}");
        idx += 1;
    }
    if kind_filter.is_some() {
        sql += &format!(" AND kind = ${idx}");
        idx += 1;
    }
    if accepted_filter.is_some() {
        sql += &format!(" AND accepted = ${idx}");
        idx += 1;
    }
    sql += &format!(" ORDER BY submitted_at DESC LIMIT ${idx}");

    let mut query = sqlx::query_as::<_, SubmissionHistoryRow>(&sql)
        .bind(from)
        .bind(to);
    if let Some(a) = actor_filter {
        query = query.bind(a);
    }
    if let Some(k) = kind_filter {
        query = query.bind(k);
    }
    if let Some(a) = accepted_filter {
        query = query.bind(a);
    }
    query = query.bind(limit + 1);

    let mut rows: Vec<SubmissionHistoryRow> = match query.fetch_all(&state.db).await {
        Ok(r) => r,
        Err(e) => return internal_error("submission-history", e),
    };

    let limit = limit as usize;
    let mut next_cursor = None;
    if rows.len() > limit {
        rows.truncate(limit);
        next_cursor = rows
            .last()
            .map(|r| r.submitted_at.format(&Rfc3339).unwrap_or_default());
    }
    let total = rows.len();
    ok_json(SubmissionHistoryResponse {
        rows,
        total,
        next_cursor,
    })
}

// ── auth-events ───────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct AuthEventRow {
    #[serde(with = "time::serde::rfc3339")]
    occurred_at: OffsetDateTime,
    event_type: String,
    actor: String,
    remote_ip: String,
    user_agent: String,
    reason: String,
}

async fn auth_events(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(&principal, &auth_method, "/api/analytics/auth-events")
        .await
    {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.auth_events"}),
    )
    .await;

    let limit = parse_limit(&params, "limit", 100, 1000);
    let event_type_filter = params.get("event_type").filter(|v| !v.is_empty());

    let rows: Vec<AuthEventRow> = if let Some(event_type) = event_type_filter {
        match sqlx::query_as(
            r#"
            SELECT occurred_at, event_type, COALESCE(actor, '') AS actor,
                   COALESCE(host(remote_ip), '') AS remote_ip, COALESCE(user_agent, '') AS user_agent, COALESCE(reason, '') AS reason
            FROM auth_events
            WHERE occurred_at >= $1 AND occurred_at < $2 AND event_type = $3
            ORDER BY occurred_at DESC LIMIT $4
            "#,
        )
        .bind(from)
        .bind(to)
        .bind(event_type)
        .bind(limit)
        .fetch_all(&state.db)
        .await
        {
            Ok(r) => r,
            Err(e) => return internal_error("auth-events", e),
        }
    } else {
        match sqlx::query_as(
            r#"
            SELECT occurred_at, event_type, COALESCE(actor, '') AS actor,
                   COALESCE(host(remote_ip), '') AS remote_ip, COALESCE(user_agent, '') AS user_agent, COALESCE(reason, '') AS reason
            FROM auth_events
            WHERE occurred_at >= $1 AND occurred_at < $2
            ORDER BY occurred_at DESC LIMIT $3
            "#,
        )
        .bind(from)
        .bind(to)
        .bind(limit)
        .fetch_all(&state.db)
        .await
        {
            Ok(r) => r,
            Err(e) => return internal_error("auth-events", e),
        }
    };
    let total = rows.len();
    ok_json(json!({"rows": rows, "total": total}))
}

// ── unschedulable ─────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct UnschedulableRow {
    #[serde(with = "time::serde::rfc3339")]
    occurred_at: OffsetDateTime,
    job_id: String,
    reason: String,
    selector: String,
}

async fn unschedulable(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.unschedulable"}),
    )
    .await;

    let limit = parse_limit(&params, "limit", 100, 500);
    let rows: Vec<UnschedulableRow> = match sqlx::query_as(
        r#"
        SELECT occurred_at, job_id, reason, selector::text AS selector
        FROM unschedulable_events
        WHERE occurred_at >= $1 AND occurred_at < $2
        ORDER BY occurred_at DESC
        LIMIT $3
        "#,
    )
    .bind(from)
    .bind(to)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("unschedulable", e),
    };
    let total = rows.len();
    ok_json(json!({"rows": rows, "total": total}))
}

// ── registry-growth ───────────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct RegistryGrowthRow {
    day: String,
    kind: String,
    net: i64,
    added: i64,
}

async fn registry_growth(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.registry_growth"}),
    )
    .await;

    let rows: Vec<RegistryGrowthRow> = match sqlx::query_as(
        r#"
        SELECT to_char(date_trunc('day', occurred_at), 'YYYY-MM-DD') AS day,
               kind,
               SUM(CASE WHEN action = 'registered' THEN 1 WHEN action = 'deleted' THEN -1 ELSE 0 END) AS net,
               SUM(CASE WHEN action = 'registered' THEN 1 ELSE 0 END) AS added
        FROM registry_mutations
        WHERE occurred_at >= $1 AND occurred_at < $2
        GROUP BY day, kind
        ORDER BY day ASC, kind ASC
        "#,
    )
    .bind(from)
    .bind(to)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("registry-growth", e),
    };
    ok_json(json!({"rows": rows}))
}

// ── service-probe ─────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct ServiceProbeRow {
    #[serde(with = "time::serde::rfc3339")]
    occurred_at: OffsetDateTime,
    job_id: String,
    new_state: String,
    consecutive_fails: i32,
}

async fn service_probe(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.service_probe"}),
    )
    .await;

    let limit = parse_limit(&params, "limit", 100, 500);
    let job_id_filter = params.get("job_id").filter(|v| !v.is_empty());

    let rows: Vec<ServiceProbeRow> = if let Some(job_id) = job_id_filter {
        match sqlx::query_as(
            r#"
            SELECT occurred_at, job_id, new_state, COALESCE(consecutive_fails, 0) AS consecutive_fails
            FROM service_probe_events
            WHERE occurred_at >= $1 AND occurred_at < $2 AND job_id = $3
            ORDER BY occurred_at DESC LIMIT $4
            "#,
        )
        .bind(from)
        .bind(to)
        .bind(job_id)
        .bind(limit)
        .fetch_all(&state.db)
        .await
        {
            Ok(r) => r,
            Err(e) => return internal_error("service-probe", e),
        }
    } else {
        match sqlx::query_as(
            r#"
            SELECT occurred_at, job_id, new_state, COALESCE(consecutive_fails, 0) AS consecutive_fails
            FROM service_probe_events
            WHERE occurred_at >= $1 AND occurred_at < $2
            ORDER BY occurred_at DESC LIMIT $3
            "#,
        )
        .bind(from)
        .bind(to)
        .bind(limit)
        .fetch_all(&state.db)
        .await
        {
            Ok(r) => r,
            Err(e) => return internal_error("service-probe", e),
        }
    };
    let total = rows.len();
    ok_json(json!({"rows": rows, "total": total}))
}

// ── artifact-throughput ───────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct ArtifactThroughputRow {
    #[serde(with = "time::serde::rfc3339")]
    bucket: OffsetDateTime,
    direction: String,
    bytes: i64,
    count: i64,
}

async fn artifact_throughput(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.artifact_throughput"}),
    )
    .await;

    let bucket = Bucket::from_query(&params, Bucket::Minute).as_sql();
    let sql = format!(
        r#"
        SELECT date_trunc('{bucket}', occurred_at) AS bucket,
               direction,
               COALESCE(SUM(bytes), 0) AS bytes,
               COUNT(*) AS count
        FROM artifact_transfers
        WHERE occurred_at >= $1 AND occurred_at < $2
        GROUP BY bucket, direction
        ORDER BY bucket ASC, direction ASC
        "#
    );
    let rows: Vec<ArtifactThroughputRow> = match sqlx::query_as(&sql)
        .bind(from)
        .bind(to)
        .fetch_all(&state.db)
        .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("artifact-throughput", e),
    };
    ok_json(json!({"rows": rows}))
}

// ── job-logs ──────────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct JobLogRow {
    #[serde(with = "time::serde::rfc3339")]
    occurred_at: OffsetDateTime,
    seq: i64,
    data: String,
    /// "0" = not recorded. A string: nanoseconds do not fit a JavaScript number.
    run_id: String,
}

async fn job_logs(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    // Job output: this route checks no owner, so admins only.
    if let Err(resp) = state
        .admin_read_gate(&principal, &auth_method, "/api/analytics/job-logs")
        .await
    {
        return resp;
    }
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.job_logs"}),
    )
    .await;

    let Some(job_id) = params.get("job_id").filter(|v| !v.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "job_id is required");
    };
    let limit = parse_limit(&params, "limit", 500, 5000);

    let rows: Vec<JobLogRow> = match sqlx::query_as(
        r#"
        SELECT occurred_at, seq, data, run_id::text AS run_id
        FROM (
            SELECT occurred_at, seq, data, 0::bigint AS run_id
            FROM job_log_entries
            WHERE job_id = $1
            UNION ALL
            SELECT occurred_at, seq, data, run_id
            FROM job_log_run_entries
            WHERE job_id = $1
        ) AS l
        ORDER BY l.run_id ASC, l.seq ASC
        LIMIT $2
        "#,
    )
    .bind(job_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("job-logs", e),
    };
    let total = rows.len();
    ok_json(json!({"job_id": job_id, "rows": rows, "total": total}))
}

// ── ml-runs ───────────────────────────────────────────────────────────────────

#[derive(FromRow, Serialize)]
struct MlRunRow {
    workflow_id: String,
    status: String,
    #[serde(with = "time::serde::rfc3339")]
    completed_at: OffsetDateTime,
    job_count: i32,
    success_count: i32,
    failed_count: i32,
    failed_job: String,
    owner_principal: String,
    tags: serde_json::Value,
    #[serde(with = "time::serde::rfc3339::option")]
    started_at: Option<OffsetDateTime>,
    duration_ms: Option<i64>,
}

async fn ml_runs(
    State(state): State<AnalyticsApiState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsQuery,
        &principal.id(),
        json!({"endpoint": "analytics.ml_runs"}),
    )
    .await;

    let limit = parse_limit(&params, "limit", 50, 500);

    // No mandatory time-range filter, mirroring `handleAnalyticsMLRuns` —
    // a demo run completing seconds ago shouldn't risk falling outside a
    // default 24h/7d window on a fresh test cluster.
    let rows: Vec<MlRunRow> = match sqlx::query_as(
        r#"
        SELECT workflow_id, status, completed_at,
               job_count, success_count, failed_count,
               COALESCE(failed_job, '') AS failed_job,
               COALESCE(owner_principal, '') AS owner_principal,
               COALESCE(tags, '{}'::JSONB) AS tags,
               started_at, duration_ms
        FROM workflow_outcomes
        ORDER BY completed_at DESC
        LIMIT $1
        "#,
    )
    .bind(limit)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("ml-runs", e),
    };
    let total = rows.len();
    ok_json(json!({"rows": rows, "total": total}))
}

// ── federation-export ─────────────────────────────────────────────────────────

#[derive(Clone, FromRow, Serialize, serde::Deserialize)]
struct FederationExportRow {
    job_id: String,
    command: String,
    priority: i32,
    workflow_id: String,
    node_id: String,
    final_status: String,
    #[serde(with = "time::serde::rfc3339")]
    submitted_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    started_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    completed_at: Option<OffsetDateTime>,
    duration_ms: Option<i64>,
    attempts: i32,
    last_error: String,
    last_exit_code: Option<i32>,
}

#[derive(Serialize)]
struct FederationExportResponse {
    rows: Vec<FederationExportRow>,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

#[derive(serde::Deserialize)]
struct RemoteFederationExportResponse {
    rows: Vec<FederationExportRow>,
}

/// Mirrors `handleAnalyticsFederationExport` (issue #41): admin-gated raw
/// row dump for an external aggregator, cursor-paginated ascending by
/// `submitted_at` so repeated calls walk the table forward as new rows
/// land.
async fn federation_export(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(&principal, &auth_method, "/api/analytics/federation-export")
        .await
    {
        return resp;
    }

    let limit = parse_limit(&params, "limit", 100, MAX_EVENTS_LIMIT);
    let cursor = match params.get("cursor").filter(|v| !v.is_empty()) {
        Some(v) => match OffsetDateTime::parse(v, &Rfc3339) {
            Ok(t) => t,
            Err(_) => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "invalid 'cursor': must be RFC3339Nano",
                )
            }
        },
        None => OffsetDateTime::UNIX_EPOCH,
    };

    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"cursor": cursor.format(&Rfc3339).unwrap_or_default(), "limit": limit.to_string()}),
    )
    .await;

    let mut rows: Vec<FederationExportRow> = match sqlx::query_as(
        r#"
        SELECT job_id, COALESCE(command, '') AS command, COALESCE(priority, 0) AS priority,
               COALESCE(workflow_id, '') AS workflow_id, COALESCE(node_id, '') AS node_id,
               COALESCE(final_status, '') AS final_status, submitted_at, started_at,
               completed_at, duration_ms, attempts,
               COALESCE(last_error, '') AS last_error, last_exit_code
        FROM job_summary
        WHERE submitted_at > $1
        ORDER BY submitted_at ASC
        LIMIT $2
        "#,
    )
    .bind(cursor)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("federation-export", e),
    };

    let limit = limit as usize;
    let mut next_cursor = None;
    if rows.len() > limit {
        rows.truncate(limit);
        next_cursor = rows
            .last()
            .map(|r| r.submitted_at.format(&Rfc3339).unwrap_or_default());
    }
    let total = rows.len();
    ok_json(FederationExportResponse {
        rows,
        total,
        next_cursor,
    })
}

// ── federation-aggregate (#42) ──────────────────────────────────────────────

/// One coordinator enrolled for cross-cluster aggregation. Enrollment
/// (config source, credential storage) is out of scope for #42 per its own
/// "Scope" section — this only consumes an already-resolved list.
#[derive(Clone)]
pub struct ClusterConfig {
    pub name: String,
    pub base_url: String,
    pub bearer_token: String,
    /// The peer's own CA; `None` = the public roots.
    pub ca_cert_pem: Option<String>,
}

/// A [`FederationExportRow`] tagged with the cluster it came from. #42's
/// spec explicitly rules out dedupe ("rows are cluster-scoped, just
/// concatenated/sorted post-merge") — `cluster` is the only shape change
/// the merge makes versus the single-coordinator row.
#[derive(Serialize)]
struct ClusterTaggedRow {
    cluster: String,
    #[serde(flatten)]
    row: FederationExportRow,
}

#[derive(Serialize)]
struct FederationAggregateResponse {
    rows: Vec<ClusterTaggedRow>,
    total: usize,
    /// Clusters that failed to answer this round — the merge tolerates
    /// partial failure rather than 500ing the whole request over one
    /// unreachable cluster (#42 doesn't specify this, but an aggregator
    /// that hard-fails on the first offline cluster isn't useful for an
    /// operator dashboard).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cluster_errors: Vec<String>,
}

/// Fetches one cluster's own (non-federated) analytics endpoint and decodes
/// its JSON body. Shared by every `federation/*` aggregate handler (#173)
/// and by [`fetch_cluster_rows`] below, so the SSRF guard and error shaping
/// live in exactly one place.
async fn fetch_cluster_json<T: serde::de::DeserializeOwned>(
    http: &FederationHttp,
    cluster: &ClusterConfig,
    path: &str,
    query: &[(&str, String)],
) -> Result<T, String> {
    // #150: same SSRF guard as webhook delivery — enrollment is admin-gated
    // but this is a coordinator-initiated outbound call to an admin-supplied
    // URL, so it gets the same defense-in-depth check.
    if let Ok(url) = url::Url::parse(&cluster.base_url) {
        let blocked = match url.host() {
            Some(url::Host::Ipv4(v4)) => helion_webhooks::is_blocked_target(v4.into()),
            Some(url::Host::Ipv6(v6)) => helion_webhooks::is_blocked_target(v6.into()),
            _ => false,
        };
        if blocked {
            return Err("cluster base_url resolves to a blocked network target".to_string());
        }
        // Rows enrolled before https-only enrollment may hold http; they
        // fail closed rather than send the bearer in cleartext.
        if url.scheme() != "https" {
            return Err("cluster base_url must use https".to_string());
        }
    }
    let resp = http
        .client_for(cluster)?
        .get(format!("{}{path}", cluster.base_url.trim_end_matches('/')))
        .bearer_auth(&cluster.bearer_token)
        .query(query)
        .send()
        .await
        .map_err(helion_webhooks::send_error_text)?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.json::<T>()
        .await
        .map_err(|e| e.without_url().to_string())
}

/// Fetches one cluster's `federation-export` page. Networking is isolated
/// here so [`merge_cluster_rows`] — the part with actual logic — stays a
/// pure, unit-testable function with no HTTP/tokio in the test path.
async fn fetch_cluster_rows(
    http: &FederationHttp,
    cluster: &ClusterConfig,
    limit: i64,
    cursor: Option<&str>,
) -> Result<Vec<FederationExportRow>, String> {
    let mut query = vec![("limit", limit.to_string())];
    if let Some(c) = cursor {
        query.push(("cursor", c.to_string()));
    }
    fetch_cluster_json::<RemoteFederationExportResponse>(
        http,
        cluster,
        "/api/analytics/federation-export",
        &query,
    )
    .await
    .map(|r| r.rows)
}

/// Merges per-cluster row batches into one list, sorted ascending by
/// `submitted_at` to match `federation_export`'s own ordering — a caller
/// walking cursors across clusters sees the same chronological order it
/// would get from a single coordinator.
fn merge_cluster_rows(batches: Vec<(String, Vec<FederationExportRow>)>) -> Vec<ClusterTaggedRow> {
    let mut merged: Vec<ClusterTaggedRow> = batches
        .into_iter()
        .flat_map(|(cluster, rows)| {
            rows.into_iter().map(move |row| ClusterTaggedRow {
                cluster: cluster.clone(),
                row,
            })
        })
        .collect();
    merged.sort_by_key(|r| r.row.submitted_at);
    merged
}

/// Mirrors #41's `federation_export` but fans the same query out to every
/// enrolled cluster concurrently and merges the results (#42). #43's
/// dashboard cluster toggles call this when one or more clusters are
/// active.
async fn federation_aggregate(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation-aggregate",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    if clusters.is_empty() {
        return err(
            StatusCode::NOT_IMPLEMENTED,
            "no clusters enrolled for federation",
        );
    }

    let limit = parse_limit(&params, "limit", 100, MAX_EVENTS_LIMIT);
    let cursor = params
        .get("cursor")
        .filter(|v| !v.is_empty())
        .map(String::as_str);

    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"clusters": clusters.len().to_string(), "limit": limit.to_string()}),
    )
    .await;

    let fetches = clusters.iter().map(|cluster| {
        let cluster = cluster.clone();
        let http = state.http.clone();
        async move {
            let result = fetch_cluster_rows(&http, &cluster, limit, cursor).await;
            (cluster.name, result)
        }
    });
    let results = futures_util::future::join_all(fetches).await;

    let mut batches = Vec::with_capacity(results.len());
    let mut cluster_errors = Vec::new();
    for (name, result) in results {
        match result {
            Ok(rows) => batches.push((name, rows)),
            Err(e) => cluster_errors.push(format!("{name}: {e}")),
        }
    }

    let mut rows = merge_cluster_rows(batches);
    rows.truncate(limit as usize);
    let total = rows.len();
    ok_json(FederationAggregateResponse {
        rows,
        total,
        cluster_errors,
    })
}

#[derive(Serialize)]
struct FederationClustersResponse {
    clusters: Vec<String>,
}

/// Lists enrolled cluster names so the dashboard (#43) can render an
/// on/off toggle per cluster without hardcoding the enrollment list
/// client-side. Same admin gate as the other federation routes; no
/// `base_url`/`bearer_token` in the response — those stay server-side.
async fn federation_clusters(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation-clusters",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    ok_json(FederationClustersResponse {
        clusters: clusters.iter().map(|c| c.name.clone()).collect(),
    })
}

// ── federation: bucketed panels (#173) ───────────────────────────────────────
//
// #42/#43 only federated `job_summary` raw rows (`federation-export`),
// concatenated and sorted post-merge with no arithmetic. The five panels
// below (`throughput`, `queue-wait`, `node-reliability`,
// `retry-effectiveness`, `workflow-outcomes`) each return already
// grouped/bucketed rows from their single-cluster query, so a per-cluster
// concatenation would double-count instead of aggregating — each panel's
// merge function groups by the same key its own SQL `GROUP BY` uses and
// re-derives the aggregate across clusters (sum counts, weight averages by
// count). `node-reliability` is the one panel with no time/status bucket at
// all — it merges by concatenation-with-cluster-tag, the same shape as #42,
// because a node only ever reports into the one cluster it belongs to.
//
// Every handler here shares `federation_aggregate`'s admin gate and
// "empty cluster list -> 501" convention, and reuses each panel's own
// single-cluster route + query-param parsing so the aggregated result stays
// byte-for-byte comparable to a single-coordinator response shape.

#[derive(serde::Deserialize)]
struct RemoteThroughputResponse {
    data: Vec<ThroughputRow>,
}

/// Sums `job_count` and recomputes `avg_duration_ms` as a count-weighted
/// average across clusters for the same `(hour, final_status)` bucket.
/// `p95_duration_ms` can't be merged exactly from already-aggregated
/// percentiles (the underlying samples aren't available here) — this takes
/// the max per-cluster p95 as a conservative, never-understates
/// approximation.
fn merge_throughput_rows(batches: Vec<(String, Vec<ThroughputRow>)>) -> Vec<ThroughputRow> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Acc {
        job_count: i64,
        weighted_duration: f64,
        p95: f64,
    }
    let mut groups: BTreeMap<(i64, String), Acc> = BTreeMap::new();
    for (_cluster, rows) in batches {
        for row in rows {
            let acc = groups
                .entry((row.hour.unix_timestamp(), row.final_status.clone()))
                .or_default();
            acc.weighted_duration += row.avg_duration_ms * row.job_count as f64;
            acc.job_count += row.job_count;
            acc.p95 = acc.p95.max(row.p95_duration_ms);
        }
    }
    groups
        .into_iter()
        .map(|((ts, final_status), acc)| ThroughputRow {
            hour: OffsetDateTime::from_unix_timestamp(ts).unwrap_or(OffsetDateTime::UNIX_EPOCH),
            final_status,
            job_count: acc.job_count,
            avg_duration_ms: if acc.job_count > 0 {
                acc.weighted_duration / acc.job_count as f64
            } else {
                0.0
            },
            p95_duration_ms: acc.p95,
        })
        .collect()
}

async fn throughput_federation_aggregate(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation/throughput",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    if clusters.is_empty() {
        return err(
            StatusCode::NOT_IMPLEMENTED,
            "no clusters enrolled for federation",
        );
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"endpoint": "federation/throughput", "clusters": clusters.len().to_string()}),
    )
    .await;

    let query = [
        ("from", from.format(&Rfc3339).unwrap_or_default()),
        ("to", to.format(&Rfc3339).unwrap_or_default()),
        (
            "bucket",
            Bucket::from_query(&params, Bucket::Hour)
                .as_sql()
                .to_string(),
        ),
    ];
    let fetches = clusters.iter().map(|cluster| {
        let cluster = cluster.clone();
        let http = state.http.clone();
        let query = query.clone();
        async move {
            let result = fetch_cluster_json::<RemoteThroughputResponse>(
                &http,
                &cluster,
                "/api/analytics/throughput",
                &query,
            )
            .await;
            (cluster.name, result.map(|r| r.data))
        }
    });
    let results = futures_util::future::join_all(fetches).await;
    let mut batches = Vec::with_capacity(results.len());
    let mut cluster_errors = Vec::new();
    for (name, result) in results {
        match result {
            Ok(rows) => batches.push((name, rows)),
            Err(e) => cluster_errors.push(format!("{name}: {e}")),
        }
    }
    ok_json(
        json!({"from": rfc3339(from), "to": rfc3339(to), "data": merge_throughput_rows(batches), "cluster_errors": cluster_errors}),
    )
}

#[derive(serde::Deserialize)]
struct RemoteQueueWaitResponse {
    data: Vec<QueueWaitRow>,
}

/// Sums `job_count` and recomputes `avg_wait_ms` as a count-weighted average
/// across clusters for the same `hour` bucket; `p95_wait_ms` takes the max
/// per-cluster p95, same approximation as [`merge_throughput_rows`].
fn merge_queue_wait_rows(batches: Vec<(String, Vec<QueueWaitRow>)>) -> Vec<QueueWaitRow> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Acc {
        job_count: i64,
        weighted_wait: f64,
        p95: f64,
    }
    let mut groups: BTreeMap<i64, Acc> = BTreeMap::new();
    for (_cluster, rows) in batches {
        for row in rows {
            let acc = groups.entry(row.hour.unix_timestamp()).or_default();
            acc.weighted_wait += row.avg_wait_ms * row.job_count as f64;
            acc.job_count += row.job_count;
            acc.p95 = acc.p95.max(row.p95_wait_ms);
        }
    }
    groups
        .into_iter()
        .map(|(ts, acc)| QueueWaitRow {
            hour: OffsetDateTime::from_unix_timestamp(ts).unwrap_or(OffsetDateTime::UNIX_EPOCH),
            avg_wait_ms: if acc.job_count > 0 {
                acc.weighted_wait / acc.job_count as f64
            } else {
                0.0
            },
            p95_wait_ms: acc.p95,
            job_count: acc.job_count,
        })
        .collect()
}

async fn queue_wait_federation_aggregate(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation/queue-wait",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    if clusters.is_empty() {
        return err(
            StatusCode::NOT_IMPLEMENTED,
            "no clusters enrolled for federation",
        );
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"endpoint": "federation/queue-wait", "clusters": clusters.len().to_string()}),
    )
    .await;

    let query = [
        ("from", from.format(&Rfc3339).unwrap_or_default()),
        ("to", to.format(&Rfc3339).unwrap_or_default()),
        (
            "bucket",
            Bucket::from_query(&params, Bucket::Hour)
                .as_sql()
                .to_string(),
        ),
    ];
    let fetches = clusters.iter().map(|cluster| {
        let cluster = cluster.clone();
        let http = state.http.clone();
        let query = query.clone();
        async move {
            let result = fetch_cluster_json::<RemoteQueueWaitResponse>(
                &http,
                &cluster,
                "/api/analytics/queue-wait",
                &query,
            )
            .await;
            (cluster.name, result.map(|r| r.data))
        }
    });
    let results = futures_util::future::join_all(fetches).await;
    let mut batches = Vec::with_capacity(results.len());
    let mut cluster_errors = Vec::new();
    for (name, result) in results {
        match result {
            Ok(rows) => batches.push((name, rows)),
            Err(e) => cluster_errors.push(format!("{name}: {e}")),
        }
    }
    ok_json(
        json!({"from": rfc3339(from), "to": rfc3339(to), "data": merge_queue_wait_rows(batches), "cluster_errors": cluster_errors}),
    )
}

#[derive(serde::Deserialize)]
struct RemoteWorkflowOutcomeResponse {
    data: Vec<WorkflowOutcomeRow>,
}

/// Sums `count` across clusters for the same `(day, event_type)` bucket —
/// no averaged field on this row, so there's nothing to weight.
fn merge_workflow_outcome_rows(
    batches: Vec<(String, Vec<WorkflowOutcomeRow>)>,
) -> Vec<WorkflowOutcomeRow> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<(i64, String), i64> = BTreeMap::new();
    for (_cluster, rows) in batches {
        for row in rows {
            *groups
                .entry((row.day.unix_timestamp(), row.event_type.clone()))
                .or_insert(0) += row.count;
        }
    }
    groups
        .into_iter()
        .map(|((ts, event_type), count)| WorkflowOutcomeRow {
            event_type,
            day: OffsetDateTime::from_unix_timestamp(ts).unwrap_or(OffsetDateTime::UNIX_EPOCH),
            count,
        })
        .collect()
}

async fn workflow_outcomes_federation_aggregate(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation/workflow-outcomes",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    if clusters.is_empty() {
        return err(
            StatusCode::NOT_IMPLEMENTED,
            "no clusters enrolled for federation",
        );
    }
    let (from, to) = match parse_time_range(&params) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"endpoint": "federation/workflow-outcomes", "clusters": clusters.len().to_string()}),
    )
    .await;

    let query = [
        ("from", from.format(&Rfc3339).unwrap_or_default()),
        ("to", to.format(&Rfc3339).unwrap_or_default()),
    ];
    let fetches = clusters.iter().map(|cluster| {
        let cluster = cluster.clone();
        let http = state.http.clone();
        let query = query.clone();
        async move {
            let result = fetch_cluster_json::<RemoteWorkflowOutcomeResponse>(
                &http,
                &cluster,
                "/api/analytics/workflow-outcomes",
                &query,
            )
            .await;
            (cluster.name, result.map(|r| r.data))
        }
    });
    let results = futures_util::future::join_all(fetches).await;
    let mut batches = Vec::with_capacity(results.len());
    let mut cluster_errors = Vec::new();
    for (name, result) in results {
        match result {
            Ok(rows) => batches.push((name, rows)),
            Err(e) => cluster_errors.push(format!("{name}: {e}")),
        }
    }
    ok_json(
        json!({"from": rfc3339(from), "to": rfc3339(to), "data": merge_workflow_outcome_rows(batches), "cluster_errors": cluster_errors}),
    )
}

#[derive(serde::Deserialize)]
struct RemoteRetryEffectivenessResponse {
    data: Vec<RetryEffectivenessRow>,
}

/// Sums `job_count` and recomputes `avg_duration_ms` as a count-weighted
/// average across clusters for the same `(category, final_status)` group —
/// no time bucket on this row, just the retry/first-attempt split.
fn merge_retry_effectiveness_rows(
    batches: Vec<(String, Vec<RetryEffectivenessRow>)>,
) -> Vec<RetryEffectivenessRow> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Acc {
        job_count: i64,
        weighted_duration: f64,
    }
    let mut groups: BTreeMap<(String, String), Acc> = BTreeMap::new();
    for (_cluster, rows) in batches {
        for row in rows {
            let acc = groups
                .entry((row.category.clone(), row.final_status.clone()))
                .or_default();
            acc.weighted_duration += row.avg_duration_ms * row.job_count as f64;
            acc.job_count += row.job_count;
        }
    }
    groups
        .into_iter()
        .map(|((category, final_status), acc)| RetryEffectivenessRow {
            category,
            final_status,
            job_count: acc.job_count,
            avg_duration_ms: if acc.job_count > 0 {
                acc.weighted_duration / acc.job_count as f64
            } else {
                0.0
            },
        })
        .collect()
}

async fn retry_effectiveness_federation_aggregate(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation/retry-effectiveness",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    if clusters.is_empty() {
        return err(
            StatusCode::NOT_IMPLEMENTED,
            "no clusters enrolled for federation",
        );
    }
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"endpoint": "federation/retry-effectiveness", "clusters": clusters.len().to_string()}),
    )
    .await;

    let fetches = clusters.iter().map(|cluster| {
        let cluster = cluster.clone();
        let http = state.http.clone();
        async move {
            let result = fetch_cluster_json::<RemoteRetryEffectivenessResponse>(
                &http,
                &cluster,
                "/api/analytics/retry-effectiveness",
                &[],
            )
            .await;
            (cluster.name, result.map(|r| r.data))
        }
    });
    let results = futures_util::future::join_all(fetches).await;
    let mut batches = Vec::with_capacity(results.len());
    let mut cluster_errors = Vec::new();
    for (name, result) in results {
        match result {
            Ok(rows) => batches.push((name, rows)),
            Err(e) => cluster_errors.push(format!("{name}: {e}")),
        }
    }
    ok_json(
        json!({"data": merge_retry_effectiveness_rows(batches), "cluster_errors": cluster_errors}),
    )
}

#[derive(serde::Deserialize)]
struct RemoteNodeReliabilityResponse {
    data: Vec<NodeReliabilityRow>,
}

/// A [`NodeReliabilityRow`] tagged with the cluster it came from. Unlike the
/// other panels here, node reliability has no time/status bucket to merge
/// arithmetically — a node belongs to exactly one cluster, so per-cluster
/// rows are concatenated and tagged rather than summed, the same shape
/// `merge_cluster_rows` uses for `federation-export`.
#[derive(Serialize)]
struct ClusterTaggedNodeReliabilityRow {
    cluster: String,
    #[serde(flatten)]
    row: NodeReliabilityRow,
}

async fn node_reliability_federation_aggregate(
    State(state): State<AnalyticsApiState>,
    AuthenticatedClaims {
        principal,
        auth_method,
    }: AuthenticatedClaims,
) -> axum::response::Response {
    if let Err(resp) = state.rate_check(&principal) {
        return resp;
    }
    if let Err(resp) = state
        .admin_read_gate(
            &principal,
            &auth_method,
            "/api/analytics/federation/node-reliability",
        )
        .await
    {
        return resp;
    }
    let clusters = state.clusters.snapshot();
    if clusters.is_empty() {
        return err(
            StatusCode::NOT_IMPLEMENTED,
            "no clusters enrolled for federation",
        );
    }
    audit_query(
        &state,
        &principal,
        EventType::AnalyticsFederationExport,
        &principal.id(),
        json!({"endpoint": "federation/node-reliability", "clusters": clusters.len().to_string()}),
    )
    .await;

    let fetches = clusters.iter().map(|cluster| {
        let cluster = cluster.clone();
        let http = state.http.clone();
        async move {
            let result = fetch_cluster_json::<RemoteNodeReliabilityResponse>(
                &http,
                &cluster,
                "/api/analytics/node-reliability",
                &[],
            )
            .await;
            (cluster.name, result.map(|r| r.data))
        }
    });
    let results = futures_util::future::join_all(fetches).await;
    let mut rows = Vec::new();
    let mut cluster_errors = Vec::new();
    for (name, result) in results {
        match result {
            Ok(cluster_rows) => {
                rows.extend(
                    cluster_rows
                        .into_iter()
                        .map(|row| ClusterTaggedNodeReliabilityRow {
                            cluster: name.clone(),
                            row,
                        }),
                )
            }
            Err(e) => cluster_errors.push(format!("{name}: {e}")),
        }
    }
    rows.sort_by(|a, b| b.row.failure_rate_pct.total_cmp(&a.row.failure_rate_pct));
    ok_json(json!({"data": rows, "cluster_errors": cluster_errors}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::server::{ClientHello, ResolvesServerCert};
    use rustls::sign::CertifiedKey;
    use rustls::{NamedGroup, ServerConfig, ServerConnection};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    fn params(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn fetch_to_localhost_fails_with_fixed_message_and_no_url_or_token() {
        let http = FederationHttp::new(false);
        let cluster = ClusterConfig {
            name: "c".into(),
            base_url: "https://localhost:1".into(),
            bearer_token: "tok-secret-176".into(),
            ca_cert_pem: None,
        };
        let err = fetch_cluster_json::<serde_json::Value>(&http, &cluster, "/x", &[])
            .await
            .unwrap_err();
        assert_eq!(err, helion_webhooks::BLOCKED_TARGET_MSG);
        assert!(!err.contains("localhost") && !err.contains("tok-secret-176"));
    }

    #[tokio::test]
    async fn fetch_refuses_a_stored_http_row() {
        let http = FederationHttp::new(false);
        // A hostname, so the literal-address check passes it.
        let cluster = ClusterConfig {
            name: "c".into(),
            base_url: "http://cluster.invalid".into(),
            bearer_token: "tok-secret-176".into(),
            ca_cert_pem: None,
        };
        let err = fetch_cluster_json::<serde_json::Value>(&http, &cluster, "/x", &[])
            .await
            .unwrap_err();
        assert_eq!(err, "cluster base_url must use https");
    }

    /// Calls the client directly: `fetch_cluster_json` refuses both http and
    /// loopback, so a local redirecting server never gets past it.
    #[tokio::test]
    async fn federation_client_does_not_follow_a_redirect() {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/x",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                std::future::ready(StatusCode::OK)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let app = Router::new().route(
            "/x",
            get(move || {
                std::future::ready((
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, format!("http://{target}/x"))],
                ))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let resp = federation_http_client(false)
            .get(format!("http://{first}/x"))
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status().as_u16(), 302);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// A TLS peer on loopback whose certificate, issued by `ca`, names
    /// `peer.test`; it answers any request with `{"ok":true}`.
    async fn tls_peer(ca: &helion_pqcrypto::ca::CA) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let leaf = ca.issue_node_cert("peer.test", &[]).unwrap();
        let config = ca
            .server_tls_config_with_client_auth(&leaf.cert_pem, &leaf.key_pem, false)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                // A client that refuses the certificate ends the handshake.
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    continue;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}",
                    )
                    .await;
                let _ = tls.shutdown().await;
            }
        });
        addr
    }

    /// Fetches from a fresh [`tls_peer`] of `server`, trusting `trusted`.
    async fn fetch_from_peer(
        server: &helion_pqcrypto::ca::CA,
        trusted: Option<&helion_pqcrypto::ca::CA>,
    ) -> Result<serde_json::Value, String> {
        let addr = tls_peer(server).await;
        let http = FederationHttp::pinned(false, "peer.test", addr);
        let cluster = ClusterConfig {
            name: "c".into(),
            base_url: format!("https://peer.test:{}", addr.port()),
            bearer_token: "t".into(),
            ca_cert_pem: trusted.map(|ca| ca.cert_pem().to_string()),
        };
        fetch_cluster_json(&http, &cluster, "/x", &[]).await
    }

    #[tokio::test]
    async fn a_peer_is_read_with_its_enrolled_ca() {
        let ca = helion_pqcrypto::ca::CA::new(None).unwrap();
        let body = fetch_from_peer(&ca, Some(&ca)).await.unwrap();
        assert_eq!(body, json!({"ok": true}));
    }

    #[tokio::test]
    async fn a_peer_is_refused_with_another_ca() {
        let ca = helion_pqcrypto::ca::CA::new(None).unwrap();
        let other = helion_pqcrypto::ca::CA::new(None).unwrap();
        let err = fetch_from_peer(&ca, Some(&other)).await.unwrap_err();
        assert!(err.contains("certificate"), "{err}");
    }

    #[tokio::test]
    async fn a_peer_is_refused_with_no_ca() {
        let ca = helion_pqcrypto::ca::CA::new(None).unwrap();
        let err = fetch_from_peer(&ca, None).await.unwrap_err();
        assert!(err.contains("certificate"), "{err}");
    }

    #[tokio::test]
    async fn a_cluster_with_a_ca_still_refuses_a_blocked_name() {
        let ca = helion_pqcrypto::ca::CA::new(None).unwrap();
        let http = FederationHttp::new(false);
        let cluster = ClusterConfig {
            name: "c".into(),
            base_url: "https://localhost:1".into(),
            bearer_token: "t".into(),
            ca_cert_pem: Some(ca.cert_pem().to_string()),
        };
        let err = fetch_cluster_json::<serde_json::Value>(&http, &cluster, "/x", &[])
            .await
            .unwrap_err();
        assert_eq!(err, helion_webhooks::BLOCKED_TARGET_MSG);
    }

    #[tokio::test]
    async fn stream_logs_job_logs_route_is_admin_only() {
        use tower::ServiceExt as _;

        let dir = tempfile::tempdir().unwrap();
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.path().join("auth-db")).expect("open"));
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        // Nothing listens there: a request that reaches the query fails fast.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy("postgres://u:p@127.0.0.1:1/db")
            .unwrap();
        let state = AnalyticsApiState::new(
            pool,
            AuthState {
                tokens: tokens.clone(),
                groups: None,
            },
            None,
        );

        let status = |role: &str| {
            let token = tokens
                .generate_token(role, role, helion_auth::TOKEN_EXPIRY)
                .unwrap();
            let request = axum::http::Request::get("/api/analytics/job-logs?job_id=j")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            let response = router(state.clone()).oneshot(request);
            async move { response.await.unwrap().status() }
        };

        assert_eq!(status("user").await, StatusCode::FORBIDDEN);
        assert_ne!(status("admin").await, StatusCode::FORBIDDEN);
    }

    const USER_DATA_PATHS: [&str; 3] = [
        "/api/analytics/events",
        "/api/analytics/auth-events",
        "/api/analytics/submission-history",
    ];

    /// A state whose pool connects to nothing, so a request that passes the
    /// gate fails at the query, with a real audit log.
    fn gate_state(
        dir: &std::path::Path,
    ) -> (
        AnalyticsApiState,
        Arc<helion_auth::TokenManager>,
        Arc<AuditLogger>,
    ) {
        let auth_store =
            Arc::new(helion_persistence::Store::open(dir.join("auth-db")).expect("open"));
        let tokens = Arc::new(helion_auth::TokenManager::new(auth_store, None).unwrap());
        let audit_store =
            Arc::new(helion_persistence::Store::open(dir.join("audit")).expect("open"));
        let audit = Arc::new(AuditLogger::new(audit_store, None));
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy("postgres://u:p@127.0.0.1:1/db")
            .unwrap();
        let auth = AuthState {
            tokens: tokens.clone(),
            groups: None,
        };
        let state = AnalyticsApiState::new(pool, auth, Some(audit.clone()));
        (state, tokens, audit)
    }

    async fn get_as(
        app: Router,
        tokens: &helion_auth::TokenManager,
        role: &str,
        path: &str,
    ) -> axum::response::Response {
        use tower::ServiceExt as _;

        let token = tokens
            .generate_token(role, role, helion_auth::TOKEN_EXPIRY)
            .unwrap();
        let request = axum::http::Request::get(path)
            .header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .unwrap();
        app.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn user_data_routes_are_admin_only() {
        let dir = tempfile::tempdir().unwrap();
        let (state, tokens, audit) = gate_state(dir.path());
        let layer_audit = audit.clone();
        // The layer the coordinator puts around every router.
        let app = router(state).layer(axum::middleware::from_fn(move |req, next| {
            let audit = layer_audit.clone();
            async move { crate::auth::auth_audit_scope(audit, req, next).await }
        }));

        for path in USER_DATA_PATHS {
            for role in ["user", "job", "node", "viewer"] {
                let response = get_as(app.clone(), &tokens, role, path).await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{role} {path}");
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["code"], "admin_required", "{role} {path}");
            }
            let response = get_as(app.clone(), &tokens, "admin", path).await;
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "admin {path}"
            );
        }

        let rows = audit
            .query_events(helion_audit::Query {
                event_type: Some(helion_audit::EventType::AuthzDeny),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 12);

        // The totals stay open to every signed-in user.
        let response = get_as(app, &tokens, "user", "/api/analytics/throughput").await;
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn user_data_routes_require_webauthn_when_tier_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let (state, tokens, _audit) = gate_state(dir.path());
        let app = router(state.with_webauthn_tier(helion_webauthn::Tier::On));

        for path in USER_DATA_PATHS {
            let response = get_as(app.clone(), &tokens, "admin", path).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    async fn job_log_and_federation_routes_require_webauthn_when_tier_is_on() {
        const PATHS: [&str; 9] = [
            "/api/analytics/job-logs",
            "/api/analytics/federation-export",
            "/api/analytics/federation-aggregate",
            "/api/analytics/federation-clusters",
            "/api/analytics/federation/throughput",
            "/api/analytics/federation/queue-wait",
            "/api/analytics/federation/node-reliability",
            "/api/analytics/federation/retry-effectiveness",
            "/api/analytics/federation/workflow-outcomes",
        ];
        assert_eq!(PATHS.len(), 9);

        let dir = tempfile::tempdir().unwrap();
        let (state, tokens, _audit) = gate_state(dir.path());
        let app = router(state.with_webauthn_tier(helion_webauthn::Tier::On));

        for path in PATHS {
            let response = get_as(app.clone(), &tokens, "admin", path).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[test]
    fn bucket_from_query_falls_back_to_default_on_unknown() {
        assert!(matches!(
            Bucket::from_query(&params(&[("bucket", "fortnight")]), Bucket::Hour),
            Bucket::Hour
        ));
        assert!(matches!(
            Bucket::from_query(&params(&[]), Bucket::Minute),
            Bucket::Minute
        ));
        assert!(matches!(
            Bucket::from_query(&params(&[("bucket", "day")]), Bucket::Hour),
            Bucket::Day
        ));
    }

    #[test]
    fn parse_limit_clamps_and_defaults() {
        assert_eq!(
            parse_limit(&params(&[("limit", "10")]), "limit", 50, 500),
            10
        );
        assert_eq!(
            parse_limit(&params(&[("limit", "9999")]), "limit", 50, 500),
            500
        );
        assert_eq!(
            parse_limit(&params(&[("limit", "-5")]), "limit", 50, 500),
            50
        );
        assert_eq!(
            parse_limit(&params(&[("limit", "nope")]), "limit", 50, 500),
            50
        );
        assert_eq!(parse_limit(&params(&[]), "limit", 50, 500), 50);
    }

    #[test]
    fn parse_time_range_defaults_to_last_7_days() {
        let (from, to) = parse_time_range(&params(&[])).unwrap();
        assert!(
            to - from >= Duration::days(6) && to - from <= Duration::days(7) + Duration::minutes(1)
        );
    }

    #[test]
    fn parse_time_range_rejects_inverted_range() {
        let p = params(&[
            ("from", "2026-01-02T00:00:00Z"),
            ("to", "2026-01-01T00:00:00Z"),
        ]);
        assert!(parse_time_range(&p).is_err());
    }

    #[test]
    fn parse_time_range_rejects_range_over_365_days() {
        let p = params(&[
            ("from", "2020-01-01T00:00:00Z"),
            ("to", "2026-01-01T00:00:00Z"),
        ]);
        assert!(parse_time_range(&p).is_err());
    }

    #[test]
    fn parse_time_range_rejects_malformed_timestamp() {
        let p = params(&[("from", "not-a-date")]);
        assert!(parse_time_range(&p).is_err());
    }

    fn row_at(seconds: i64) -> FederationExportRow {
        FederationExportRow {
            job_id: "job".into(),
            command: "cmd".into(),
            priority: 0,
            workflow_id: "wf".into(),
            node_id: "node".into(),
            final_status: "succeeded".into(),
            submitted_at: OffsetDateTime::UNIX_EPOCH + Duration::seconds(seconds),
            started_at: None,
            completed_at: None,
            duration_ms: None,
            attempts: 1,
            last_error: String::new(),
            last_exit_code: None,
        }
    }

    #[test]
    fn merge_cluster_rows_sorts_across_clusters_without_dedupe() {
        let batches = vec![
            ("us".to_string(), vec![row_at(30), row_at(10)]),
            ("eu".to_string(), vec![row_at(20)]),
        ];
        let merged = merge_cluster_rows(batches);
        let seconds: Vec<i64> = merged
            .iter()
            .map(|r| (r.row.submitted_at - OffsetDateTime::UNIX_EPOCH).whole_seconds())
            .collect();
        assert_eq!(seconds, vec![10, 20, 30]);
        assert_eq!(
            merged.len(),
            3,
            "no dedupe across clusters, per #42's scope"
        );
        assert_eq!(merged[0].cluster, "us");
        assert_eq!(merged[1].cluster, "eu");
    }

    #[test]
    fn merge_cluster_rows_empty_batches_yields_empty() {
        assert!(merge_cluster_rows(vec![]).is_empty());
    }

    #[tokio::test]
    async fn fetch_cluster_rows_rejects_loopback_and_private_targets() {
        let http = FederationHttp::new(false);
        for base_url in [
            "http://127.0.0.1:9999",
            "http://169.254.169.254",
            "http://10.0.0.5:8080",
            "http://[::1]:8080",
        ] {
            let cluster = ClusterConfig {
                name: "evil".into(),
                base_url: base_url.into(),
                bearer_token: "t".into(),
                ca_cert_pem: None,
            };
            let err = match fetch_cluster_rows(&http, &cluster, 10, None).await {
                Ok(_) => panic!("{base_url}: expected blocked-target error, got Ok"),
                Err(e) => e,
            };
            assert!(
                err.contains("blocked network target"),
                "{base_url}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn merge_throughput_rows_sums_counts_and_weighs_average_by_count() {
        let hour = OffsetDateTime::UNIX_EPOCH + Duration::hours(3);
        let batches = vec![
            (
                "us".to_string(),
                vec![ThroughputRow {
                    hour,
                    final_status: "completed".into(),
                    job_count: 3,
                    avg_duration_ms: 100.0,
                    p95_duration_ms: 150.0,
                }],
            ),
            (
                "eu".to_string(),
                vec![ThroughputRow {
                    hour,
                    final_status: "completed".into(),
                    job_count: 1,
                    avg_duration_ms: 300.0,
                    p95_duration_ms: 120.0,
                }],
            ),
        ];
        let merged = merge_throughput_rows(batches);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].job_count, 4);
        // (3*100 + 1*300) / 4 = 150
        assert!((merged[0].avg_duration_ms - 150.0).abs() < 1e-9);
        assert_eq!(
            merged[0].p95_duration_ms, 150.0,
            "p95 takes the max across clusters"
        );
    }

    #[test]
    fn merge_throughput_rows_keeps_distinct_status_buckets_separate() {
        let hour = OffsetDateTime::UNIX_EPOCH;
        let batches = vec![(
            "us".to_string(),
            vec![
                ThroughputRow {
                    hour,
                    final_status: "completed".into(),
                    job_count: 1,
                    avg_duration_ms: 10.0,
                    p95_duration_ms: 10.0,
                },
                ThroughputRow {
                    hour,
                    final_status: "failed".into(),
                    job_count: 1,
                    avg_duration_ms: 20.0,
                    p95_duration_ms: 20.0,
                },
            ],
        )];
        assert_eq!(merge_throughput_rows(batches).len(), 2);
    }

    #[test]
    fn merge_queue_wait_rows_sums_counts_and_weighs_average_by_count() {
        let hour = OffsetDateTime::UNIX_EPOCH + Duration::hours(1);
        let batches = vec![
            (
                "us".to_string(),
                vec![QueueWaitRow {
                    hour,
                    avg_wait_ms: 100.0,
                    p95_wait_ms: 200.0,
                    job_count: 2,
                }],
            ),
            (
                "eu".to_string(),
                vec![QueueWaitRow {
                    hour,
                    avg_wait_ms: 400.0,
                    p95_wait_ms: 150.0,
                    job_count: 2,
                }],
            ),
        ];
        let merged = merge_queue_wait_rows(batches);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].job_count, 4);
        assert!((merged[0].avg_wait_ms - 250.0).abs() < 1e-9);
        assert_eq!(merged[0].p95_wait_ms, 200.0);
    }

    #[test]
    fn merge_queue_wait_rows_empty_batches_yields_empty() {
        assert!(merge_queue_wait_rows(vec![]).is_empty());
    }

    // #192 — timestamps go over the wire as RFC 3339 strings (Go's
    // time.Time shape), not `time`'s default tuple, and round-trip so
    // federation-aggregate can decode a peer cluster's rows.
    #[test]
    fn event_row_data_serializes_as_base64_json_like_go_bytes() {
        use base64::Engine as _;
        let row = EventRow {
            id: "e1".into(),
            event_type: "job.submitted".into(),
            timestamp: OffsetDateTime::UNIX_EPOCH,
            data: json!({"job_id": "j1"}),
            job_id: Some("j1".into()),
            node_id: None,
            workflow_id: None,
        };
        let v = serde_json::to_value(&row).unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(v["data"].as_str().unwrap())
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(payload["job_id"], "j1");
    }

    #[test]
    fn row_timestamps_serialize_as_rfc3339_and_round_trip() {
        let hour = OffsetDateTime::UNIX_EPOCH + Duration::hours(3);
        let row = QueueWaitRow {
            hour,
            avg_wait_ms: 1.5,
            p95_wait_ms: 2.0,
            job_count: 1,
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(v["hour"], "1970-01-01T03:00:00Z");
        let back: QueueWaitRow = serde_json::from_value(v).unwrap();
        assert_eq!(back.hour, hour);
        assert_eq!(rfc3339(hour), "1970-01-01T03:00:00Z");
    }

    #[test]
    fn merge_workflow_outcome_rows_sums_counts_per_bucket() {
        let day = OffsetDateTime::UNIX_EPOCH + Duration::days(2);
        let batches = vec![
            (
                "us".to_string(),
                vec![WorkflowOutcomeRow {
                    event_type: "workflow.completed".into(),
                    day,
                    count: 5,
                }],
            ),
            (
                "eu".to_string(),
                vec![WorkflowOutcomeRow {
                    event_type: "workflow.completed".into(),
                    day,
                    count: 7,
                }],
            ),
            (
                "apac".to_string(),
                vec![WorkflowOutcomeRow {
                    event_type: "workflow.failed".into(),
                    day,
                    count: 1,
                }],
            ),
        ];
        let merged = merge_workflow_outcome_rows(batches);
        assert_eq!(merged.len(), 2, "distinct event_type buckets stay separate");
        let completed = merged
            .iter()
            .find(|r| r.event_type == "workflow.completed")
            .unwrap();
        assert_eq!(completed.count, 12);
        let failed = merged
            .iter()
            .find(|r| r.event_type == "workflow.failed")
            .unwrap();
        assert_eq!(failed.count, 1);
    }

    #[test]
    fn merge_retry_effectiveness_rows_sums_counts_and_weighs_average_by_count() {
        let batches = vec![
            (
                "us".to_string(),
                vec![RetryEffectivenessRow {
                    category: "retried".into(),
                    final_status: "completed".into(),
                    job_count: 1,
                    avg_duration_ms: 500.0,
                }],
            ),
            (
                "eu".to_string(),
                vec![RetryEffectivenessRow {
                    category: "retried".into(),
                    final_status: "completed".into(),
                    job_count: 3,
                    avg_duration_ms: 100.0,
                }],
            ),
        ];
        let merged = merge_retry_effectiveness_rows(batches);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].job_count, 4);
        // (1*500 + 3*100) / 4 = 200
        assert!((merged[0].avg_duration_ms - 200.0).abs() < 1e-9);
    }

    #[test]
    fn merge_retry_effectiveness_rows_keeps_distinct_category_status_pairs_separate() {
        let batches = vec![(
            "us".to_string(),
            vec![
                RetryEffectivenessRow {
                    category: "retried".into(),
                    final_status: "completed".into(),
                    job_count: 1,
                    avg_duration_ms: 1.0,
                },
                RetryEffectivenessRow {
                    category: "first_attempt".into(),
                    final_status: "completed".into(),
                    job_count: 1,
                    avg_duration_ms: 1.0,
                },
            ],
        )];
        assert_eq!(merge_retry_effectiveness_rows(batches).len(), 2);
    }

    /// What the server saw of one client handshake.
    struct Seen {
        offered: Vec<NamedGroup>,
        negotiated: Option<NamedGroup>,
        error: Option<rustls::Error>,
    }

    /// Records the groups the ClientHello offers, then answers with `key`.
    #[derive(Debug)]
    struct RecordGroups {
        offered: Arc<Mutex<Vec<NamedGroup>>>,
        key: Arc<CertifiedKey>,
    }

    impl ResolvesServerCert for RecordGroups {
        fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            *self.offered.lock().unwrap() = hello.named_groups().unwrap_or_default().to_vec();
            Some(self.key.clone())
        }
    }

    /// Drives one server handshake over `sock` with only `kx_groups`.
    fn observe(
        sock: &mut TcpStream,
        kx_groups: Vec<&'static dyn SupportedKxGroup>,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
    ) -> Seen {
        let provider = Arc::new(CryptoProvider {
            kx_groups,
            ..aws_lc_rs::default_provider()
        });
        let offered = Arc::new(Mutex::new(Vec::new()));
        let resolver = RecordGroups {
            offered: offered.clone(),
            key: Arc::new(CertifiedKey::from_der(vec![cert], key, &provider).unwrap()),
        };
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        let mut conn = ServerConnection::new(Arc::new(config)).unwrap();
        let mut error = None;
        while conn.is_handshaking() {
            if let Err(e) = conn.complete_io(sock) {
                error = Some(
                    *e.into_inner()
                        .expect("a TLS error, not a socket error")
                        .downcast::<rustls::Error>()
                        .expect("a rustls error"),
                );
                break;
            }
        }
        let offered = offered.lock().unwrap().clone();
        Seen {
            offered,
            negotiated: conn.negotiated_key_exchange_group().map(|g| g.name()),
            error,
        }
    }

    fn hybrid_only() -> Vec<&'static dyn SupportedKxGroup> {
        vec![aws_lc_rs::kx_group::X25519MLKEM768]
    }

    fn classical_only() -> Vec<&'static dyn SupportedKxGroup> {
        use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519};
        vec![X25519, SECP256R1, SECP384R1]
    }

    /// Sends one request from the federation client to a peer limited to
    /// `kx_groups`. The client refuses the peer's certificate (it trusts webpki
    /// roots only), after the server has chosen the group. With no group in
    /// common, the server refuses first.
    async fn federation_handshake(
        strict: bool,
        kx_groups: Vec<&'static dyn SupportedKxGroup>,
    ) -> Seen {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cert = helion_pqcrypto::ca::CA::new(None)
            .unwrap()
            .issue_node_cert("localhost-server", &[])
            .unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let mut sock = sock.unwrap();
                sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let seen = observe(
                    &mut sock,
                    kx_groups.clone(),
                    CertificateDer::from_pem_slice(cert.cert_pem.as_bytes()).unwrap(),
                    PrivateKeyDer::from_pem_slice(cert.key_pem.as_bytes()).unwrap(),
                );
                if tx.send(seen).is_err() {
                    break;
                }
            }
        });
        let sent = federation_http_client(strict)
            .get(format!("https://127.0.0.1:{port}/"))
            .send()
            .await;
        assert!(sent.is_err());
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap()
    }

    #[tokio::test]
    async fn federation_client_negotiates_hybrid_with_hybrid_only_peer_in_both_modes() {
        for strict in [false, true] {
            let seen = federation_handshake(strict, hybrid_only()).await;
            assert_eq!(seen.offered.first(), Some(&NamedGroup::X25519MLKEM768));
            assert_eq!(
                seen.negotiated,
                Some(NamedGroup::X25519MLKEM768),
                "strict={strict}"
            );
        }
    }

    #[tokio::test]
    async fn federation_client_falls_back_to_x25519_with_classical_only_peer() {
        let seen = federation_handshake(false, classical_only()).await;
        assert_eq!(seen.negotiated, Some(NamedGroup::X25519));
    }

    #[tokio::test]
    async fn strict_federation_client_refuses_classical_only_peer() {
        let seen = federation_handshake(true, classical_only()).await;
        assert_eq!(
            seen.error,
            Some(rustls::Error::PeerIncompatible(
                rustls::PeerIncompatible::NoKxGroupsInCommon
            ))
        );
    }
}
