// src/app/core/services/api.service.ts
//
// Thin wrapper around Angular HttpClient.
// All requests go to environment.coordinatorUrl.
// In production Nginx proxies /api and /ws on the same origin, so coordinatorUrl is ''.

import { Injectable } from '@angular/core';
import { HttpClient, HttpParams, HttpEvent } from '@angular/common/http';
import { Observable } from 'rxjs';
import { map } from 'rxjs/operators';
import { environment } from '../../../environments/environment';
import {
  Job, JobsPage, JobLogsResponse, Node, ClusterMetrics, AuditPage, SubmitJobRequest,
  Workflow, WorkflowsPage, SubmitWorkflowRequest,
  AnalyticsThroughputResponse, AnalyticsNodeReliabilityRow, AnalyticsRetryRow,
  AnalyticsQueueWaitResponse, AnalyticsWorkflowOutcomesResponse,
  SubmissionHistoryResponse, AuthEventsResponse,
  FederationAggregateResponse, FederationClustersResponse,
  FederationThroughputResponse, FederationQueueWaitResponse,
  FederationNodeReliabilityResponse, FederationRetryEffectivenessResponse,
  FederationWorkflowOutcomesResponse,
  Dataset, DatasetListResponse, DatasetRegisterRequest,
  DatasetUploadURLRequest, DatasetUploadURLResponse,
  DatasetMultipartInitRequest, DatasetMultipartInitResponse,
  DatasetMultipartCompleteRequest, DatasetMultipartAbortRequest,
  MLModel, ModelListResponse, ModelRegisterRequest,
  ServiceEndpoint, ServiceListResponse,
  WorkflowLineage,
  RevealSecretRequest, RevealSecretResponse,
  IssueOperatorCertRequest, IssueOperatorCertResponse,
  RevokeOperatorCertRequest, RevokeOperatorCertResponse,
  RevocationListResponse,
  IssueTokenRequest, IssueTokenResponse,
  WebAuthnRegisterBeginRequest, WebAuthnRegisterBeginResponse,
  WebAuthnLoginBeginResponse, WebAuthnLoginFinishResponse,
  WebAuthnCredentialsListResponse, WebAuthnRevokeRequest,
  SecretPolicyCreateRequest, SecretPolicyRule, SecretPolicyListResponse,
  BackendListResponse,
} from '../../shared/models';

// Raw API response shapes (may differ from dashboard models)
interface ApiNodeInfo {
  id: string;
  health: string;        // "healthy" | "unhealthy"
  last_seen: string;
  running_jobs: number;
  address: string;
  registered_at?: string;
  cpu_percent?: number;
  mem_percent?: number;
  cpu_millicores?: number;
  total_mem_bytes?: number;
  max_slots?: number;
}
interface ApiNodeListResponse {
  nodes: ApiNodeInfo[];
  total: number;
}

@Injectable({ providedIn: 'root' })
export class ApiService {

  private readonly base = environment.coordinatorUrl;

  constructor(private http: HttpClient) {}

  // ── Nodes ─────────────────────────────���──────────────────────────────────────

  getNodes(): Observable<Node[]> {
    return this.http.get<ApiNodeListResponse>(`${this.base}/nodes`).pipe(
      map(resp => resp.nodes.map(n => ({
        node_id:         n.id,
        address:         n.address,
        healthy:         n.health === 'healthy',
        last_seen:       n.last_seen,
        running_jobs:    n.running_jobs,
        cpu_percent:     n.cpu_percent ?? 0,
        mem_percent:     n.mem_percent ?? 0,
        registered_at:   n.registered_at ?? n.last_seen,
        cpu_millicores:  n.cpu_millicores,
        total_mem_bytes: n.total_mem_bytes,
        max_slots:       n.max_slots,
      })))
    );
  }

  // ── Jobs ─────────────────────────────────────────────────────────────────────

  getJobs(page = 0, size = 25, status?: string): Observable<JobsPage> {
    let params = new HttpParams()
      .set('page', page + 1)   // API is 1-indexed
      .set('size', size);
    if (status) params = params.set('status', status);
    return this.http.get<JobsPage>(`${this.base}/jobs`, { params });
  }

