> **Audience:** engineers + operators
> **Scope:** JWT, rate limiting, REST surface, Principal model, resource ownership, authorization policy, groups + shares.
> **Depth:** reference

# Security — authentication and authorization

Backend identity and policy: JWT lifecycle, per-subject and per-node rate
limits, the REST trust boundary, and the feature-35-to-38 identity stack
(Principal → Ownership → Authorization → Groups). For operator-facing auth
layers (browser mTLS, token ↔ cert-CN binding, WebAuthn), see
[operator-auth.md](operator-auth.md).

## 1. JWT

HS256 with 15-minute expiry (normal) or 10-year expiry (root, rotated on
every coordinator restart). JTI-based revocation via
`DELETE /admin/tokens/{jti}` with sub-second latency. Full reference,
including token-issuance examples and revocation flow, is in the
operator-oriented guide:
[operators/jwt.md](../operators/jwt.md).

## 2. Rate limiting

### Per-node heartbeat limiter

Each node has an independent token-bucket rate limiter in the coordinator.

| Property | Value |
|---|---|
| Default rate | 10 heartbeat messages/s per node, burst 10 |
| Algorithm | Token bucket (allows short bursts up to the rate limit) |
| Configuration | None: fixed at 10/s |
| gRPC status on limit hit | `ResourceExhausted` |
| Audit event | `rate_limit_hit` |

Applied to the heartbeat stream, checked per heartbeat message.

### Analytics API rate limiting

The `/api/analytics/*` endpoints have a per-subject limiter because their
queries (`PERCENTILE_CONT`, `ORDER BY` on `job_summary`) are expensive as
data grows.

| Property | Value |
|---|---|
| Rate | 5 queries/sec per JWT subject |
| Burst | 60 |
| Sustained cap | ~300 queries/min per subject |
| HTTP status on limit hit | `429 Too Many Requests` |
| Body | `{"error":"analytics query rate limit exceeded"}` |
| Keyed on | JWT `sub` claim |

Sizing: for an admin the dashboard loads 7 panels in parallel (5 for other
roles) and polls every 2 s (dev) / 5 s (prod), ~3.5 rps steady per admin
viewer. Burst 60 absorbs rapid navigation; sustained 5 rps keeps polling
headroom while staying well under what a DoS attack would need.
Rate-limited requests are rejected BEFORE audit so abusive traffic doesn't flood the audit log. See
`crates/helion-api/src/analytics_handlers.rs`.

### Registry API rate limiting

`/api/datasets` and `/api/models` share the same per-subject shape.
Writes are cheap store puts, but an authenticated user could flood the
audit log or chew through disk.

| Property | Value |
|---|---|
| Rate | 2 req/s per JWT subject |
| Burst | 30 |
| HTTP status on limit hit | 429 |

Every mutation lands in the audit log with the subject as actor, the
dataset/model (name, version), and the URI for register events.

**Registry authorization model (current):** any authenticated user can
register, read, or delete any entry. No per-entry owner check — flat by
design; tightening to admin-only or owner-only delete is a deliberate
future step (tracked in feature 10 umbrella).

### Input validation (registry)

Rejected before any disk write:

- `name`, `version` — k8s-shaped (`[a-z0-9._-]`, bounded length).
- `uri` — scheme allowlist (`file://`, `s3://`). `http(s)://` rejected so
  a caller can't wire the registry into an SSRF chain on downstream
  consumers.
- `metrics` — `NaN` / `+Inf` / `-Inf` rejected. JSON can smuggle these
  via `1e400` which parses as `+Inf`.
- `tags` — k8s label bounds (32 entries, 63-char keys, 253-char values,
  printable-ASCII, no NUL).
- `source_dataset` — partial pointers (name without version or vice
  versa) rejected. A lineage pointer is either complete or absent.

URI existence is NOT checked at register time: the registry is
metadata-only, and coupling the two would require artifact-store
credentials on the coordinator. Deletion of a dataset also does not
cascade to models that reference it — lineage becomes soft.

