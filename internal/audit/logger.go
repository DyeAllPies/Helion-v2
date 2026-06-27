// internal/audit/logger.go
//
// Audit logging for security and operational events.
//
// Phase 4 requirements:
// ────────────────────
// Audit events for:
//   - Node register / revoke
//   - Job submit / state transitions
//   - Auth failures
//   - Rate limit hits
//   - Coordinator start / stop
//
// Storage:
// ───────
// Events are stored in BadgerDB with time-ordered keys:
//   audit:<timestamp_nanos>:<event_id>
//
// This allows efficient range scans for time-based queries and pagination.
//
// TTL:
// ───
// Audit events have a configurable TTL (default 90 days) to prevent
// unbounded growth. This can be disabled by setting TTL to 0.

package audit

import (
	"context"
	"encoding/json"
	"fmt"
	"sync/atomic"
	"time"

	"github.com/google/uuid"

	"github.com/DyeAllPies/Helion-v2/internal/principal"
)

// Event types (matches design document Phase 4 requirements)
const (
	EventNodeRegister       = "node_register"
	EventNodeRevoke         = "node_revoke"
	EventJobSubmit          = "job_submit"
	EventJobStateTransition = "job_state_transition"
	EventAuthFailure        = "auth_failure"
	EventRateLimitHit       = "rate_limit_hit"
	EventCoordinatorStart   = "coordinator_start"
	EventCoordinatorStop    = "coordinator_stop"
	EventSecurityViolation  = "security_violation"
	// Feature 24 — dry-run preflight. Distinct event types so
	// security reviewers can filter real submits from validation
	// probes in the audit log. Same actor, same target id, same
	// rate-limit bucket as the corresponding real-path event.
	//
	// Naming is per-domain to stay consistent with what each
	// handler family already emits on the real path:
	//   - jobs / workflows use snake_case ("job_submit")
	//   - dataset / model registry uses dotted names
	//     ("dataset.registered", see handlers_registry.go)
	EventJobDryRun       = "job_dry_run"
	EventJobPriorityEdit = "job_priority_edit"
	EventWorkflowSubmit  = "workflow_submit"
	EventWorkflowDryRun = "workflow_dry_run"
	EventDatasetRegister = "dataset.registered"
	EventDatasetDryRun   = "dataset.dry_run"
	EventModelRegister   = "model.registered"
	EventModelDryRun     = "model.dry_run"

	// Feature 25 — env-var denylist. Two distinct events so a reviewer
	// can filter "someone tried to set LD_PRELOAD" from "legitimate
	// override on a GPU-pinned job" without parsing details.
	//
	//   EventEnvDenylistReject   — submit/workflow REJECTED at 400
	//                              because its env carried a denylisted
	//                              key without a matching per-node
	//                              exception. Detail field carries
	//                              the blocked key + job/workflow id.
	//   EventEnvDenylistOverride — submit/workflow ACCEPTED but with a
	//                              denylisted key let through by a
	//                              HELION_ENV_DENYLIST_EXCEPTIONS rule.
	//                              One event per overridden key so the
	//                              audit log shows which escape hatch
	//                              fired.
	EventEnvDenylistReject   = "env_denylist_reject"
	EventEnvDenylistOverride = "env_denylist_override"

	// Feature 26 — secret env var reveal.
	//
	//   EventSecretRevealed — admin used POST /admin/jobs/{id}/
	//                         reveal-secret to read back a declared
	//                         secret value. Detail carries job_id,
	//                         key, reason (operator-supplied), and
	//                         is emitted BEFORE the value goes in the
	//                         response so a downed audit sink fails
	//                         the reveal closed.
	//   EventSecretRevealReject — same endpoint but the request was
	//                             rejected (unknown job, key not on
	//                             the job's secret list, malformed
	//                             request, rate limit). Also audited
	//                             so probes of "which keys are
	//                             secret on which jobs?" show up.
	EventSecretRevealed     = "secret_revealed"
	EventSecretRevealReject = "secret_reveal_reject"

	// Feature 27 — browser mTLS for dashboard operators.
	//
	//   EventOperatorCertIssued — admin used
	//     POST /admin/operator-certs to mint a new client cert.
	//     Detail: common_name, serial_hex, fingerprint_hex,
	//     not_before, not_after. Never carries the private key or
	//     PKCS#12 password — those are one-shot response-only.
	//
	//   EventOperatorCertReject — same endpoint but the request was
	//     rejected (bad body, validation failed, issuance failed).
	//     Detail carries the reject reason + common_name if parsed.
	//
	//   EventOperatorCertMissing — fires under
	//     HELION_REST_CLIENT_CERT_REQUIRED=warn when a cert-less
	//     request arrives, AND under =on when such a request is
	//     refused at 401. Used by the staged-rollout workflow:
	//     `warn` the log, identify operators still on bearer-only,
	//     then flip to `on`.
	EventOperatorCertIssued  = "operator_cert_issued"
	EventOperatorCertReject  = "operator_cert_reject"
	EventOperatorCertMissing = "operator_cert_missing"

	// Feature 31 — operator-cert revocation.
	//
	//   EventOperatorCertRevoked fires when an admin invalidates
	//   a specific operator-cert serial via
	//   POST /admin/operator-certs/{serial}/revoke. Detail
	//   carries serial_hex, common_name (at revocation time),
	//   revoked_by (Principal ID), reason, idempotent (bool —
	//   true when the same serial was revoked previously and
	//   the endpoint is returning the existing record).
	//
	//   EventOperatorCertRevokedUsed fires when a client cert
	//   that chains to the CA is presented AND its serial is
	//   in the revocation set. In `warn` tier the request is
	//   allowed but the event is recorded; in `on` tier the
	//   request is refused 401 and the event still lands.
	//   Detail carries serial_hex, common_name (from the cert
	//   subject), remote (peer address), enforced (bool).
	EventOperatorCertRevoked     = "operator_cert_revoked"
	EventOperatorCertRevokedUsed = "operator_cert_revoked_used"

	// Feature 37 — authorization-policy denials.
	//
	//   EventAuthzDeny — fires on every 403 emitted by the
	//   authz evaluator. Detail carries the policy code
	//   ("not_owner", "admin_required", "node_not_allowed",
	//   "job_scope_mismatch", "legacy_owner_admin_only",
	//   "anonymous_denied", …), the action attempted, and
	//   the resource kind + id + owner. A sudden drop in
	//   authz_deny volume after a deploy is an alert — the
	//   policy engine may have silently widened.
	//
	// Distinct from EventAuthFailure (feature 35): that event
	// covers AUTHENTICATION failures (401 — bad/missing JWT);
	// this event covers AUTHORISATION denials (403 — valid
	// identity but policy refused).
	EventAuthzDeny = "authz_deny"

	// Feature 38 — group + share lifecycle.
	//
	// Each event carries enough context to answer
	// "who gained access to this resource in the last 24h?"
	// without scanning raw audit keys:
	//
	//   EventGroupCreated        details: {name, created_by}
	//   EventGroupDeleted        details: {name, deleted_by}
	//   EventGroupMemberAdded    details: {name, principal_id, added_by}
	//   EventGroupMemberRemoved  details: {name, principal_id, removed_by}
	//   EventResourceShared      details: {resource_kind, resource_id,
	//                                      grantee, actions, granted_by}
	//   EventResourceShareRevoked details:{resource_kind, resource_id,
	//                                      grantee, revoked_by}
	//
	// The analytics auth-events panel (feature 28) renders each
	// of these as its own type so dashboard viewers can filter
	// by event family. Security reviewers watch EventResourceShared
	// velocity for anomalies ("admin just granted reveal on
	// 200 jobs in an hour").
	EventGroupCreated         = "group_created"
	EventGroupDeleted         = "group_deleted"
	EventGroupMemberAdded     = "group_member_added"
	EventGroupMemberRemoved   = "group_member_removed"
	EventResourceShared       = "resource_shared"
	EventResourceShareRevoked = "resource_share_revoked"

	// Issue #9 — webhook registration. Secrets are never logged;
	// details carry only the webhook ID, URL, and topics.
	EventWebhookCreated = "webhook_created"
	EventWebhookDeleted = "webhook_deleted"

	// Feature 30 — envelope-encryption rotation sweep. Fired
	// by the admin rotate endpoint both on success and on
	// failure so a sweep that fell over mid-way still leaves
	// a paper trail. Details carry active_version,
	// loaded_versions, rewrapped_envelopes, scanned_records,
	// and (on failure) error.
	EventSecretStoreRotate = "secretstore_rotate"

	// Feature 33 — JWT ↔ cert-CN binding enforcement.
	//
	//   EventTokenCertCNMismatch fires when a token carrying
	//   a non-empty `required_cn` claim reaches authMiddleware
	//   AND the request did not arrive with a verified client
	//   cert whose CN matches. The middleware refuses the
	//   request with 401 before any downstream handler runs.
	//
	//   Detail shape:
	//     subject         — JWT subject claim
	//     required_cn     — the CN the token was bound to
	//     observed_cn     — the cert CN actually seen (or ""
	//                       when cert-less)
	//     remote          — request RemoteAddr
	//     path            — request URL.Path
	//     jti             — the token's JWT ID for revocation
	//                       tracing
	//
	//   A sudden spike in this event is a strong signal of a
	//   leaked admin token being used from an unauthorised
	//   operator's browser.
	EventTokenCertCNMismatch = "token_cert_cn_mismatch"

	// Feature 34 — WebAuthn / FIDO2 lifecycle events.
	//
	//   EventWebAuthnRegistered — an operator completed the
	//     register-begin + register-finish ceremony and a
	//     credential landed in the store. Details: subject,
	//     credential_id, label, bound_cert_cn (if any),
	//     registered_by (the admin principal).
	//
	//   EventWebAuthnRegisterReject — register-begin or
	//     register-finish was refused (missing / invalid
	//     JSON, failed attestation verification, duplicate
	//     credential ID). Details: subject, reason.
	//
	//   EventWebAuthnAuthenticated — a login-finish assertion
	//     verified AND a WebAuthn-backed JWT was minted.
	//     Details: subject, credential_id, jti (new JWT).
	//
	//   EventWebAuthnLoginReject — login-finish failed
	//     (missing session, replay detected, signature
	//     invalid, unknown credential ID). Details: subject,
	//     reason, credential_id (if known).
	//
	//   EventWebAuthnRevoked — an admin called
	//     DELETE /admin/webauthn/credentials/{id}. Details:
	//     credential_id, operator_cn, revoked_by, reason.
	//
	//   EventWebAuthnRequired — fires in `warn` tier on every
	//     admin-surface request whose token is NOT
	//     WebAuthn-backed. Details: subject, path, remote.
	//     `on` tier audits the SAME event (with enforced:
	//     true) plus refuses the request 401.
	EventWebAuthnRegistered      = "webauthn_registered"
	EventWebAuthnRegisterReject  = "webauthn_register_reject"
	EventWebAuthnAuthenticated   = "webauthn_authenticated"
	EventWebAuthnLoginReject     = "webauthn_login_reject"
	EventWebAuthnRevoked         = "webauthn_revoked"
	EventWebAuthnRequired        = "webauthn_required"

	// Issue #48 — key-level secret ACL policy rules (part 2 of
	// the #27 breakdown). Rule CRUD is admin-only; enforcement
	// denials are audited so a denied set/reveal attempt shows
	// up alongside EventSecretRevealReject in the same review.
	//
	//   EventSecretPolicyCreated details: {id, action, key_pattern, group, created_by}
	//   EventSecretPolicyDeleted details: {id, deleted_by}
	//   EventSecretPolicyDeny    details: {action, key, job_id (reveal only), reason}
	EventSecretPolicyCreated = "secret_policy_created"
	EventSecretPolicyDeleted = "secret_policy_deleted"
	EventSecretPolicyDeny    = "secret_policy_deny"
)