  getJob(id: string): Observable<Job> {
    return this.http.get<Job>(`${this.base}/jobs/${id}`);
  }

  submitJob(req: SubmitJobRequest): Observable<Job> {
    return this.http.post<Job>(`${this.base}/jobs`, req);
  }

  // Registered compute backend names only; connection details are never
  // served or edited here.
  getBackends(): Observable<string[]> {
    return this.http.get<BackendListResponse>(`${this.base}/backends`).pipe(
      map(r => r.backends ?? [])
    );
  }

  getJobLogs(id: string, tail?: number): Observable<JobLogsResponse> {
    let params = new HttpParams();
    if (tail) params = params.set('tail', tail);
    return this.http.get<JobLogsResponse>(`${this.base}/jobs/${id}/logs`, { params });
  }

  /**
   * Feature 26 — POST /admin/jobs/{id}/reveal-secret.
   *
   * Admin-only endpoint. Reads the plaintext value of an env var
   * that was declared secret at submit. Every success AND every
   * reject is recorded in the audit log with actor + reason; the
   * server refuses empty/whitespace reasons with 400 and throttles
   * repeated calls with 429.
   *
   * Callers must:
   *   - be an admin (node-role tokens get 403),
   *   - provide a non-empty `reason` (shown on-screen + logged).
   */
  revealSecret(jobId: string, req: RevealSecretRequest): Observable<RevealSecretResponse> {
    return this.http.post<RevealSecretResponse>(
      `${this.base}/admin/jobs/${encodeURIComponent(jobId)}/reveal-secret`, req);
  }

  // ── Feature 27 / 31 / 32 — operator-cert lifecycle ────────────────────────

  /**
   * POST /admin/operator-certs — mint a new operator client
   * cert + PKCS#12 bundle. Admin-only, rate-limited, audited.
   * Response is returned ONCE; the server does not persist
   * the private key. The caller (feature 32 UI) surfaces the
   * download and on-screen password exactly once.
   */
  issueOperatorCert(req: IssueOperatorCertRequest): Observable<IssueOperatorCertResponse> {
    return this.http.post<IssueOperatorCertResponse>(
      `${this.base}/admin/operator-certs`, req);
  }

  /**
   * POST /admin/operator-certs/{serial}/revoke — invalidate a
   * previously-issued operator cert (feature 31). Idempotent:
   * re-posting the same serial returns 200 with the original
   * record and `idempotent: true` in the body.
   */
  revokeOperatorCert(serialHex: string, req: RevokeOperatorCertRequest): Observable<RevokeOperatorCertResponse> {
    return this.http.post<RevokeOperatorCertResponse>(
      `${this.base}/admin/operator-certs/${encodeURIComponent(serialHex)}/revoke`, req);
  }

  /**
   * GET /admin/operator-certs/revocations — list every
   * revoked cert. Feature 31 admin surface; the dashboard
   * (feature 32) renders this in a table alongside the issue
   * form.
   */
  listRevocations(): Observable<RevocationListResponse> {
    return this.http.get<RevocationListResponse>(
      `${this.base}/admin/operator-certs/revocations`);
  }

  // ── Issue #48 — key-level secret ACL policy rules ───────────────────────────

  /**
   * GET /admin/secret-policies — list every group->key ACL rule
   * governing the "set" (job/workflow submit) and "reveal"
   * actions on secret env vars.
   */
  listSecretPolicies(): Observable<SecretPolicyListResponse> {
    return this.http.get<SecretPolicyListResponse>(`${this.base}/admin/secret-policies`);
  }

  /**
   * POST /admin/secret-policies — add a new rule restricting
   * `action` on keys matching `key_pattern` to members of
   * `group`. Audited server-side (EventSecretPolicyCreated).
   */
  createSecretPolicy(req: SecretPolicyCreateRequest): Observable<SecretPolicyRule> {
    return this.http.post<SecretPolicyRule>(`${this.base}/admin/secret-policies`, req);
  }

  /**
   * DELETE /admin/secret-policies/{id} — remove a rule.
   * Audited server-side (EventSecretPolicyDeleted).
   */
  deleteSecretPolicy(id: string): Observable<void> {
    return this.http.delete<void>(`${this.base}/admin/secret-policies/${encodeURIComponent(id)}`);
  }