## 3. REST API surface

### Authentication middleware

All endpoints except `/healthz` and `/readyz` require a valid JWT:

```
Authorization: Bearer <token>
```

On missing or invalid token: `401 Unauthorized`.

### Security endpoints

| Endpoint | Auth | Description |
|---|---|---|
| `POST /admin/nodes/{id}/revoke` | Required | Revoke a node certificate |
| `GET /audit` | Required, role `admin` | Query audit log |
| `GET /audit/verify` | Required, role `admin` | Verify the daily audit roots |
| `GET /api/analytics/events` | Required, role `admin` | Raw analytics events |
| `GET /api/analytics/auth-events` | Required, role `admin` | Logins, token mints, auth failures, rate-limits |
| `GET /api/analytics/submission-history` | Required, role `admin` | Per-operator submission history |
| `GET /ws/events` | Role `admin`, token in the first frame | Live event stream; a non-admin gets `auth_error`, then close code 4003 |
| `GET /healthz` | None | Liveness probe |
| `GET /readyz` | None | Readiness probe — 200 once the store answers and a node is registered |
| `GET /metrics` | Required | JSON cluster-metrics snapshot |
| `GET /metrics/prometheus` | None by default (opt-in token) | Prometheus text-exposition scrape endpoint — see below |

The audit log and the event stream cover every user's activity, so user, job
and node tokens are refused on both (403 `admin_required` on `/audit`). The
three `/api/analytics` routes above hold every user's events, sign-ins and
submissions, so user, job and node tokens are refused there too (403
`admin_required`); the totals routes stay open to any valid token.

### `GET /metrics/prometheus` auth decision (#147)

Reviewed 2026-07-20. `/metrics/prometheus` (Rust `helion-api::cluster_handlers`) serves the same lower-sensitivity data as
`GET /metrics` (job/node counts, health) but ships unauthenticated by
default, matching most Prometheus exporters — scrape configs don't manage a
JWT lifecycle.

**Decision:** acceptable as an unauthenticated default under the assumed
network topology — the scrape endpoint is never exposed to the public
internet; it's reachable only from the coordinator's own network
(loopback, a private subnet, or a Prometheus instance inside the same
cluster/VPC). This is a personal-project deployment with no current
multi-tenant or internet-facing posture, so a network-topology trust
boundary is treated as sufficient rather than requiring app-layer auth.

**Guard added, opt-in:** the Rust route (`ClusterApiState::prometheus_scrape_token`)
supports an optional shared-secret header, `X-Prometheus-Scrape-Token`, set
via `HELION_PROMETHEUS_SCRAPE_TOKEN` on the coordinator. When set, scrape
requests must send the matching header or get `401`. Left unset by
default so existing deployments and the assumed topology above are
unaffected. If the network-topology assumption ever stops holding (e.g.
this exporter becomes reachable from an untrusted network), set this env
var rather than relying on topology alone.

