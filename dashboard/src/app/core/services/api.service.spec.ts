// src/app/core/services/api.service.spec.ts
import { TestBed } from '@angular/core/testing';
import { HttpEventType, provideHttpClient } from '@angular/common/http';
import { HttpTestingController, provideHttpClientTesting } from '@angular/common/http/testing';
import { Observable } from 'rxjs';

import { ApiService } from './api.service';
import {
  Job, JobsPage, ClusterMetrics, AuditPage, RevealSecretRequest, SubmitWorkflowRequest,
  DatasetRegisterRequest, DatasetUploadURLRequest, DatasetMultipartInitRequest,
  DatasetMultipartCompleteRequest, DatasetMultipartAbortRequest, ModelRegisterRequest,
} from '../../shared/models';

// API response format (what the coordinator actually returns)
const mockApiNode = {
  id: 'n1', address: '10.0.0.1:9090',
  health: 'healthy', last_seen: new Date().toISOString(),
  running_jobs: 1, cpu_percent: 20, mem_percent: 40,
  registered_at: new Date().toISOString(),
};

const mockJob: Job = {
  id: 'j1', node_id: 'n1', command: 'echo', args: ['hi'],
  status: 'completed', created_at: new Date().toISOString(),
  exit_code: 0,
};

const mockPage: JobsPage = { jobs: [mockJob], total: 1, page: 0, size: 25 };

const mockMetrics: ClusterMetrics = {
  timestamp: new Date().toISOString(),
  total_nodes: 2, healthy_nodes: 2,
  total_jobs: 10, running_jobs: 1,
  pending_jobs: 0, completed_jobs: 9, failed_jobs: 0,
};

const mockAuditPage: AuditPage = {
  events: [{
    id: 'e1', type: 'security_violation',
    timestamp: new Date().toISOString(),
    actor: 'n1', message: 'seccomp violation',
  }],
  total: 1, page: 0, size: 50,
};