  // ── Feature 33 — token issuance with optional cert-CN binding ──────────────

  /**
   * POST /admin/tokens — mint a JWT for an operator.
   *
   * When `bind_to_cert_cn` is set the server stamps a
   * `required_cn` claim and enforces it on every
   * subsequent request: a bound token is useless outside
   * the operator's browser even if stolen. Leaving the
   * field empty reproduces legacy bearer-only semantics.
   *
   * Admin-only; rate-limited per admin subject.
   */
  issueToken(req: IssueTokenRequest): Observable<IssueTokenResponse> {
    return this.http.post<IssueTokenResponse>(`${this.base}/admin/tokens`, req);
  }

  // ── Feature 34 — WebAuthn / FIDO2 lifecycle ───────────────────────────────

  /**
   * POST /admin/webauthn/register-begin — return the
   * navigator.credentials.create options for registering a
   * new authenticator. Server returns the raw
   * PublicKeyCredentialCreationOptions shape under
   * `publicKey`; the caller is responsible for
   * base64url→ArrayBuffer conversion before invoking the
   * browser API.
   */
  webauthnRegisterBegin(req: WebAuthnRegisterBeginRequest = {}): Observable<WebAuthnRegisterBeginResponse> {
    return this.http.post<WebAuthnRegisterBeginResponse>(
      `${this.base}/admin/webauthn/register-begin`, req);
  }

  /**
   * POST /admin/webauthn/register-finish — send the
   * attestation response from navigator.credentials.create
   * back for verification. Server stores the credential and
   * returns `{ credential_id, label }`.
   */
  webauthnRegisterFinish(body: any): Observable<{ credential_id: string; label?: string }> {
    return this.http.post<{ credential_id: string; label?: string }>(
      `${this.base}/admin/webauthn/register-finish`, body);
  }

  /**
   * POST /admin/webauthn/login-begin — return the
   * navigator.credentials.get options for authenticating
   * with an already-registered credential.
   */
  webauthnLoginBegin(): Observable<WebAuthnLoginBeginResponse> {
    return this.http.post<WebAuthnLoginBeginResponse>(
      `${this.base}/admin/webauthn/login-begin`, {});
  }

  /**
   * POST /admin/webauthn/login-finish — send the assertion
   * from navigator.credentials.get back for verification.
   * On success the server returns a short-lived
   * (15-minute) JWT whose `auth_method` claim is
   * `"webauthn"` — the kind of token that satisfies the
   * `HELION_AUTH_WEBAUTHN_REQUIRED=on` enforcement tier on
   * admin endpoints.
   */
  webauthnLoginFinish(body: any): Observable<WebAuthnLoginFinishResponse> {
    return this.http.post<WebAuthnLoginFinishResponse>(
      `${this.base}/admin/webauthn/login-finish`, body);
  }

  /**
   * GET /admin/webauthn/credentials — admin list of every
   * registered credential across operators.
   */
  listWebAuthnCredentials(): Observable<WebAuthnCredentialsListResponse> {
    return this.http.get<WebAuthnCredentialsListResponse>(
      `${this.base}/admin/webauthn/credentials`);
  }

  /**
   * DELETE /admin/webauthn/credentials/{id} — revoke a
   * registered credential. Idempotent: re-revoking returns
   * 404 if it was already gone. The reason is stored on the
   * audit event.
   */
  revokeWebAuthnCredential(credentialID: string, req: WebAuthnRevokeRequest): Observable<void> {
    return this.http.request<void>('DELETE',
      `${this.base}/admin/webauthn/credentials/${encodeURIComponent(credentialID)}`,
      { body: req });
  }

  // ── Metrics ──────────────────────────────────────────────────────────────────

  getMetrics(): Observable<ClusterMetrics> {
    return this.http.get<any>(`${this.base}/metrics`).pipe(
      map(m => mapMetrics(m))
    );
  }

  // ── Workflows ───────────────────────────────────────────────────────────────

  getWorkflows(page = 0, size = 20, hasRegisteredModel = false): Observable<WorkflowsPage> {
    let params = new HttpParams()
      .set('page', page + 1)
      .set('size', size);
    if (hasRegisteredModel) {
      params = params.set('has_registered_model', 'true');
    }
    return this.http.get<WorkflowsPage>(`${this.base}/workflows`, { params });
  }