// Event represents a single audit log entry.
//
// Feature 35: Actor stays as the legacy bare-string shape (user ID,
// node ID, "system", "unknown") for back-compat with existing
// tests + external consumers. Two new fields carry the typed
// identity:
//
//   - Principal is the full prefix-qualified Principal ID when
//     the Log call was made from a context with a Principal
//     available (REST handlers after authMiddleware ran, gRPC
//     handlers after the node principal was stamped,
//     coordinator-internal loops that explicitly stamp a service
//     principal). Empty string when no Principal was in context —
//     callers that pass a bare actor string through Log() without
//     populating the context still produce a valid Event; the new
//     fields are just missing.
//
//   - PrincipalKind is the derived Kind string (one of the
//     principal.Kind values: "user", "operator", "node",
//     "service", "job", "anonymous"). Lets the dashboard filter /
//     badge-render by kind without parsing the ID prefix.
//
// Post-migration (feature 36+), Actor becomes a computed alias
// for Principal's suffix; we keep both for one release so external
// consumers can migrate.
type Event struct {
	ID            string                 `json:"id"`
	Timestamp     time.Time              `json:"timestamp"`
	Type          string                 `json:"type"`
	Actor         string                 `json:"actor"` // Node ID, user ID, or "system"
	Principal     string                 `json:"principal,omitempty"`      // feature 35 — "user:alice" etc.
	PrincipalKind string                 `json:"principal_kind,omitempty"` // feature 35 — "user"/"operator"/...
	Details       map[string]interface{} `json:"details"`
}