The per-coordinator mTLS identity review (#172), the cluster enrollment credential storage review (#174) and the cluster enrollment review (#176) are in [federation.md](federation.md).

## 4. Principal model (feature 35)

Every authenticated request, every gRPC call from a registered node, and
every coordinator-internal loop carries a typed `helion_authz::Principal`. The Principal is the single identity primitive that
features 36–38 evaluate against.

### Kinds

| Kind | ID format | How it gets stamped |
|---|---|---|
| `user` | `user:<jwt_subject>` | The REST auth extractors, after JWT validation for a non-node, non-job role. |
| `operator` | `operator:<cert_cn>` | The REST auth extractors, for a request with a verified client certificate (feature 27). Wins over JWT resolution — cert is strictly stronger. |
| `node` | `node:<node_id>` | gRPC handlers after the node ID is known (`Register`, `Heartbeat` on first message, `ReportResult`, `ReportServiceEvent`). mTLS handshake verified the cert. |
| `service` | `service:<name>` | Coordinator-internal loops (`dispatcher`, `workflow_runner`, `retry_loop`, `log_ingester`, `retention`, `log_reconciler`, `coordinator`). Audit helpers default-stamp `service:coordinator`. |
| `job` | `job:<jwt_subject>` | JWT with `role=job` — workflow-scoped tokens, minted on request via `POST /admin/tokens`. The example `submit.py` scripts mint `role=admin`, not this. |
| `anonymous` | `anonymous` | No REST request gets it: each needs a valid token. Feature 37 denies non-trivial actions on anonymous. |

### Safety properties

- **IDs are prefix-qualified.** A node registered as `alice` produces
  `node:alice`; a user with the same JWT subject produces `user:alice`.
  Collisions across kinds are impossible.
- **Cert wins over JWT.** When `HELION_REST_CLIENT_CERT_REQUIRED` is
  active and a verified client cert is present, the principal is the
  operator, not a user principal derived
  from the accompanying JWT. Cert CN stays primary.
- **Node never admin.** `Principal::is_admin()` returns `false` for
  `PrincipalKind::Node` regardless of `Role` — guard against a compromised node
  forging a node-JWT with `role=admin`. Same for the `Service` and
  `Anonymous` kinds.
- **Audit events carry both forms.** `actor` stays the legacy bare
  string for back-compat; `principal` + `principal_kind`
  carry the typed identity.

### What feature 35 does NOT do

- **Not authorization.** The Principal names *who* is acting; feature
  37's policy engine decides *what* they may do.
- **Not re-verification of auth material.** Feature 35 reads what the
  auth surface already trusts. A compromised JWT still produces a
  well-formed Principal — blast radius is identical to "the attacker
  has the JWT".
- **No persistence.** Principals are derived from request-scoped auth
  material. Feature 38 adds a lookup to enrich `Principal.Groups`.

See [`principal.rs`](../../crates/helion-authz/src/principal.rs)
for the types and
[feature 35 — Principal Model](https://github.com/users/DyeAllPies/projects/4 "Helion project board")
for the slice reconciliation.

## 5. Resource ownership (feature 36)

Every persisted stateful type carries a single authoritative owner field
— `owner_principal`, formatted as the feature-35 principal ID that
created it (`user:alice`, `operator:alice@ops`, `service:workflow_runner`,
or the `legacy:` sentinel for pre-feature-36 records).

### Types with an owner

| Type | Stamped by |
|---|---|
| `JobRecord` | `submit_job` stamps the caller's principal ID at create. The jobs a workflow materialises get the workflow's owner. One stored by an earlier Rust build has no owner, so only an admin, or a `role=job` token of that workflow (read and list), can reach it. |
| `Workflow` | Submit stamps the caller's principal ID. |
| `Dataset` / `Model` | `register_dataset` / `register_model`. |
| `ServiceEndpoint` | `report_service_event` copies the owning job's `owner_principal` into the registry entry. |

### Safety properties

- **Immutable after creation.** Every state transition, retry, and
  cancel path preserves `owner_principal`. `service:retry_loop` re-driving
  a failed user job does NOT transfer ownership to the retry loop —
  the loop is the actor in audit, but the owner stays the original
  submitter.
- **Legacy fail-closed.** A registry record from before feature 36 is
  backfilled on read: `created_by=<sub>` → `user:<sub>`, else
  `LEGACY_OWNER_ID` (`legacy:`). A job or workflow record with no owner is
  refused to every non-admin user and operator; `legacy:`-owned resources are
  admin-only.
- **Audit distinguishes actor from owner.** Create-path events
  (`job_submit`, `workflow_dry_run`, `dataset.registered`,
  `model.registered`) include `resource_owner` alongside `actor`.
- **Back-compat alias.** `created_by` stays on registry records.

### What feature 36 does NOT do

- **Not authorization.** Provides the field feature 37 compares against
  the Principal.
- **No ownership transfer.** A `/chown`-style endpoint is deferred
  (tracked in [GitHub issue #32](https://github.com/DyeAllPies/Helion-v2/issues/32));
  feature 38's shares cover real delegation without breaking
  immutability.
- **No multi-owner.** Revisit if a team-scoped use case appears.

Spec: [feature 36 — Resource Ownership](https://github.com/users/DyeAllPies/projects/4 "Helion project board").

## 6. Authorization policy (feature 37)

Every authz decision funnels through one function:
`helion_authz::allow(principal, action, resource)`. The evaluator is pure,
table-driven, and fails closed on every unexpected input. Handlers that
mutate or read a resource load it from the store, construct a
`Resource`, and call `allow` before serving. Denials produce a
403 with a stable machine-readable `code` and emit `authz_deny`.

### Actions

| Action | Endpoint examples |
|---|---|
| `read` | `GET /jobs/{id}`, `/workflows/{id}`, `/api/datasets/.../{name}/{version}` |
| `list` | `GET /jobs`, `/workflows`, `/api/datasets`, `/api/models`, `/api/services` |
| `write` | `POST /jobs`, `/workflows`, `/api/datasets`, `/api/models`, `/api/datasets/upload-url`, `/api/datasets/multipart-init` |
| `cancel` | `POST /jobs/{id}/cancel`, `DELETE /workflows/{id}` |
| `delete` | `DELETE /api/datasets/...`, `DELETE /api/models/...` |
| `reveal` | `POST /admin/jobs/{id}/reveal-secret` |
| `admin` | `POST /admin/nodes/{id}/revoke`, `/admin/tokens`, `/admin/operator-certs` |

### Rule precedence

1. `Kind=user` or `Kind=operator` with `Role=admin` → allow every action
   (break-glass).
2. `Kind=node` → deny on every REST action. A compromised node's
   mTLS-derived JWT cannot stand up fake jobs or read user-owned
   workflows via REST. Nodes still act on the internal gRPC surface.
3. `Kind=service` → narrow per-service allow-list in
   `crates/helion-authz/src/rules.rs`. `service:retry_loop` can cancel jobs it's
   retrying; `service:dispatcher` can read/cancel jobs it's dispatching.
   A new service needing an action goes through code review.
4. `Kind=job` → workflow-scoped tokens may only read and list jobs belonging to
   the same workflow (the token's subject IS the workflow ID). No
   write/cancel/delete.
5. `Kind=user` or `Kind=operator` (non-admin) → allow iff
   `p.id() == res.owner_principal` (owner check),
   or a share grants the action.
6. `Kind=anonymous` → deny everywhere.

Before rules 2 to 5: resources of `Kind=system` require admin, and resources
with `owner_principal == "legacy:"` are admin-only.

### Denial codes

403 body:

```json
{"error": "forbidden", "code": "not_owner"}
```

Codes: `anonymous_denied`, `not_owner`, `legacy_owner_admin_only`,
`node_not_allowed`, `service_not_allowed`, `job_scope_mismatch`,
`admin_required`.

### Audit emission

Every deny emits `authz_deny` with the deny code, attempted action,
resource kind + id + owner, requesting principal, and request path. A
sudden drop in `authz_deny` volume after a deploy is an alert signal —
the policy engine may have silently widened. Distinct from
`auth_failure` (401 — bad/missing JWT).

### List-endpoint filtering

`list` endpoints (jobs, workflows, datasets, models, services) fetch
the full matching set and filter per-row through
`allow` with `Action::Read` before paginating. A non-admin caller sees
only their own resources; admin sees everything. Per-row denials do
NOT audit — the filter is expected behaviour, not a security event.

A scope-push-down (store-level owner filter) is deferred until
deployments hit the filter-in-memory cliff (>10k active resources).
Tracked in [GitHub issue #33](https://github.com/DyeAllPies/Helion-v2/issues/33).

### Dataset upload links

`POST /api/datasets/upload-url` and `/multipart-init` require `write` on
a dataset the caller would own, the rule `POST /api/datasets` applies.
Job and node tokens get a 403 and an `authz_deny` row. The proxy and
`multipart-part`, `-complete` and `-abort` routes are gated by the token
those two issue. A token presented with a verified operator client
certificate is that operator, whatever its role, so it gets a link.

Spec: [feature 37 — Authorization Policy](https://github.com/users/DyeAllPies/projects/4 "Helion project board").

## 7. Groups and resource shares (feature 38)

Feature 37 gives admin-or-owner. Feature 38 adds two orthogonal
delegation primitives that widen access without concentrating blast
radius on the admin role:

  1. **Groups** — named, flat collections of Principal IDs. A group
     `ml-team` with members `user:alice`, `user:bob`,
     `operator:carol@ops` is a single identifier.
  2. **Shares** — per-resource grants naming a grantee (direct principal
     OR `group:<name>` reference) and an enumerated Action set.

### Safety properties

- **Non-transitive.** A grantee with `Action::Read` cannot re-share.
  Share-mutation endpoints require owner OR `Action::Admin`.
- **Typed namespace.** `user:`, `operator:`, `group:`, etc. are
  prefix-qualified; a principal ID cannot collide with a group name.
- **Flat groups.** v1 does NOT support groups-of-groups — recursion
  risk without a concrete use case.
- **Action-scoped.** `[read]` does NOT grant cancel / delete / reveal.
  Rule 6b checks that the share's actions contain the action before
  allowing.
- **Legacy-sentinel still wins.** Resources with owner `legacy:` stay
  admin-only regardless of shares — legacy fail-closed runs BEFORE
  rule 6b.
- **Admin cannot share `Action::Admin`.** `validate_share` rejects any
  share whose Actions include `Action::Admin`. Admin is a kind-level
  role, not a per-resource capability.
- **Per-resource cap.** `MAX_SHARES_PER_RESOURCE = 32`; beyond that
  returns 400 with a hint to use a group grantee.
- **Name validation.** Group names `[a-zA-Z0-9._-]{1,64}` and must
  not start with `.` (defence against path-traversal key shapes).
- **Admin-only management.** Group create/delete/member-edit require
  `Action::Admin`. Share-mutation requires owner-or-admin.

### Management API

```
POST   /admin/groups                          {name}
GET    /admin/groups                          -> [Group...]
GET    /admin/groups/{name}                   -> Group
DELETE /admin/groups/{name}
POST   /admin/groups/{name}/members           {principal_id}
DELETE /admin/groups/{name}/members/{id...}

POST   /admin/resources/{kind}/share?id=<id>
       body: {grantee, actions}
GET    /admin/resources/{kind}/shares?id=<id>
DELETE /admin/resources/{kind}/share?id=<id>&grantee=<id>
```

Resource kinds: `job`, `workflow`, `dataset`, `model`. Registry
resource ids ride in `id` as `name/version`.

Share mutations are idempotent:

- POST same `(grantee, actions)` twice → single record.
- POST same grantee with different actions → actions replaced
  (last-writer-wins).
- DELETE an absent grantee → 204.

### Audit events

`group_created`, `group_deleted`, `group_member_added`,
`group_member_removed`, `resource_shared`,
`resource_share_revoked`. Share-escalation attempts emit
`authz_deny` with rich context.

### Principal resolution

The auth extractors populate the principal's groups at every authenticated
request via `groups_for` — O(1) via reverse-index prefix scan.
Store failures log at Warn and leave `Groups` nil (inert `group:`
shares until the store recovers). Deployments without a groups store
skip the lookup; direct principal shares still work.

Spec: [feature 38 — Groups And Shares](https://github.com/users/DyeAllPies/projects/4 "Helion project board").