  getWorkflow(id: string): Observable<Workflow> {
    return this.http.get<Workflow>(`${this.base}/workflows/${id}`);
  }

  submitWorkflow(req: SubmitWorkflowRequest): Observable<Workflow> {
    return this.http.post<Workflow>(`${this.base}/workflows`, req);
  }

  cancelWorkflow(id: string): Observable<Record<string, unknown>> {
    return this.http.delete<Record<string, unknown>>(`${this.base}/workflows/${id}`);
  }

  // Feature 18 → deferred/24: coordinator-side lineage join used by
  // the Pipelines DAG view. One round-trip per workflow; response
  // carries jobs + artifact edges + produced-model pointers.
  getWorkflowLineage(id: string): Observable<WorkflowLineage> {
    return this.http.get<WorkflowLineage>(
      `${this.base}/workflows/${encodeURIComponent(id)}/lineage`);
  }

  // ── Audit ────────────────────────────────────────────────────────────────────

  getAudit(page = 0, size = 50, type?: string): Observable<AuditPage> {
    let params = new HttpParams()
      .set('page', page + 1)   // API is 1-indexed
      .set('size', size);
    if (type) params = params.set('type', type);
    return this.http.get<AuditPage>(`${this.base}/audit`, { params });
  }

  // ── Analytics ───────────────────────────────────────────────────────────────

  getAnalyticsThroughput(
    from: string, to: string, bucket: 'hour' | 'minute' | 'second' = 'hour',
  ): Observable<AnalyticsThroughputResponse> {
    const params = new HttpParams().set('from', from).set('to', to).set('bucket', bucket);
    return this.http.get<AnalyticsThroughputResponse>(
      `${this.base}/api/analytics/throughput`, { params });
  }

  getAnalyticsNodeReliability(): Observable<{ data: AnalyticsNodeReliabilityRow[] }> {
    return this.http.get<{ data: AnalyticsNodeReliabilityRow[] }>(
      `${this.base}/api/analytics/node-reliability`);
  }

  getAnalyticsRetryEffectiveness(): Observable<{ data: AnalyticsRetryRow[] }> {
    return this.http.get<{ data: AnalyticsRetryRow[] }>(
      `${this.base}/api/analytics/retry-effectiveness`);
  }

  getAnalyticsQueueWait(
    from: string, to: string, bucket: 'hour' | 'minute' | 'second' = 'hour',
  ): Observable<AnalyticsQueueWaitResponse> {
    const params = new HttpParams().set('from', from).set('to', to).set('bucket', bucket);
    return this.http.get<AnalyticsQueueWaitResponse>(
      `${this.base}/api/analytics/queue-wait`, { params });
  }

  getAnalyticsWorkflowOutcomes(from: string, to: string): Observable<AnalyticsWorkflowOutcomesResponse> {
    const params = new HttpParams().set('from', from).set('to', to);
    return this.http.get<AnalyticsWorkflowOutcomesResponse>(
      `${this.base}/api/analytics/workflow-outcomes`, { params });
  }

  // ── Feature 28 — unified analytics sink ──────────────────────────────────

  /**
   * Submission history — every POST /jobs and POST /workflows (accepted,
   * rejected, AND dry-run) with enough metadata to answer "what did X
   * submit?" without exposing the submit body. Redacted: command/args/env
   * never land in analytics — follow the `resource_id` back to the audit
   * log for the plaintext.
   */
  getAnalyticsSubmissionHistory(
    from: string, to: string, opts: { kind?: 'job' | 'workflow'; actor?: string; accepted?: boolean; limit?: number } = {},
  ): Observable<SubmissionHistoryResponse> {
    let params = new HttpParams().set('from', from).set('to', to);
    if (opts.kind) params = params.set('kind', opts.kind);
    if (opts.actor) params = params.set('actor', opts.actor);
    if (opts.accepted !== undefined) params = params.set('accepted', String(opts.accepted));
    if (opts.limit) params = params.set('limit', String(opts.limit));
    return this.http.get<SubmissionHistoryResponse>(
      `${this.base}/api/analytics/submission-history`, { params });
  }