// Store is the interface for persisting audit events.
type Store interface {
	Put(ctx context.Context, key string, value []byte) error
	PutWithTTL(ctx context.Context, key string, value []byte, ttl time.Duration) error
	Scan(ctx context.Context, prefix string, limit int) ([][]byte, error)
}

// Logger writes audit events to persistent storage.
type Logger struct {
	store   Store
	ttl     time.Duration // TTL for audit events (0 = no expiry)
	seq     atomic.Int64  // monotonic counter; tiebreaker for same-nanosecond keys
}

// NewLogger creates an audit logger with the given store and TTL.
// A TTL of 0 means events never expire.
func NewLogger(store Store, ttl time.Duration) *Logger {
	return &Logger{
		store: store,
		ttl:   ttl,
	}
}

// Log records an audit event.
// Returns error if the event could not be persisted.
//
// Feature 35: if ctx carries a Principal (stamped by
// authMiddleware, clientCertMiddleware, grpcserver node handlers,
// or a coordinator-internal loop using a service principal), the
// resulting Event carries its full ID + Kind. The legacy `actor`
// parameter is NOT overridden — some callers legitimately pass a
// bare string derived from other logic (e.g. LogNodeRegister
// passes the node ID it just registered, which may differ from a
// Principal in context). Principal + Actor coexist; downstream
// consumers can filter on whichever fits.
func (l *Logger) Log(ctx context.Context, eventType, actor string, details map[string]interface{}) error {
	event := Event{
		ID:        uuid.New().String(),
		Timestamp: time.Now(),
		Type:      eventType,
		Actor:     actor,
		Details:   details,
	}
	if p := principal.FromContext(ctx); p != nil && p.Kind != principal.KindAnonymous {
		event.Principal = p.ID
		event.PrincipalKind = string(p.Kind)
	}

	data, err := json.Marshal(event)
	if err != nil {
		return fmt.Errorf("marshal audit event: %w", err)
	}

	// Key format: "audit:<timestamp_nanos>:<seq>:<event_id>"
	// The monotonic sequence number breaks ties between events with the same
	// nanosecond timestamp, ensuring keys are unique even under high write rates.
	seq := l.seq.Add(1)
	key := fmt.Sprintf("audit:%019d:%016d:%s", event.Timestamp.UnixNano(), seq, event.ID)

	if l.ttl > 0 {
		return l.store.PutWithTTL(ctx, key, data, l.ttl)
	}
	return l.store.Put(ctx, key, data)
}