describe('ApiService', () => {
  let service: ApiService;
  let httpMock: HttpTestingController;

  beforeEach(() => {
    TestBed.configureTestingModule({
      providers: [
        ApiService,
        provideHttpClient(),
        provideHttpClientTesting(),
      ],
    });
    service  = TestBed.inject(ApiService);
    httpMock = TestBed.inject(HttpTestingController);
  });

  afterEach(() => httpMock.verify());

  // ── Nodes ──────────────────────────────────────────────────────────────────

  it('getNodes() sends GET /nodes and maps API response to Node[]', () => {
    service.getNodes().subscribe(nodes => {
      expect(nodes.length).toBe(1);
      expect(nodes[0].node_id).toBe('n1');
      expect(nodes[0].healthy).toBeTrue();
      expect(nodes[0].address).toBe('10.0.0.1:9090');
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/nodes'));
    expect(req.request.method).toBe('GET');
    // Flush the real API format: {nodes: [...], total: N}
    req.flush({ nodes: [mockApiNode], total: 1 });
  });

  // ── Jobs ───────────────────────────────────────────────────────────────────

  it('getJobs() sends GET /jobs with 1-indexed page and size params', () => {
    service.getJobs(0, 25).subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/jobs'));
    expect(req.request.method).toBe('GET');
    expect(req.request.params.get('page')).toBe('1');   // 0-indexed input → 1-indexed API
    expect(req.request.params.get('size')).toBe('25');
    expect(req.request.params.has('status')).toBeFalse();
    req.flush(mockPage);
  });

  it('getJobs() appends status param when provided', () => {
    service.getJobs(1, 10, 'failed').subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/jobs'));
    expect(req.request.params.get('status')).toBe('failed');
    expect(req.request.params.get('page')).toBe('2');   // 1 → 2
    req.flush({ ...mockPage, jobs: [] });
  });

  it('getJob() sends GET /jobs/:id', () => {
    service.getJob('j1').subscribe(j => expect(j).toEqual(mockJob));
    const req = httpMock.expectOne(r => r.url.endsWith('/jobs/j1'));
    expect(req.request.method).toBe('GET');
    req.flush(mockJob);
  });

  it('submitJob() sends POST /jobs with body', () => {
    const body = { id: 'j2', command: 'ls', args: ['-la'] };
    service.submitJob(body).subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/jobs') && r.method === 'POST');
    expect(req.request.body).toEqual(body);
    req.flush(mockJob);
  });

  // ── Metrics ────────────────────────────────────────────────────────────────

  it('getMetrics() sends GET /metrics', () => {
    service.getMetrics().subscribe(m => expect(m).toEqual(mockMetrics));
    const req = httpMock.expectOne(r => r.url.endsWith('/metrics'));
    expect(req.request.method).toBe('GET');
    req.flush(mockMetrics);
  });

  // ── Audit ──────────────────────────────────────────────────────────────────

  it('getAudit() sends GET /audit with 1-indexed page and size params', () => {
    service.getAudit(0, 50).subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/audit'));
    expect(req.request.method).toBe('GET');
    expect(req.request.params.get('page')).toBe('1');   // 0 → 1
    expect(req.request.params.get('size')).toBe('50');
    expect(req.request.params.has('type')).toBeFalse();
    req.flush(mockAuditPage);
  });

  it('getAudit() appends type param when provided', () => {
    service.getAudit(0, 50, 'security_violation').subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/audit'));
    expect(req.request.params.get('type')).toBe('security_violation');
    req.flush(mockAuditPage);
  });

  it('getJobs() uses default page=1, size=25 when called with no args', () => {
    service.getJobs().subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/jobs'));
    expect(req.request.params.get('page')).toBe('1');   // default 0 → 1
    expect(req.request.params.get('size')).toBe('25');
    expect(req.request.params.has('status')).toBeFalse();
    req.flush(mockPage);
  });

  it('getAudit() uses default page=1, size=50 when called with no args', () => {
    service.getAudit().subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/audit'));
    expect(req.request.params.get('page')).toBe('1');   // default 0 → 1
    expect(req.request.params.get('size')).toBe('50');
    expect(req.request.params.has('type')).toBeFalse();
    req.flush(mockAuditPage);
  });

  it('getAudit() does NOT append type param when omitted', () => {
    service.getAudit(0, 50).subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/audit'));
    expect(req.request.params.has('type')).toBeFalse();
    req.flush(mockAuditPage);
  });

  // ── Analytics ──────────────────────────────────────────────────────────────

  it('getAnalyticsThroughput() sends GET /api/analytics/throughput with from/to', () => {
    const from = '2026-04-01T00:00:00Z';
    const to   = '2026-04-13T00:00:00Z';
    service.getAnalyticsThroughput(from, to).subscribe(resp => {
      expect(resp.data.length).toBe(1);
      expect(resp.from).toBe(from);
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/api/analytics/throughput'));
    expect(req.request.method).toBe('GET');
    expect(req.request.params.get('from')).toBe(from);
    expect(req.request.params.get('to')).toBe(to);
    req.flush({
      from, to,
      data: [{
        hour: from, status: 'completed', job_count: 5,
        avg_duration_ms: 100, p95_duration_ms: 200,
      }],
    });
  });

  it('getAnalyticsNodeReliability() sends GET /api/analytics/node-reliability without params', () => {
    service.getAnalyticsNodeReliability().subscribe(resp => {
      expect(resp.data.length).toBe(1);
      expect(resp.data[0].node_id).toBe('n1');
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/api/analytics/node-reliability'));
    expect(req.request.method).toBe('GET');
    expect(req.request.params.keys().length).toBe(0);
    req.flush({ data: [{
      node_id: 'n1', address: '10.0.0.1', jobs_completed: 5, jobs_failed: 1,
      failure_rate_pct: 16.67, times_stale: 0, times_revoked: 0,
    }] });
  });

  it('getAnalyticsRetryEffectiveness() sends GET /api/analytics/retry-effectiveness', () => {
    service.getAnalyticsRetryEffectiveness().subscribe(resp => {
      expect(resp.data.length).toBe(2);
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/api/analytics/retry-effectiveness'));
    expect(req.request.method).toBe('GET');
    req.flush({ data: [
      { category: 'retried',       status: 'completed', job_count: 3, avg_duration_ms: 200 },
      { category: 'first_attempt', status: 'completed', job_count: 15, avg_duration_ms: 100 },
    ] });
  });

  it('getAnalyticsQueueWait() sends GET /api/analytics/queue-wait with from/to', () => {
    const from = '2026-04-01T00:00:00Z';
    const to   = '2026-04-13T00:00:00Z';
    service.getAnalyticsQueueWait(from, to).subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/api/analytics/queue-wait'));
    expect(req.request.params.get('from')).toBe(from);
    expect(req.request.params.get('to')).toBe(to);
    req.flush({ from, to, data: [] });
  });

  it('getAnalyticsWorkflowOutcomes() sends GET /api/analytics/workflow-outcomes with from/to', () => {
    const from = '2026-04-01T00:00:00Z';
    const to   = '2026-04-13T00:00:00Z';
    service.getAnalyticsWorkflowOutcomes(from, to).subscribe(resp => {
      expect(resp.data.length).toBe(1);
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/api/analytics/workflow-outcomes'));
    expect(req.request.params.get('from')).toBe(from);
    expect(req.request.params.get('to')).toBe(to);
    req.flush({ from, to, data: [{
      event_type: 'workflow.completed', day: '2026-04-13T00:00:00Z', count: 4,
    }] });
  });

  it('analytics requests hit HTTP GET method', () => {
    service.getAnalyticsThroughput('a', 'b').subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/api/analytics/throughput'));
    expect(req.request.method).toBe('GET');
    req.flush({ from: 'a', to: 'b', data: [] });
  });

  // ── Feature 32 — operator-cert lifecycle ──────────────────────────────────

  it('issueOperatorCert() sends POST /admin/operator-certs with body', () => {
    const body = { common_name: 'alice@ops', ttl_days: 90, p12_password: 'sekret!!' };
    service.issueOperatorCert(body).subscribe();
    const req = httpMock.expectOne(r => r.url.endsWith('/admin/operator-certs') && r.method === 'POST');
    expect(req.request.body).toEqual(body);
    req.flush({
      common_name: 'alice@ops',
      serial_hex: 'abcd',
      fingerprint_hex: 'beef',
      not_before: '2026-04-20T00:00:00Z',
      not_after: '2026-07-19T00:00:00Z',
      cert_pem: '---',
      key_pem: '---',
      p12_base64: 'AAA=',
      audit_notice: 'logged',
    });
  });

  it('revokeOperatorCert() sends POST /admin/operator-certs/{serial}/revoke', () => {
    service.revokeOperatorCert('abcd', { reason: 'laptop stolen' }).subscribe();
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/operator-certs/abcd/revoke') && r.method === 'POST');
    expect(req.request.body).toEqual({ reason: 'laptop stolen' });
    req.flush({
      serial_hex: 'abcd',
      revoked_at: '2026-04-20T00:00:00Z',
      revoked_by: 'user:root',
      reason: 'laptop stolen',
      idempotent: false,
    });
  });

  it('revokeOperatorCert() URL-encodes the serial', () => {
    service.revokeOperatorCert('ab/cd', { reason: 'x' }).subscribe();
    const req = httpMock.expectOne(r => r.url.indexOf('/admin/operator-certs/ab%2Fcd/revoke') !== -1);
    expect(req.request.method).toBe('POST');
    req.flush({
      serial_hex: 'ab/cd', revoked_at: '', revoked_by: '', idempotent: false,
    });
  });

  it('listRevocations() sends GET /admin/operator-certs/revocations', () => {
    service.listRevocations().subscribe(resp => {
      expect(resp.total).toBe(1);
      expect(resp.revocations[0].serial_hex).toBe('abcd');
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/admin/operator-certs/revocations'));
    expect(req.request.method).toBe('GET');
    req.flush({
      total: 1,
      revocations: [{
        serial_hex: 'abcd',
        common_name: 'alice@ops',
        revoked_at: '2026-04-20T00:00:00Z',
        revoked_by: 'user:root',
        reason: 'test',
      }],
    });
  });

  // ── Feature 33 — token issuance with cert-CN binding ───────────────────────

  it('issueToken() sends POST /admin/tokens with body including binding', () => {
    const body = {
      subject: 'alice',
      role: 'admin' as const,
      ttl_hours: 8,
      bind_to_cert_cn: 'alice@ops',
    };
    service.issueToken(body).subscribe(resp => {
      expect(resp.bound_to_cert_cn).toBe('alice@ops');
    });
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/tokens') && r.method === 'POST');
    expect(req.request.body).toEqual(body);
    req.flush({
      token: 'jwt-token-blob',
      subject: 'alice',
      role: 'admin',
      ttl_hours: 8,
      bound_to_cert_cn: 'alice@ops',
    });
  });

  it('issueToken() without bind_to_cert_cn sends legacy shape', () => {
    service.issueToken({ subject: 'alice', role: 'admin' }).subscribe(resp => {
      expect(resp.bound_to_cert_cn).toBeUndefined();
    });
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/tokens') && r.method === 'POST');
    expect(req.request.body.bind_to_cert_cn).toBeUndefined();
    req.flush({
      token: 'jwt-token-blob',
      subject: 'alice',
      role: 'admin',
      ttl_hours: 8,
    });
  });

  // ── Feature 34 — WebAuthn lifecycle ────────────────────────────────────────

  it('webauthnRegisterBegin() POSTs the metadata body', () => {
    service.webauthnRegisterBegin({ label: 'my-yubikey' }).subscribe();
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/webauthn/register-begin') && r.method === 'POST');
    expect(req.request.body).toEqual({ label: 'my-yubikey' });
    req.flush({ publicKey: { challenge: 'Y2g=', rp: { id: 'localhost' } } });
  });

  it('webauthnRegisterFinish() POSTs the attestation blob', () => {
    const body = { id: 'abcd', type: 'public-key', response: { /* browser blob */ } };
    service.webauthnRegisterFinish(body).subscribe(resp => {
      expect(resp.credential_id).toBe('abcd');
    });
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/webauthn/register-finish') && r.method === 'POST');
    expect(req.request.body).toEqual(body);
    req.flush({ credential_id: 'abcd', label: 'my-yubikey' });
  });

  it('webauthnLoginBegin() POSTs empty body', () => {
    service.webauthnLoginBegin().subscribe();
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/webauthn/login-begin') && r.method === 'POST');
    expect(req.request.body).toEqual({});
    req.flush({ publicKey: { challenge: 'Y2g=' } });
  });

  it('webauthnLoginFinish() parses the minted token response', () => {
    const body = { id: 'xyz', type: 'public-key', response: {} };
    service.webauthnLoginFinish(body).subscribe(resp => {
      expect(resp.auth_method).toBe('webauthn');
      expect(resp.token).toBe('new-jwt');
    });
    const req = httpMock.expectOne(r =>
      r.url.endsWith('/admin/webauthn/login-finish') && r.method === 'POST');
    req.flush({
      token: 'new-jwt', subject: 'alice', role: 'admin',
      ttl_seconds: 900, auth_method: 'webauthn', credential_id: 'xyz',
    });
  });

  it('listWebAuthnCredentials() issues GET', () => {
    service.listWebAuthnCredentials().subscribe(resp => {
      expect(resp.total).toBe(1);
    });
    const req = httpMock.expectOne(r => r.url.endsWith('/admin/webauthn/credentials'));
    expect(req.request.method).toBe('GET');
    req.flush({
      total: 1,
      credentials: [{
        credential_id: 'abcd', operator_cn: 'alice',
        registered_at: '', registered_by: '', aaguid_hex: '',
      }],
    });
  });

  it('revokeWebAuthnCredential() DELETEs with URL-encoded id + body', () => {
    service.revokeWebAuthnCredential('ab/cd+ef', { reason: 'lost it' }).subscribe();
    const req = httpMock.expectOne(r =>
      r.url.indexOf('/admin/webauthn/credentials/ab%2Fcd%2Bef') !== -1);
    expect(req.request.method).toBe('DELETE');
    expect(req.request.body).toEqual({ reason: 'lost it' });
    req.flush(null);
  });

  // ── Request shapes across the remaining routes ─────────────────────────────

  // Subscribes, answers the one request ending in `path`, and returns both
  // the request that was sent and the last value the subscriber received.
  function exchange<T>(source: Observable<T>, path: string, reply: object | string | null = {}) {
    let value: T | undefined;
    let error: unknown;
    source.subscribe({ next: v => (value = v), error: (e: unknown) => (error = e) });
    const req = httpMock.expectOne(r => r.url.endsWith(path));
    req.flush(reply);
    expect(error).toBeUndefined();
    return { req: req.request, value: value as T };
  }

  // For routes that hand the response through unmapped.
  function route<T>(source: Observable<T>, method: string, path: string, reply: object | null = { ok: path }) {
    const { req, value } = exchange(source, path, reply);
    expect(req.method).withContext(path).toBe(method);
    expect(value as unknown).withContext(path).toEqual(reply);
    return req;
  }

  it('getBackends returns the names and an empty list when absent', () => {
    const named = exchange(service.getBackends(), '/backends', { backends: ['a'], total: 1 });
    expect(named.req.method).toBe('GET');
    expect(named.value).toEqual(['a']);
    expect(exchange(service.getBackends(), '/backends').value).toEqual([]);
  });

  it('getNodes defaults missing usage and registered_at', () => {
    const bare = {
      id: 'n2', address: '10.0.0.2:9090', health: 'unhealthy',
      last_seen: '2026-04-20T00:00:00Z', running_jobs: 0,
    };
    const { req, value } = exchange(service.getNodes(), '/nodes', { nodes: [bare], total: 1 });
    expect(req.method).toBe('GET');
    expect(value[0].cpu_percent).toBe(0);
    expect(value[0].mem_percent).toBe(0);
    expect(value[0].registered_at).toBe(bare.last_seen);
  });

  it('getJobLogs sends tail only when given', () => {
    expect(route(service.getJobLogs('j1'), 'GET', '/jobs/j1/logs').params.has('tail')).toBeFalse();
    expect(route(service.getJobLogs('j1', 20), 'GET', '/jobs/j1/logs').params.get('tail')).toBe('20');
  });

  it('revealSecret posts to the encoded job id', () => {
    const body = { key: 'API_KEY', reason: 'debugging' } as RevealSecretRequest;
    const req = route(service.revealSecret('a/b', body), 'POST', '/admin/jobs/a%2Fb/reveal-secret');
    expect(req.body).toEqual(body);
  });

  it('getWorkflows sends paging and the model filter only when asked', () => {
    const plain = route(service.getWorkflows(), 'GET', '/workflows');
    expect(plain.params.get('page')).toBe('1');
    expect(plain.params.get('size')).toBe('20');
    expect(plain.params.has('has_registered_model')).toBeFalse();

    const filtered = route(service.getWorkflows(1, 5, true), 'GET', '/workflows');
    expect(filtered.params.get('page')).toBe('2');
    expect(filtered.params.get('size')).toBe('5');
    expect(filtered.params.get('has_registered_model')).toBe('true');
  });

  it('workflow item routes use the right verbs', () => {
    route(service.getWorkflow('w1'), 'GET', '/workflows/w1');
    const body = { id: 'w2', name: 'train', jobs: [] } as SubmitWorkflowRequest;
    expect(route(service.submitWorkflow(body), 'POST', '/workflows').body).toEqual(body);
    route(service.cancelWorkflow('w1'), 'DELETE', '/workflows/w1');
    route(service.getWorkflowLineage('a/b'), 'GET', '/workflows/a%2Fb/lineage');
  });

  it('submission history sends every given filter including accepted false', () => {
    const { params } = route(
      service.getAnalyticsSubmissionHistory('f', 't', { kind: 'job', actor: 'alice', accepted: false, limit: 5 }),
      'GET', '/api/analytics/submission-history');
    expect(params.get('from')).toBe('f');
    expect(params.get('to')).toBe('t');
    expect(params.get('kind')).toBe('job');
    expect(params.get('actor')).toBe('alice');
    expect(params.get('accepted')).toBe('false');
    expect(params.get('limit')).toBe('5');
  });

  it('submission history without options sends only from and to', () => {
    const { params } = route(
      service.getAnalyticsSubmissionHistory('f', 't'), 'GET', '/api/analytics/submission-history');
    expect(params.keys()).toEqual(['from', 'to']);
  });

  it('auth events sends event_type and limit only when given', () => {
    const path = '/api/analytics/auth-events';
    const full = route(service.getAnalyticsAuthEvents('f', 't', { event_type: 'login', limit: 7 }), 'GET', path);
    expect(full.params.get('event_type')).toBe('login');
    expect(full.params.get('limit')).toBe('7');
    const bare = route(service.getAnalyticsAuthEvents('f', 't'), 'GET', path);
    expect(bare.params.keys()).toEqual(['from', 'to']);
  });

  it('federation routes hit their endpoints', () => {
    route(service.getFederationClusters(), 'GET', '/api/analytics/federation-clusters');
    const aggregate = route(service.getFederationAggregate(), 'GET', '/api/analytics/federation-aggregate');
    expect(aggregate.params.get('limit')).toBe('100');

    const throughput = route(
      service.getFederationThroughput('f', 't'), 'GET', '/api/analytics/federation/throughput');
    expect(throughput.params.get('bucket')).toBe('hour');
    const queueWait = route(
      service.getFederationQueueWait('f', 't'), 'GET', '/api/analytics/federation/queue-wait');
    expect(queueWait.params.get('bucket')).toBe('hour');

    route(service.getFederationNodeReliability(), 'GET', '/api/analytics/federation/node-reliability');
    route(service.getFederationRetryEffectiveness(), 'GET', '/api/analytics/federation/retry-effectiveness');
    const outcomes = route(
      service.getFederationWorkflowOutcomes('f', 't'), 'GET', '/api/analytics/federation/workflow-outcomes');
    expect(outcomes.params.get('from')).toBe('f');
    expect(outcomes.params.get('to')).toBe('t');
  });

  it('dataset routes page and encode', () => {
    const list = route(service.getDatasets(), 'GET', '/api/datasets');
    expect(list.params.get('page')).toBe('1');
    expect(list.params.get('size')).toBe('25');

    route(service.getDataset('a/b', 'v1'), 'GET', '/api/datasets/a%2Fb/v1');
    const body = { name: 'd', version: 'v1', uri: 's3://b/d' } as DatasetRegisterRequest;
    expect(route(service.registerDataset(body), 'POST', '/api/datasets').body).toEqual(body);
    route(service.deleteDataset('a/b', 'v1'), 'DELETE', '/api/datasets/a%2Fb/v1', null);
  });

  it('upload routes post and put with progress', () => {
    const url = { name: 'd', version: 'v1' } as DatasetUploadURLRequest;
    expect(route(service.requestDatasetUploadURL(url), 'POST', '/api/datasets/upload-url').body).toEqual(url);
    const init = { name: 'd', version: 'v1', parts: 2 } as DatasetMultipartInitRequest;
    expect(route(service.initDatasetMultipartUpload(init), 'POST', '/api/datasets/multipart-init').body)
      .toEqual(init);
    const complete = { token: 'tk', parts: [] } as DatasetMultipartCompleteRequest;
    expect(route(service.completeDatasetMultipartUpload(complete), 'POST', '/api/datasets/multipart-complete').body)
      .toEqual(complete);
    const abort = { token: 'tk' } as DatasetMultipartAbortRequest;
    expect(route(service.abortDatasetMultipartUpload(abort), 'POST', '/api/datasets/multipart-abort').body)
      .toEqual(abort);

    const blob = new Blob(['bytes']);
    const put = exchange(service.putUploadBytes('/api/datasets/upload/tk', blob), '/api/datasets/upload/tk', 'done');
    expect(put.req.method).toBe('PUT');
    expect(put.req.body).toBe(blob);
    expect(put.req.reportProgress).toBeTrue();
    expect(put.req.responseType).toBe('text');
    expect(put.value.type).toBe(HttpEventType.Response);
  });

  it('model and service routes hit their endpoints', () => {
    route(service.getModels(), 'GET', '/api/models');
    route(service.getModel('a/b', 'v 1'), 'GET', '/api/models/a%2Fb/v%201');
    route(service.getLatestModel('a/b'), 'GET', '/api/models/a%2Fb/latest');
    const body = { name: 'm', version: 'v1', uri: 's3://b/m' } as ModelRegisterRequest;
    expect(route(service.registerModel(body), 'POST', '/api/models').body).toEqual(body);
    route(service.deleteModel('a/b', 'v 1'), 'DELETE', '/api/models/a%2Fb/v%201', null);
    route(service.getServices(), 'GET', '/api/services');
    route(service.getService('a/b'), 'GET', '/api/services/a%2Fb');
  });
});