  /**
   * Auth events — logins, token mints, auth failures, rate-limit hits.
   * Feeds the dashboard's "who's logging in" and "when did failures
   * spike" panels without touching the audit log.
   */
  getAnalyticsAuthEvents(
    from: string, to: string, opts: { event_type?: string; limit?: number } = {},
  ): Observable<AuthEventsResponse> {
    let params = new HttpParams().set('from', from).set('to', to);
    if (opts.event_type) params = params.set('event_type', opts.event_type);
    if (opts.limit) params = params.set('limit', String(opts.limit));
    return this.http.get<AuthEventsResponse>(
      `${this.base}/api/analytics/auth-events`, { params });
  }

  // ── Federated analytics (#42/#43) ────────────────────────────────────────

  /** Enrolled clusters available for the Analytics tab's cluster toggles. */
  getFederationClusters(): Observable<FederationClustersResponse> {
    return this.http.get<FederationClustersResponse>(`${this.base}/api/analytics/federation-clusters`);
  }

  /**
   * Merged submission history across every currently-toggled-on cluster.
   * `clusters` is a client-side filter applied after the fact — the
   * backend aggregate always queries every enrolled cluster (dropping a
   * cluster from the merge is cheap and doesn't require a second round
   * trip when a toggle changes).
   */
  getFederationAggregate(limit = 100): Observable<FederationAggregateResponse> {
    const params = new HttpParams().set('limit', String(limit));
    return this.http.get<FederationAggregateResponse>(
      `${this.base}/api/analytics/federation-aggregate`, { params });
  }

  // ── Federated bucketed panels (#173/#177) ──────────────────────────────────

  getFederationThroughput(
    from: string, to: string, bucket: 'hour' | 'minute' | 'second' = 'hour',
  ): Observable<FederationThroughputResponse> {
    const params = new HttpParams().set('from', from).set('to', to).set('bucket', bucket);
    return this.http.get<FederationThroughputResponse>(
      `${this.base}/api/analytics/federation/throughput`, { params });
  }

  getFederationQueueWait(
    from: string, to: string, bucket: 'hour' | 'minute' | 'second' = 'hour',
  ): Observable<FederationQueueWaitResponse> {
    const params = new HttpParams().set('from', from).set('to', to).set('bucket', bucket);
    return this.http.get<FederationQueueWaitResponse>(
      `${this.base}/api/analytics/federation/queue-wait`, { params });
  }

  getFederationNodeReliability(): Observable<FederationNodeReliabilityResponse> {
    return this.http.get<FederationNodeReliabilityResponse>(
      `${this.base}/api/analytics/federation/node-reliability`);
  }

  getFederationRetryEffectiveness(): Observable<FederationRetryEffectivenessResponse> {
    return this.http.get<FederationRetryEffectivenessResponse>(
      `${this.base}/api/analytics/federation/retry-effectiveness`);
  }

  getFederationWorkflowOutcomes(from: string, to: string): Observable<FederationWorkflowOutcomesResponse> {
    const params = new HttpParams().set('from', from).set('to', to);
    return this.http.get<FederationWorkflowOutcomesResponse>(
      `${this.base}/api/analytics/federation/workflow-outcomes`, { params });
  }

  // ── ML registry: datasets ───────────────────────────────────────────────────

  getDatasets(page = 0, size = 25): Observable<DatasetListResponse> {
    const params = new HttpParams().set('page', page + 1).set('size', size);
    return this.http.get<DatasetListResponse>(`${this.base}/api/datasets`, { params });
  }

  getDataset(name: string, version: string): Observable<Dataset> {
    return this.http.get<Dataset>(
      `${this.base}/api/datasets/${encodeURIComponent(name)}/${encodeURIComponent(version)}`);
  }

  registerDataset(req: DatasetRegisterRequest): Observable<Dataset> {
    return this.http.post<Dataset>(`${this.base}/api/datasets`, req);
  }

  deleteDataset(name: string, version: string): Observable<void> {
    return this.http.delete<void>(
      `${this.base}/api/datasets/${encodeURIComponent(name)}/${encodeURIComponent(version)}`);
  }

  // ── ML registry: datasets — browser upload (issues #44/#45) ────────────────