// LogNodeRegister logs a node registration event.
func (l *Logger) LogNodeRegister(ctx context.Context, nodeID, address string) error {
	return l.Log(ctx, EventNodeRegister, nodeID, map[string]interface{}{
		"node_id": nodeID,
		"address": address,
	})
}

// LogNodeRevoke logs a node certificate revocation event.
func (l *Logger) LogNodeRevoke(ctx context.Context, revokedBy, nodeID, reason string) error {
	return l.Log(ctx, EventNodeRevoke, revokedBy, map[string]interface{}{
		"node_id": nodeID,
		"reason":  reason,
	})
}

// LogJobSubmit logs a job submission event.
func (l *Logger) LogJobSubmit(ctx context.Context, actor, jobID, command string) error {
	return l.Log(ctx, EventJobSubmit, actor, map[string]interface{}{
		"job_id":  jobID,
		"command": command,
	})
}

// LogJobStateTransition logs a job state change.
//
// Feature 35: if ctx does not already carry a Principal, stamp
// ServiceCoordinator — state transitions are triggered from many
// internal paths (dispatch loop, workflow runner, retry loop,
// ReportResult RPC) and the "coordinator itself" principal is the
// right default attribution. A caller who wants a more specific
// service principal (e.g. `ServiceRetryLoop`) stamps it into ctx
// before calling; this function preserves that stamp.
func (l *Logger) LogJobStateTransition(ctx context.Context, jobID, fromState, toState string) error {
	ctx = stampServiceIfMissing(ctx, principal.ServiceCoordinator)
	return l.Log(ctx, EventJobStateTransition, "system", map[string]interface{}{
		"job_id":     jobID,
		"from_state": fromState,
		"to_state":   toState,
	})
}