  requestDatasetUploadURL(req: DatasetUploadURLRequest): Observable<DatasetUploadURLResponse> {
    return this.http.post<DatasetUploadURLResponse>(`${this.base}/api/datasets/upload-url`, req);
  }

  initDatasetMultipartUpload(req: DatasetMultipartInitRequest): Observable<DatasetMultipartInitResponse> {
    return this.http.post<DatasetMultipartInitResponse>(`${this.base}/api/datasets/multipart-init`, req);
  }

  completeDatasetMultipartUpload(req: DatasetMultipartCompleteRequest): Observable<{ uri: string }> {
    return this.http.post<{ uri: string }>(`${this.base}/api/datasets/multipart-complete`, req);
  }

  abortDatasetMultipartUpload(req: DatasetMultipartAbortRequest): Observable<{ status: string }> {
    return this.http.post<{ status: string }>(`${this.base}/api/datasets/multipart-abort`, req);
  }

  /**
   * putUploadBytes PUTs a slice of bytes to an upload URL handed out by
   * the endpoints above. `url` is either the coordinator's own proxy
   * path (already returned with the `/api/...` prefix baked in, unlike
   * this class's other methods) or an absolute third-party presigned
   * URL (S3) — passed straight to HttpClient either way, which resolves
   * relative URLs against the app origin and leaves absolute ones
   * alone. Progress events let the caller drive a progress bar; the
   * final `Response` event carries the body (proxy: `{uri}` or
   * `{part_number, etag}`) and headers (presigned S3 PUT: `ETag`
   * header, no body).
   */
  putUploadBytes(url: string, body: Blob): Observable<HttpEvent<unknown>> {
    return this.http.put(url, body, {
      observe: 'events',
      reportProgress: true,
      responseType: 'text',
    });
  }

  // ── ML registry: models ─────────────────────────────────────────────────────

  getModels(page = 0, size = 25): Observable<ModelListResponse> {
    const params = new HttpParams().set('page', page + 1).set('size', size);
    return this.http.get<ModelListResponse>(`${this.base}/api/models`, { params });
  }

  getModel(name: string, version: string): Observable<MLModel> {
    return this.http.get<MLModel>(
      `${this.base}/api/models/${encodeURIComponent(name)}/${encodeURIComponent(version)}`);
  }

  getLatestModel(name: string): Observable<MLModel> {
    return this.http.get<MLModel>(
      `${this.base}/api/models/${encodeURIComponent(name)}/latest`);
  }

  registerModel(req: ModelRegisterRequest): Observable<MLModel> {
    return this.http.post<MLModel>(`${this.base}/api/models`, req);
  }

  deleteModel(name: string, version: string): Observable<void> {
    return this.http.delete<void>(
      `${this.base}/api/models/${encodeURIComponent(name)}/${encodeURIComponent(version)}`);
  }

  // ── ML inference services (feature 17) ──────────────────────────────────────

  getServices(): Observable<ServiceListResponse> {
    return this.http.get<ServiceListResponse>(`${this.base}/api/services`);
  }

  getService(jobId: string): Observable<ServiceEndpoint> {
    return this.http.get<ServiceEndpoint>(
      `${this.base}/api/services/${encodeURIComponent(jobId)}`);
  }
}

/**
 * Map the coordinator's nested ClusterMetrics response to the flat
 * shape the dashboard components expect.
 *
 * API:       { nodes: { total, healthy }, jobs: { running, pending, ... }, timestamp }
 * Dashboard: { total_nodes, healthy_nodes, running_jobs, pending_jobs, ... , timestamp }
 */
export function mapMetrics(m: any): ClusterMetrics {
  // Already flat (e.g. from a unit-test mock) — pass through
  if (m.total_nodes !== undefined) return m as ClusterMetrics;
  return {
    timestamp:      m.timestamp,
    total_nodes:    m.nodes?.total   ?? 0,
    healthy_nodes:  m.nodes?.healthy ?? 0,
    total_jobs:     m.jobs?.total     ?? 0,
    running_jobs:   m.jobs?.running   ?? 0,
    pending_jobs:   m.jobs?.pending   ?? 0,
    completed_jobs: m.jobs?.completed ?? 0,
    failed_jobs:    m.jobs?.failed    ?? 0,
  };
}