// stampServiceIfMissing returns ctx unchanged if it already
// carries a non-anonymous Principal, else returns a child context
// carrying `fallback`. Used by the LogXxx helpers to ensure
// coordinator-internal audit events always have a typed Principal
// attribution without disrupting callers that explicitly stamp
// their own.
func stampServiceIfMissing(ctx context.Context, fallback *principal.Principal) context.Context {
	if p := principal.FromContext(ctx); p != nil && p.Kind != principal.KindAnonymous {
		return ctx
	}
	return principal.NewContext(ctx, fallback)
}

// LogAuthFailure logs an authentication failure.
func (l *Logger) LogAuthFailure(ctx context.Context, reason, remoteAddr string) error {
	return l.Log(ctx, EventAuthFailure, "unknown", map[string]interface{}{
		"reason":      reason,
		"remote_addr": remoteAddr,
	})
}

// LogRateLimitHit logs a rate limit violation.
func (l *Logger) LogRateLimitHit(ctx context.Context, nodeID string, limit float64) error {
	return l.Log(ctx, EventRateLimitHit, nodeID, map[string]interface{}{
		"limit_rps": limit,
	})
}

// LogCoordinatorStart logs coordinator startup.
func (l *Logger) LogCoordinatorStart(ctx context.Context, version string) error {
	ctx = stampServiceIfMissing(ctx, principal.ServiceCoordinator)
	return l.Log(ctx, EventCoordinatorStart, "system", map[string]interface{}{
		"version": version,
	})
}

// LogCoordinatorStop logs coordinator shutdown.
func (l *Logger) LogCoordinatorStop(ctx context.Context, reason string) error {
	ctx = stampServiceIfMissing(ctx, principal.ServiceCoordinator)
	return l.Log(ctx, EventCoordinatorStop, "system", map[string]interface{}{
		"reason": reason,
	})
}

// LogSecurityViolation logs a security event such as a seccomp violation or
// OOM kill that is attributed to a specific job and node.
func (l *Logger) LogSecurityViolation(ctx context.Context, nodeID, jobID, violation string) error {
	return l.Log(ctx, EventSecurityViolation, nodeID, map[string]interface{}{
		"job_id":    jobID,
		"violation": violation,
	})
}

// LogServiceEvent records a feature-17 inference-service readiness
// transition. Edge-triggered: one audit row per ready ↔ unhealthy
// flip, not one per probe tick. The event type is either
// "service.ready" or "service.unhealthy" so queries can filter
// on transition direction without parsing details.
func (l *Logger) LogServiceEvent(
	ctx context.Context,
	nodeID, jobID string,
	ready bool,
	port uint32,
	healthPath string,
	consecutiveFailures uint32,
) error {
	eventType := "service.ready"
	if !ready {
		eventType = "service.unhealthy"
	}
	return l.Log(ctx, eventType, "node:"+nodeID, map[string]interface{}{
		"job_id":               jobID,
		"port":                 port,
		"health_path":          healthPath,
		"consecutive_failures": consecutiveFailures,
	})
}

// Query retrieves audit events matching the given criteria.
type Query struct {
	StartTime time.Time // Inclusive
	EndTime   time.Time // Exclusive
	Type      string    // Event type filter (empty = all types)
	Limit     int       // Max events to return (0 = no limit)
}

// QueryEvents retrieves audit events matching the query.
// Returns events in reverse chronological order (newest first).
func (l *Logger) QueryEvents(ctx context.Context, q Query) ([]Event, error) {
	// For now, we'll do a simple prefix scan and filter in memory.
	// A production implementation would use BadgerDB's iterator with
	// time-based key prefixes for efficient range queries.
	
	prefix := "audit:"
	values, err := l.store.Scan(ctx, prefix, q.Limit)
	if err != nil {
		return nil, fmt.Errorf("scan audit events: %w", err)
	}

	events := make([]Event, 0, len(values))
	for _, data := range values {
		var event Event
		if err := json.Unmarshal(data, &event); err != nil {
			continue // Skip malformed events
		}

		// Apply filters
		if !q.StartTime.IsZero() && event.Timestamp.Before(q.StartTime) {
			continue
		}
		if !q.EndTime.IsZero() && !event.Timestamp.Before(q.EndTime) {
			continue
		}
		if q.Type != "" && event.Type != q.Type {
			continue
		}

		events = append(events, event)
	}

	// Reverse to get newest first
	for i, j := 0, len(events)-1; i < j; i, j = i+1, j-1 {
		events[i], events[j] = events[j], events[i]
	}

	// Apply limit after filtering
	if q.Limit > 0 && len(events) > q.Limit {
		events = events[:q.Limit]
	}

	return events, nil
}
