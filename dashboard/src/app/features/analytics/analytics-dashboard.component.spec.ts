// src/app/features/analytics/analytics-dashboard.component.spec.ts
//
// Unit tests for AnalyticsDashboardComponent. The component has five data
// sources (throughput, queue-wait, node-reliability, retry, workflow) fetched
// via ApiService. We stub each observable and verify rendering, date-range
// handling, error paths, and subscription lifecycle.

import { ComponentFixture, TestBed, fakeAsync, tick } from '@angular/core/testing';
import { provideAnimations } from '@angular/platform-browser/animations';
import { BehaviorSubject, Observable, of, throwError } from 'rxjs';

import {
  AnalyticsDashboardComponent, formatBucketLabel, formatHourLabel,
  bucketKey, enumerateBuckets,
} from './analytics-dashboard.component';
import { ApiService } from '../../core/services/api.service';
import { AuthService } from '../../core/services/auth.service';
import {
  AnalyticsThroughputResponse,
  AnalyticsNodeReliabilityRow,
  AnalyticsRetryRow,
  AnalyticsQueueWaitResponse,
  AnalyticsWorkflowOutcomesResponse,
} from '../../shared/models';

const emptyThroughput = (): AnalyticsThroughputResponse => ({
  from: '', to: '', data: [],
});
const emptyQueueWait = (): AnalyticsQueueWaitResponse => ({
  from: '', to: '', data: [],
});
const emptyWorkflow = (): AnalyticsWorkflowOutcomesResponse => ({
  from: '', to: '', data: [],
});

// Component fixes its rolling window to the last 7 days on ngOnInit,
// so fixtures with hard-coded calendar dates silently drift out of
// range as time passes — a row stamped "2026-04-13T10:00:00Z" lands
// outside the window once `now` crosses 2026-04-20T10:00:00Z. Using
// dates relative to `now` keeps the two bucket hours inside the
// window regardless of when the test runs. Two consecutive whole
// hours in the past (2 h and 3 h ago) give us "two distinct buckets
// with data in them" for the test to assert against.
function hoursAgoISO(h: number): string {
  const d = new Date(Date.now() - h * 60 * 60 * 1000);
  d.setUTCMinutes(0, 0, 0);
  return d.toISOString().replace(/\.\d{3}Z$/, 'Z');
}

// The expected token comes from the browser's own locale, with the options
// formatBucketLabel passes, so no test assumes a language. Returns the text
// from the `a` part through the `b` part, whichever of the two comes first.
function labelPart(
  iso: string,
  opts: Intl.DateTimeFormatOptions,
  a: Intl.DateTimeFormatPartTypes,
  b: Intl.DateTimeFormatPartTypes,
): string {
  const parts = new Intl.DateTimeFormat(undefined, { hour12: false, ...opts })
    .formatToParts(new Date(iso));
  const i = parts.findIndex(p => p.type === a);
  const j = parts.findIndex(p => p.type === b);
  return parts.slice(Math.min(i, j), Math.max(i, j) + 1).map(p => p.value).join('');
}

// The options formatBucketLabel passes for hour buckets.
const HOUR_OPTS: Intl.DateTimeFormatOptions = {
  month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit',
};

function mkApiSpy(): jasmine.SpyObj<ApiService> {
  const spy = jasmine.createSpyObj<ApiService>('ApiService', [
    'getAnalyticsThroughput',
    'getAnalyticsNodeReliability',
    'getAnalyticsRetryEffectiveness',
    'getAnalyticsQueueWait',
    'getAnalyticsWorkflowOutcomes',
    // feature 28
    'getAnalyticsSubmissionHistory',
    'getAnalyticsAuthEvents',
    // #42/#43 — federated analytics
    'getFederationClusters',
    'getFederationAggregate',
    // #173/#177 — federated bucketed panels
    'getFederationThroughput',
    'getFederationQueueWait',
    'getFederationNodeReliability',
    'getFederationRetryEffectiveness',
    'getFederationWorkflowOutcomes',
  ]);
  spy.getAnalyticsThroughput.and.returnValue(of(emptyThroughput()));
  spy.getAnalyticsNodeReliability.and.returnValue(of({ data: [] }));
  spy.getAnalyticsRetryEffectiveness.and.returnValue(of({ data: [] }));
  spy.getAnalyticsQueueWait.and.returnValue(of(emptyQueueWait()));
  spy.getAnalyticsWorkflowOutcomes.and.returnValue(of(emptyWorkflow()));
  spy.getAnalyticsSubmissionHistory.and.returnValue(of({ rows: [], total: 0 }));
  spy.getAnalyticsAuthEvents.and.returnValue(of({ rows: [], total: 0 }));
  spy.getFederationClusters.and.returnValue(of({ clusters: [] }));
  spy.getFederationAggregate.and.returnValue(of({ rows: [], total: 0 }));
  spy.getFederationThroughput.and.returnValue(of(emptyThroughput()));
  spy.getFederationQueueWait.and.returnValue(of(emptyQueueWait()));
  spy.getFederationNodeReliability.and.returnValue(of({ data: [] }));
  spy.getFederationRetryEffectiveness.and.returnValue(of({ data: [] }));
  spy.getFederationWorkflowOutcomes.and.returnValue(of(emptyWorkflow()));
  return spy;
}

describe('AnalyticsDashboardComponent', () => {
  let fixture:   ComponentFixture<AnalyticsDashboardComponent>;
  let component: AnalyticsDashboardComponent;
  let apiSpy:    jasmine.SpyObj<ApiService>;

  beforeEach(async () => {
    apiSpy = mkApiSpy();
    await TestBed.configureTestingModule({
      imports: [AnalyticsDashboardComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: AuthService, useValue: { isAdmin$: of(true) } },
      ],
    }).compileComponents();

    fixture = TestBed.createComponent(AnalyticsDashboardComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => fixture.destroy());

  // ── Creation & init ────────────────────────────────────────────────────

  it('should create', () => expect(component).toBeTruthy());

  it('initialises date range to last 7 days', () => {
    expect(component.fromDate).toMatch(/^\d{4}-\d{2}-\d{2}$/);
    expect(component.toDate).toMatch(/^\d{4}-\d{2}-\d{2}$/);
    const diff = (new Date(component.toDate).getTime() - new Date(component.fromDate).getTime())
               / (1000 * 60 * 60 * 24);
    expect(diff).toBeGreaterThanOrEqual(6);
    expect(diff).toBeLessThanOrEqual(8);
  });

  it('calls all five analytics endpoints on init', () => {
    expect(apiSpy.getAnalyticsThroughput).toHaveBeenCalled();
    expect(apiSpy.getAnalyticsNodeReliability).toHaveBeenCalled();
    expect(apiSpy.getAnalyticsRetryEffectiveness).toHaveBeenCalled();
    expect(apiSpy.getAnalyticsQueueWait).toHaveBeenCalled();
    expect(apiSpy.getAnalyticsWorkflowOutcomes).toHaveBeenCalled();
  });

  it('sends from/to RFC3339 timestamps to the API', () => {
    // First arg is a full ISO datetime like "2026-04-06T00:00:00Z".
    const [from, to] = apiSpy.getAnalyticsThroughput.calls.mostRecent().args as [string, string];
    expect(from).toMatch(/^\d{4}-\d{2}-\d{2}T00:00:00Z$/);
    expect(to).toMatch(/^\d{4}-\d{2}-\d{2}T23:59:59Z$/);
  });

  it('clears loading flag when all calls complete', () => {
    expect(component.loading).toBe(false);
  });

  it('does not set an error under normal conditions', () => {
    expect(component.error).toBe('');
  });

  // ── Throughput data ────────────────────────────────────────────────────

  it('processes throughput data into chart series', () => {
    const hourA = hoursAgoISO(3);
    const hourB = hoursAgoISO(2);
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hourA, final_status: 'completed', job_count: 5, avg_duration_ms: 100, p95_duration_ms: 200 },
        { hour: hourA, final_status: 'failed',    job_count: 2, avg_duration_ms: 50,  p95_duration_ms: 80 },
        { hour: hourB, final_status: 'completed', job_count: 7, avg_duration_ms: 120, p95_duration_ms: 220 },
      ],
    }));
    component.reload();

    // Zero-fill now emits one label per bucket in the active window
    // whether or not the backend returned a row for it (so the
    // x-axis reads as a proper timeline instead of skipping quiet
    // periods). The meaningful assertion is "the non-zero buckets
    // line up with the rows we sent", not a specific total count.
    expect(component.throughputLabels.length).toBe(component.completedData.length);
    expect(component.throughputLabels.length).toBe(component.failedData.length);
    expect(component.completedData).toContain(5);
    expect(component.completedData).toContain(7);
    expect(component.failedData).toContain(2);
    // Non-zero completed buckets must be exactly two (5 and 7) in
    // the 10:00 and 11:00 slots; every other bucket zero-fills.
    expect(component.completedData.filter(v => v !== 0).length).toBe(2);
  });

  it('uses 0 for buckets with no data in that status', () => {
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hoursAgoISO(2), final_status: 'completed', job_count: 5, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));
    component.reload();
    // The completed bucket at 10:00 is 5; the failed series has no
    // data in any bucket so the whole series is zero.
    expect(component.completedData).toContain(5);
    expect(component.failedData.every(v => v === 0)).toBeTrue();
  });

  // ── Queue wait ─────────────────────────────────────────────────────────

  it('processes queue wait data', () => {
    apiSpy.getAnalyticsQueueWait.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hoursAgoISO(3), avg_wait_ms: 500, p95_wait_ms: 1500, job_count: 10 },
        { hour: hoursAgoISO(2), avg_wait_ms: 300, p95_wait_ms: 900,  job_count: 8 },
      ],
    }));
    component.reload();

    // Same zero-fill shape as throughput: all three arrays share
    // the same bucket count; the two rows we sent surface as the
    // only non-zero entries in each series.
    expect(component.queueWaitLabels.length).toBe(component.avgWaitData.length);
    expect(component.queueWaitLabels.length).toBeGreaterThanOrEqual(2);
    expect(component.avgWaitData).toContain(500);
    expect(component.avgWaitData).toContain(300);
    expect(component.p95WaitData).toContain(1500);
    expect(component.p95WaitData).toContain(900);
  });

  // ── Node reliability ──────────────────────────────────────────────────

  it('passes node rows through unchanged', () => {
    const rows: AnalyticsNodeReliabilityRow[] = [{
      node_id: 'n1', address: '10.0.0.1', jobs_completed: 5, jobs_failed: 1,
      failure_rate_pct: 16.67, times_stale: 0, times_revoked: 0,
    }];
    apiSpy.getAnalyticsNodeReliability.and.returnValue(of({ data: rows }));
    component.reload();
    expect(component.nodeRows).toEqual(rows);
  });

  it('defines correct node table columns', () => {
    // `address` is deliberately absent — the registry never
    // publishes node.registered events onto the analytics bus,
    // so address has always come back blank. Readding it here
    // without fixing the publish pipeline would reintroduce an
    // empty column that looked like a broken analytics store.
    expect(component.nodeColumns).toEqual(
      ['node_id', 'jobs_completed', 'jobs_failed', 'failure_rate_pct', 'times_stale'],
    );
    expect(component.nodeColumns).not.toContain('address');
  });

  it('renders numeric column headers with the num class (right-aligned with cells)', () => {
    // Regression guard for the original misalignment: the <td>s
    // carried `class="num"` (text-align: right) but the <th>s
    // did not, so headers rendered left-aligned while values
    // right-aligned. Both sides must share the class for the
    // column to read as vertically flush.
    apiSpy.getAnalyticsNodeReliability.and.returnValue(of({
      data: [{
        node_id: 'test-node', address: '',
        jobs_completed: 2, jobs_failed: 0,
        failure_rate_pct: 0, times_stale: 0, times_revoked: 0,
      }],
    }));
    component.reload();
    fixture.detectChanges();

    const headers = fixture.nativeElement.querySelectorAll(
      'th[mat-header-cell]',
    ) as NodeListOf<HTMLElement>;
    const numericHeaderTexts = ['COMPLETED', 'FAILED', 'FAILURE %', 'STALE'];
    for (const header of Array.from(headers)) {
      const txt = header.textContent?.trim() ?? '';
      if (numericHeaderTexts.includes(txt)) {
        expect(header.classList.contains('num'))
          .withContext(`"${txt}" header missing num class`)
          .toBeTrue();
      }
    }
    // Sanity: the non-numeric NODE header does NOT get the num
    // class (left-aligned text column).
    const nodeHeader = Array.from(headers).find(h => h.textContent?.trim() === 'NODE');
    expect(nodeHeader?.classList.contains('num')).toBeFalse();
  });

  // ── Retry effectiveness ───────────────────────────────────────────────

  it('passes retry rows through unchanged', () => {
    const rows: AnalyticsRetryRow[] = [
      { category: 'retried',       final_status: 'completed', job_count: 3, avg_duration_ms: 200 },
      { category: 'first_attempt', final_status: 'completed', job_count: 15, avg_duration_ms: 100 },
    ];
    apiSpy.getAnalyticsRetryEffectiveness.and.returnValue(of({ data: rows }));
    component.reload();
    expect(component.retryRows).toEqual(rows);
  });

  // ── Workflow outcomes ─────────────────────────────────────────────────

  it('processes workflow outcomes split by type', () => {
    apiSpy.getAnalyticsWorkflowOutcomes.and.returnValue(of({
      from: '', to: '',
      data: [
        { event_type: 'workflow.completed', day: '2026-04-13T00:00:00Z', count: 4 },
        { event_type: 'workflow.failed',    day: '2026-04-13T00:00:00Z', count: 1 },
        { event_type: 'workflow.completed', day: '2026-04-14T00:00:00Z', count: 6 },
      ],
    }));
    component.reload();

    expect(component.workflowLabels.length).toBe(2);
    expect(component.wfCompletedData).toContain(4);
    expect(component.wfCompletedData).toContain(6);
    expect(component.wfFailedData).toContain(1);
    expect(component.wfFailedData).toContain(0); // 14th had no failed
  });

  // ── Null data handling ─────────────────────────────────────────────────

  it('handles null data fields (Go encodes nil slices as null)', () => {
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '', data: null as unknown as [],
    }));
    apiSpy.getAnalyticsNodeReliability.and.returnValue(of({ data: null as unknown as [] }));
    apiSpy.getAnalyticsRetryEffectiveness.and.returnValue(of({ data: null as unknown as [] }));
    apiSpy.getAnalyticsQueueWait.and.returnValue(of({
      from: '', to: '', data: null as unknown as [],
    }));
    apiSpy.getAnalyticsWorkflowOutcomes.and.returnValue(of({
      from: '', to: '', data: null as unknown as [],
    }));

    component.reload();
    // Zero-fill: even with no data the chart still enumerates
    // every bucket in the window (so the empty timeline is
    // visible). The meaningful invariant is "every bar is 0",
    // not that the arrays are empty.
    expect(component.completedData.every(v => v === 0)).toBeTrue();
    expect(component.failedData.every(v => v === 0)).toBeTrue();
    expect(component.avgWaitData.every(v => v === 0)).toBeTrue();
    expect(component.p95WaitData.every(v => v === 0)).toBeTrue();
    expect(component.nodeRows).toEqual([]);
    expect(component.retryRows).toEqual([]);
    // Workflow-outcomes still uses the old per-row label flow
    // (no zero-fill there); its labels are [] on empty input.
    expect(component.workflowLabels).toEqual([]);
  });

  it('fills missing hour buckets with 0 in throughput', () => {
    // hour X has ONLY failed; hour Y has ONLY completed. Each bucket's
    // opposite-status map lookup must fall through to the `?? 0` branch.
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hoursAgoISO(3), final_status: 'failed',    job_count: 3, avg_duration_ms: 0, p95_duration_ms: 0 },
        { hour: hoursAgoISO(2), final_status: 'completed', job_count: 8, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));
    component.reload();
    const failedAt    = component.failedData.indexOf(3);
    const completedAt = component.completedData.indexOf(8);
    // Both rows must land inside the window, in different buckets.
    expect(failedAt).toBeGreaterThanOrEqual(0);
    expect(completedAt).toBeGreaterThanOrEqual(0);
    expect(completedAt).not.toBe(failedAt);
    // Each bucket's other status falls through to 0.
    expect(component.completedData[failedAt]).toBe(0);
    expect(component.failedData[completedAt]).toBe(0);
  });

  it('fills missing day buckets with 0 in workflow outcomes', () => {
    // Day X has ONLY failed; day Y has ONLY completed.
    apiSpy.getAnalyticsWorkflowOutcomes.and.returnValue(of({
      from: '', to: '',
      data: [
        { event_type: 'workflow.failed',    day: '2026-04-13T00:00:00Z', count: 2 },
        { event_type: 'workflow.completed', day: '2026-04-14T00:00:00Z', count: 5 },
      ],
    }));
    component.reload();
    expect(component.wfCompletedData).toContain(0);
    expect(component.wfFailedData).toContain(0);
  });

  // ── Error handling ────────────────────────────────────────────────────

  it('shows an error message when an API call fails', () => {
    apiSpy.getAnalyticsThroughput.and.returnValue(throwError(() => new Error('500')));
    component.reload();
    expect(component.error).toContain('throughput');
  });

  it('error message does not leak raw HTTP error details', () => {
    apiSpy.getAnalyticsNodeReliability.and.returnValue(
      throwError(() => new Error('pg: conn busy — internal detail')));
    component.reload();
    // Only the friendly label shows up, not the raw message.
    expect(component.error).toContain('Failed to load');
    expect(component.error).not.toContain('conn busy');
    expect(component.error).not.toContain('pg:');
  });

  it('clears loading flag even when an API call errors', () => {
    apiSpy.getAnalyticsThroughput.and.returnValue(throwError(() => new Error('oops')));
    component.reload();
    expect(component.loading).toBe(false);
  });

  it('does NOT set error banner on HTTP 429 (rate limited)', () => {
    // 429 is a transient rate-limit hit; the 2s poll tick retries on its
    // own. Flashing a sticky red banner for a rate-limit response masks
    // real failures with noise.
    apiSpy.getAnalyticsThroughput.and.returnValue(
      throwError(() => ({ status: 429, message: 'rate limit' })));
    component.reload();
    expect(component.error).toBe('');
    expect(component.loading).toBe(false);
  });

  it('still sets error banner on HTTP 500 (real failure)', () => {
    apiSpy.getAnalyticsThroughput.and.returnValue(
      throwError(() => ({ status: 500, message: 'internal' })));
    component.reload();
    expect(component.error).toContain('throughput');
  });

  // ── Date range reload ─────────────────────────────────────────────────

  it('reload() uses the current fromDate and toDate', () => {
    apiSpy.getAnalyticsThroughput.calls.reset();
    component.fromDate = '2026-01-01';
    component.toDate   = '2026-01-31';
    component.reload();
    const [from, to] = apiSpy.getAnalyticsThroughput.calls.mostRecent().args as [string, string];
    expect(from).toBe('2026-01-01T00:00:00Z');
    expect(to).toBe('2026-01-31T23:59:59Z');
  });

  it('date-independent endpoints are called without range args', () => {
    apiSpy.getAnalyticsNodeReliability.calls.reset();
    apiSpy.getAnalyticsRetryEffectiveness.calls.reset();
    component.reload();
    expect(apiSpy.getAnalyticsNodeReliability).toHaveBeenCalledWith();
    expect(apiSpy.getAnalyticsRetryEffectiveness).toHaveBeenCalledWith();
  });

  // ── Federated analytics (#42/#43) ───────────────────────────────────────

  it('does not poll federation-aggregate when no clusters are enrolled', () => {
    expect(component.availableClusters).toEqual([]);
    expect(apiSpy.getFederationAggregate).not.toHaveBeenCalled();
  });

  // ── Chart data getters ────────────────────────────────────────────────

  it('throughputChartData exposes completed + failed series', () => {
    const d = component.throughputChartData;
    expect(d.datasets.length).toBe(2);
    expect(d.datasets[0].label).toBe('Completed');
    expect(d.datasets[1].label).toBe('Failed');
  });

  it('queueWaitChartData exposes avg + p95 series', () => {
    const d = component.queueWaitChartData;
    expect(d.datasets.length).toBe(2);
    expect(d.datasets[0].label).toContain('Avg');
    expect(d.datasets[1].label).toContain('P95');
  });

  it('workflowChartData exposes completed + failed series', () => {
    const d = component.workflowChartData;
    expect(d.datasets.length).toBe(2);
    expect(d.datasets[0].label).toBe('Completed');
    expect(d.datasets[1].label).toBe('Failed');
  });

  // ── Loading flag ──────────────────────────────────────────────────────

  it('sets loading=true during reload until all requests finish', fakeAsync(() => {
    // Stall one endpoint on a subject we manually resolve later.
    let resolve: (v: { data: [] }) => void = () => { /* noop */ };
    apiSpy.getAnalyticsNodeReliability.and.returnValue(
      new Observable<{ data: [] }>(sub => {
        resolve = (v) => { sub.next(v); sub.complete(); };
      }),
    );
    component.reload();
    expect(component.loading).toBe(true);

    resolve({ data: [] });
    tick();
    expect(component.loading).toBe(false);
  }));

  // ── Chart labels render the hour, not just the date ─────────────────

  it('throughput x-axis labels include the hour (regression: toLocaleDateString dropped `hour`)', () => {
    // Two hour buckets on the same day. The original bug used
    // toLocaleDateString, which ignored the `hour` option and
    // collapsed both rows to the same "Apr 18" label — the chart
    // showed one tick and the sub-hour-resolution view was
    // unreadable. Guard that each bucket now projects into its
    // own label.
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hoursAgoISO(3), final_status: 'completed', job_count: 3 },
        { hour: hoursAgoISO(2), final_status: 'completed', job_count: 5 },
      ],
    } as AnalyticsThroughputResponse));
    component.reload();
    // Under zero-fill the labels array covers the whole window;
    // pull out the positions where there's data and assert on
    // those — the bug we're guarding against is "both rows
    // collapse to the same label because the hour was dropped
    // from toLocaleDateString", which would make the two non-
    // zero labels identical.
    const nonZeroLabels = component.throughputLabels.filter(
      (_, i) => component.completedData[i] !== 0,
    );
    expect(nonZeroLabels.length).toBe(2);
    expect(nonZeroLabels[0]).not.toBe(nonZeroLabels[1]);
    for (const label of nonZeroLabels) {
      expect(label).toMatch(/\p{Nd}{1,2}/u);
    }
    // Data arrays carry the two counts somewhere in order.
    const nonZeros = component.completedData.filter(v => v !== 0);
    expect(nonZeros).toEqual([3, 5]);
  });

  it('throughput labels are sorted chronologically by the underlying ISO hour', () => {
    // Input order deliberately shuffled. The sort key must be the
    // ISO string (chronological), not the localised display label
    // (which would put "May 1" lexicographically before "May 10").
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hoursAgoISO(2), final_status: 'completed', job_count: 2 },
        { hour: hoursAgoISO(4), final_status: 'completed', job_count: 7 },
        { hour: hoursAgoISO(3), final_status: 'completed', job_count: 4 },
      ],
    } as AnalyticsThroughputResponse));
    component.reload();
    // Under zero-fill the labels array spans the whole window,
    // but the non-zero entries must still land in chronological
    // order. Extract only the non-zero counts and check that
    // they appear earliest-to-latest (7 @ 4h ago, 4 @ 3h ago, 2
    // @ 2h ago) — not the input order (2, 7, 4).
    const nonZeros = component.completedData.filter(v => v !== 0);
    expect(nonZeros).toEqual([7, 4, 2]);
  });

  it('queue-wait x-axis labels include the hour for each bucket', () => {
    apiSpy.getAnalyticsQueueWait.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: hoursAgoISO(3), avg_wait_ms: 120, p95_wait_ms: 340 },
        { hour: hoursAgoISO(2), avg_wait_ms: 200, p95_wait_ms: 500 },
      ],
    } as AnalyticsQueueWaitResponse));
    component.reload();
    // Pull out the labels whose avg_wait_ms is non-zero; each
    // input row should still produce a distinct rendered label.
    const nonZeroLabels = component.queueWaitLabels.filter(
      (_, i) => component.avgWaitData[i] !== 0,
    );
    expect(nonZeroLabels.length).toBe(2);
    expect(nonZeroLabels[0]).not.toBe(nonZeroLabels[1]);
  });
});

// ── Quick-range → bucket mapping ────────────────────────────────────────
//
// The MNIST walkthrough video (docs/e2e-mnist-run.mp4) clicks
// "LAST 10 MIN" to show jobs piling onto a minute-scale timeline.
// If someone quietly flips the mapping so 10m falls back to hour
// bucketing, the chart collapses to a single bar and the walkthrough
// loses its narrative beat. These tests pin each quick-range to
// the bucket + window width it currently produces.

describe('AnalyticsDashboardComponent federated cluster toggles (#42/#43)', () => {
  let fixture:   ComponentFixture<AnalyticsDashboardComponent>;
  let component: AnalyticsDashboardComponent;
  let apiSpy:    jasmine.SpyObj<ApiService>;

  const taggedRow = (cluster: string) => ({
    cluster,
    job_id: `job-${cluster}`,
    command: 'echo',
    priority: 0,
    workflow_id: '',
    node_id: '',
    final_status: 'completed',
    submitted_at: new Date().toISOString(),
    attempts: 1,
    last_error: '',
  });

  beforeEach(async () => {
    apiSpy = mkApiSpy();
    apiSpy.getFederationClusters.and.returnValue(of({ clusters: ['us', 'eu'] }));
    apiSpy.getFederationAggregate.and.returnValue(of({
      rows: [taggedRow('us'), taggedRow('eu')], total: 2,
    }));
    await TestBed.configureTestingModule({
      imports: [AnalyticsDashboardComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: AuthService, useValue: { isAdmin$: of(true) } },
      ],
    }).compileComponents();
    fixture   = TestBed.createComponent(AnalyticsDashboardComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => fixture.destroy());

  it('starts with every enrolled cluster toggled on', () => {
    expect(component.availableClusters).toEqual(['us', 'eu']);
    expect(component.activeClusters.size).toBe(2);
    expect(apiSpy.getFederationAggregate).toHaveBeenCalled();
  });

  it('filteredFederatedRows includes every cluster while all are active', () => {
    expect(component.filteredFederatedRows.length).toBe(2);
  });

  it('toggling a cluster off removes its rows from the filtered view without refetching', () => {
    apiSpy.getFederationAggregate.calls.reset();
    component.toggleCluster('eu');
    expect(component.activeClusters.has('eu')).toBeFalse();
    expect(component.filteredFederatedRows.map(r => r.cluster)).toEqual(['us']);
    expect(apiSpy.getFederationAggregate).not.toHaveBeenCalled();
  });

  it('toggling a cluster back on restores it', () => {
    component.toggleCluster('us');
    component.toggleCluster('us');
    expect(component.activeClusters.has('us')).toBeTrue();
    expect(component.filteredFederatedRows.length).toBe(2);
  });
});

describe('AnalyticsDashboardComponent admin-only panels', () => {
  let fixture:   ComponentFixture<AnalyticsDashboardComponent>;
  let component: AnalyticsDashboardComponent;
  let apiSpy:    jasmine.SpyObj<ApiService>;
  let isAdmin$:  BehaviorSubject<boolean>;

  async function create(admin: boolean): Promise<void> {
    apiSpy = mkApiSpy();
    apiSpy.getAnalyticsSubmissionHistory.and.returnValue(of({
      rows: [{
        id: '1', submitted_at: new Date().toISOString(), actor: 'alice', source: 'cli',
        kind: 'job', resource_id: 'j1', dry_run: false, accepted: true,
      }],
      total: 1,
    }));
    apiSpy.getAnalyticsAuthEvents.and.returnValue(of({
      rows: [{ occurred_at: new Date().toISOString(), event_type: 'login', actor: 'alice' }],
      total: 1,
    }));
    isAdmin$ = new BehaviorSubject(admin);
    await TestBed.configureTestingModule({
      imports: [AnalyticsDashboardComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: AuthService, useValue: { isAdmin$ } },
      ],
    }).compileComponents();
    fixture   = TestBed.createComponent(AnalyticsDashboardComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  }

  const text = (): string => (fixture.nativeElement as HTMLElement).textContent ?? '';

  afterEach(() => fixture.destroy());

  it('non-admin makes neither call, shows neither panel, no error, loading clears', async () => {
    await create(false);
    expect(apiSpy.getAnalyticsSubmissionHistory).not.toHaveBeenCalled();
    expect(apiSpy.getAnalyticsAuthEvents).not.toHaveBeenCalled();
    expect(text()).not.toContain('SUBMISSION HISTORY — LAST');
    expect(text()).not.toContain('AUTH EVENTS — LAST');
    expect(component.error).toBe('');
    expect(component.loading).toBeFalse();
  });

  it('admin loads and shows both panels', async () => {
    await create(true);
    expect(text()).toContain('SUBMISSION HISTORY — LAST');
    expect(text()).toContain('AUTH EVENTS — LAST');
  });

  it('losing the admin role clears both panels', async () => {
    await create(true);
    isAdmin$.next(false);
    fixture.detectChanges();
    expect(text()).not.toContain('SUBMISSION HISTORY — LAST');
    expect(text()).not.toContain('AUTH EVENTS — LAST');
  });

  it('destroy unsubscribes from the role', async () => {
    await create(true);
    expect(isAdmin$.observed).toBeTrue();
    fixture.destroy();
    expect(isAdmin$.observed).toBeFalse();
  });
});

// #177 — the five federation/* bucketed-panel endpoints should be polled
// alongside federation-aggregate once clusters are enrolled, and the
// tagged node-reliability rows should filter the same way federatedRows
// does.
describe('AnalyticsDashboardComponent federated bucketed panels (#173/#177)', () => {
  let fixture:   ComponentFixture<AnalyticsDashboardComponent>;
  let component: AnalyticsDashboardComponent;
  let apiSpy:    jasmine.SpyObj<ApiService>;

  const taggedNodeRow = (cluster: string) => ({
    cluster, node_id: `node-${cluster}`, address: '', jobs_completed: 1, jobs_failed: 0,
    failure_rate_pct: 0, times_stale: 0, times_revoked: 0,
  });

  beforeEach(async () => {
    apiSpy = mkApiSpy();
    apiSpy.getFederationClusters.and.returnValue(of({ clusters: ['us', 'eu'] }));
    apiSpy.getFederationNodeReliability.and.returnValue(of({
      data: [taggedNodeRow('us'), taggedNodeRow('eu')],
    }));
    await TestBed.configureTestingModule({
      imports: [AnalyticsDashboardComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: AuthService, useValue: { isAdmin$: of(true) } },
      ],
    }).compileComponents();
    fixture   = TestBed.createComponent(AnalyticsDashboardComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => fixture.destroy());

  it('polls all five federation/* bucketed endpoints once clusters are enrolled', () => {
    expect(apiSpy.getFederationThroughput).toHaveBeenCalled();
    expect(apiSpy.getFederationQueueWait).toHaveBeenCalled();
    expect(apiSpy.getFederationNodeReliability).toHaveBeenCalled();
    expect(apiSpy.getFederationRetryEffectiveness).toHaveBeenCalled();
    expect(apiSpy.getFederationWorkflowOutcomes).toHaveBeenCalled();
  });

  it('filteredFederatedNodeRows includes every cluster while all are active', () => {
    expect(component.filteredFederatedNodeRows.length).toBe(2);
  });

  it('toggling a cluster off removes its node-reliability rows from the filtered view', () => {
    component.toggleCluster('eu');
    expect(component.filteredFederatedNodeRows.map(r => r.cluster)).toEqual(['us']);
  });
});

describe('AnalyticsDashboardComponent quick-range → bucket mapping', () => {
  let fixture:   ComponentFixture<AnalyticsDashboardComponent>;
  let component: AnalyticsDashboardComponent;
  let apiSpy:    jasmine.SpyObj<ApiService>;

  beforeEach(async () => {
    apiSpy = mkApiSpy();
    await TestBed.configureTestingModule({
      imports: [AnalyticsDashboardComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: AuthService, useValue: { isAdmin$: of(true) } },
      ],
    }).compileComponents();
    fixture   = TestBed.createComponent(AnalyticsDashboardComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => fixture.destroy());

  it('LAST 10 MIN selects second-bucket + a 10-minute window (walkthrough guard)', () => {
    apiSpy.getAnalyticsThroughput.calls.reset();
    apiSpy.getAnalyticsQueueWait.calls.reset();

    const before = Date.now();
    component.setQuickRange('10m');
    const after = Date.now();

    // Bucket picked by the quick-range: SECOND, not minute. At
    // minute resolution all four MNIST jobs (which complete
    // within a single minute) land in one bar and fuse into a
    // smooth bell curve — the viewer sees one event, not four.
    // Second resolution makes each completion a discrete spike.
    expect(component.activeBucket).toBe('second');
    expect(component.activeQuickRange).toBe('10m');

    // The API call carried the bucket param through.
    expect(apiSpy.getAnalyticsThroughput).toHaveBeenCalled();
    const throughputArgs = apiSpy.getAnalyticsThroughput.calls.mostRecent().args;
    expect(throughputArgs[2]).toBe('second'); // third arg is bucket
    expect(apiSpy.getAnalyticsQueueWait).toHaveBeenCalled();
    expect(apiSpy.getAnalyticsQueueWait.calls.mostRecent().args[2]).toBe('second');

    // Window width = 10 minutes within a small tolerance for the
    // wall clock passing between `before` and the call.
    const fromMs = Date.parse(throughputArgs[0] as string);
    const toMs   = Date.parse(throughputArgs[1] as string);
    expect(toMs - fromMs).toBe(10 * 60_000);
    // `to` should hug "now" — within a few ms of when the button
    // was clicked.
    expect(toMs).toBeGreaterThanOrEqual(before);
    expect(toMs).toBeLessThanOrEqual(after + 50); // jitter tolerance
  });

  it('LAST 1 MIN picks second-bucket; LAST HOUR picks minute-bucket; LAST 24 H picks hour-bucket', () => {
    // Sibling coverage: the 10-min branch above is the one the
    // walkthrough filmed, but all four branches matter and a
    // single shared table would trip everyone at once if the
    // mapping got mixed up.
    component.setQuickRange('1m');
    expect(component.activeBucket).toBe('second');

    component.setQuickRange('1h');
    expect(component.activeBucket).toBe('minute');

    component.setQuickRange('24h');
    expect(component.activeBucket).toBe('hour');
  });

  it('editing a day input reverts activeBucket to hour + clears the quick-range', () => {
    component.setQuickRange('10m');
    // LAST 10 MIN now auto-picks second-resolution so individual
    // job completions appear as discrete spikes rather than
    // fusing into one smoothed bump.
    expect(component.activeBucket).toBe('second');

    component.onDateInputChange('2026-04-01', 'from');
    expect(component.activeBucket).toBe('hour');
    expect(component.activeQuickRange).toBe('');
    expect(component.rangeFromISO).toBe('');
  });

  it('activeRefreshSeconds reflects the analyticsRefreshMs env var', () => {
    // The page header shows "refresh every N s" so the viewer
    // sees how fresh the numbers are. Value comes from the
    // environment config, which dev pins at 2 s. Prod is 5 s
    // but unit tests always load the dev environment.
    expect(component.activeRefreshSeconds()).toBe(2);
  });

  it('completed-bar total rises as more jobs complete across successive polls', () => {
    // Simulates the walkthrough beat: view opens at "T+0" with
    // one completed job in a minute bucket; the next poll tick
    // arrives after three more jobs have finished in that same
    // bucket. completedData must REPLACE, not accumulate, the
    // previous array (each poll is a fresh snapshot of the store)
    // but the total across successive responses must move
    // upward, which is what the user sees on the chart.
    //
    // Regression guard: if the component ever stopped re-assigning
    // completedData from the response (e.g. accidental no-op on
    // "same labels"), the chart would freeze at the first value
    // and the "jobs piling up" narrative would be dead.
    // Must fall inside the rolling 10-minute window the quick-range
    // button carves out starting at "now"; a fixed historic date
    // would land outside the window and zero-fill would drop it.
    const now            = Date.now();
    const bucketMinute   = new Date(
      Math.floor((now - 3 * 60_000) / 60_000) * 60_000,
    ).toISOString();
    const secondMinute   = new Date(
      Math.floor((now - 2 * 60_000) / 60_000) * 60_000,
    ).toISOString();

    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: bucketMinute, final_status: 'completed', job_count: 1, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));
    component.setQuickRange('10m'); // triggers one reload
    // Zero-fill puts ~10 labels on the x-axis; the non-zero entry
    // is the bar for bucketMinute.
    const initialTotal = component.completedData.reduce((a, b) => a + b, 0);
    expect(initialTotal).toBe(1);
    expect(component.completedData).toContain(1);

    // Next poll tick — three more jobs finished in the same minute.
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: bucketMinute, final_status: 'completed', job_count: 4, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));
    component.reload();
    const laterTotal = component.completedData.reduce((a, b) => a + b, 0);
    expect(laterTotal).toBe(4);
    expect(laterTotal).toBeGreaterThan(initialTotal);
    expect(component.completedData).toContain(4);

    // Third poll — a second bucket comes into view with 2 more
    // completions. Sorted chronologically, so the earlier minute
    // stays first in the array.
    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: bucketMinute, final_status: 'completed', job_count: 4, avg_duration_ms: 0, p95_duration_ms: 0 },
        { hour: secondMinute, final_status: 'completed', job_count: 2, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));
    component.reload();
    expect(component.completedData.reduce((a, b) => a + b, 0)).toBe(6);
    expect(component.completedData.reduce((a, b) => a + b, 0)).toBeGreaterThan(laterTotal);
    // Non-zero entries carry the two counts in chronological
    // order (4 first, 2 second).
    const nonZeros = component.completedData.filter(v => v !== 0);
    expect(nonZeros).toEqual([4, 2]);
  });
});

// ── Zero-fill guard (the "before docker" test) ───────────────────────
//
// This is the test that pins the behaviour the walkthrough video
// depends on: a 10-minute window with jobs completing in only one
// or two minute buckets must still render 10 ticks on the x-axis,
// not 1-2. Without zero-fill the chart silently hid quiet minutes
// and the timeline looked empty even when jobs had just finished.
//
// Runs in ~5 ms via the component under test + spied ApiService —
// no Playwright, no docker. Any regression that removes the
// zero-fill path fails this test before anyone has to start a
// cluster.
describe('AnalyticsDashboardComponent zero-fill', () => {
  let fixture:   ComponentFixture<AnalyticsDashboardComponent>;
  let component: AnalyticsDashboardComponent;
  let apiSpy:    jasmine.SpyObj<ApiService>;

  beforeEach(async () => {
    apiSpy = mkApiSpy();
    await TestBed.configureTestingModule({
      imports: [AnalyticsDashboardComponent],
      providers: [
        provideAnimations(),
        { provide: ApiService, useValue: apiSpy },
        { provide: AuthService, useValue: { isAdmin$: of(true) } },
      ],
    }).compileComponents();
    fixture   = TestBed.createComponent(AnalyticsDashboardComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => fixture.destroy());

  it('LAST 10 MIN fills all 600 second buckets even when the backend only returns 2', () => {
    // Before this test existed the repro loop was:
    //   1. code change
    //   2. docker compose rebuild (~60 s)
    //   3. full Playwright spec (~90 s)
    //   4. examine video frame
    //   5. see the chart has one floating bar and no x-axis ticks
    // which was 3+ minutes per iteration. This test reproduces
    // the exact pathology (sparse backend rows) and runs in ms.
    //
    // Arrange: the backend returns only two of the SIX HUNDRED
    // seconds that fall in a LAST 10 MIN window (now that the
    // quick-range auto-picks second-resolution so individual job
    // completions show as discrete spikes rather than fusing
    // into a single smoothed minute-long bump).
    const now = Date.now();
    const bucketAt = (secsBeforeNow: number): string =>
      new Date(
        Math.floor((now - secsBeforeNow * 1_000) / 1_000) * 1_000,
      ).toISOString();

    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        // Two distant seconds so the chart shows two separate
        // spikes rather than one blob.
        { hour: bucketAt(420), final_status: 'completed', job_count: 1, avg_duration_ms: 0, p95_duration_ms: 0 },
        { hour: bucketAt(180), final_status: 'completed', job_count: 2, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));

    // Act: switch to LAST 10 MIN — the walkthrough's quick-range
    // click. This drives `bucket='second'` AND a 10-minute window.
    component.setQuickRange('10m');

    // Assert: x-axis carries every second in the window so each
    // job completion becomes a visible discrete event. 10 min =
    // 600 seconds; allow a one-bucket slop for boundary rounding.
    expect(component.activeBucket).toBe('second');
    expect(component.throughputLabels.length).toBeGreaterThanOrEqual(599);
    expect(component.throughputLabels.length).toBeLessThanOrEqual(601);
    expect(component.completedData.length).toBe(component.throughputLabels.length);

    // The two non-empty buckets carry the counts we sent; every
    // other bucket is zero. This is exactly what the walkthrough
    // video's viewer should see: a flat baseline with two sharp
    // vertical spikes at the completion seconds.
    const nonZeros = component.completedData.filter(v => v !== 0);
    expect(nonZeros.sort()).toEqual([1, 2]);
    const zeroCount = component.completedData.filter(v => v === 0).length;
    expect(zeroCount).toBeGreaterThanOrEqual(595); // almost every second is empty
  });

  it('LAST 1 MIN zero-fills all 60 second buckets', () => {
    // The 1-minute view is the narrowest quick-range. With second
    // bucketing it produces 60 x-axis ticks; a single completed
    // job should render as one bar on a full timeline of zeros.
    const now = Date.now();
    const justNow = new Date(
      Math.floor((now - 5_000) / 1_000) * 1_000,
    ).toISOString();

    apiSpy.getAnalyticsThroughput.and.returnValue(of({
      from: '', to: '',
      data: [
        { hour: justNow, final_status: 'completed', job_count: 1, avg_duration_ms: 0, p95_duration_ms: 0 },
      ],
    }));
    component.setQuickRange('1m');

    // 60 second buckets in 60 seconds (± 1 for boundary rounding).
    expect(component.throughputLabels.length).toBeGreaterThanOrEqual(59);
    expect(component.throughputLabels.length).toBeLessThanOrEqual(61);
    expect(component.completedData.filter(v => v !== 0).length).toBe(1);
    expect(component.completedData.filter(v => v === 0).length).toBeGreaterThanOrEqual(58);
  });
});

describe('enumerateBuckets', () => {
  // Focused pure-function tests for the bucket enumerator used
  // by zero-fill. Runs in microseconds with no DOM.
  it('produces one label per minute in a 10-minute window', () => {
    const from = '2026-04-18T14:00:00Z';
    const to   = '2026-04-18T14:10:00Z';
    const out  = enumerateBuckets(from, to, 'minute');
    expect(out.length).toBe(10);
    expect(out[0]).toBe('2026-04-18T14:00:00.000Z');
    expect(out[9]).toBe('2026-04-18T14:09:00.000Z');
  });

  it('produces one label per second in a 1-minute window', () => {
    const from = '2026-04-18T14:00:00Z';
    const to   = '2026-04-18T14:01:00Z';
    expect(enumerateBuckets(from, to, 'second').length).toBe(60);
  });

  it('rounds an unaligned "from" DOWN to the bucket boundary', () => {
    const out = enumerateBuckets('2026-04-18T14:00:30.500Z', '2026-04-18T14:02:00Z', 'minute');
    // Expect buckets at 14:00 and 14:01 — 14:00:30 rounds down
    // to 14:00 so the enumeration starts there.
    expect(out[0]).toBe('2026-04-18T14:00:00.000Z');
    expect(out.length).toBe(2);
  });

  it('returns [] on malformed / inverted / equal bounds', () => {
    expect(enumerateBuckets('not-a-date', '2026-04-18T14:00:00Z', 'minute')).toEqual([]);
    expect(enumerateBuckets('2026-04-18T14:10:00Z', '2026-04-18T14:00:00Z', 'minute')).toEqual([]);
    expect(enumerateBuckets('2026-04-18T14:00:00Z', '2026-04-18T14:00:00Z', 'minute')).toEqual([]);
  });
});

describe('bucketKey', () => {
  // Normalising the backend's `hour` field to the same bucket
  // boundary we enumerate locally is what keeps the zero-fill
  // lookup working — a backend row for 14:00:00 and an
  // enumerated bucket at 14:00:00.000Z MUST hash to the same key.
  it('truncates to the matching bucket start', () => {
    expect(bucketKey('2026-04-18T14:23:45.678Z', 'hour'))
      .toBe('2026-04-18T14:00:00.000Z');
    expect(bucketKey('2026-04-18T14:23:45.678Z', 'minute'))
      .toBe('2026-04-18T14:23:00.000Z');
    expect(bucketKey('2026-04-18T14:23:45.678Z', 'second'))
      .toBe('2026-04-18T14:23:45.000Z');
  });

  it('returns the original string on malformed input', () => {
    expect(bucketKey('not-a-date', 'minute')).toBe('not-a-date');
  });
});

describe('formatBucketLabel', () => {
  it('renders second-resolution labels with hh:mm:ss', () => {
    const iso = '2026-04-18T14:32:05Z';
    const label = formatBucketLabel(iso, 'second');
    expect(label).toContain(labelPart(
      iso, { hour: '2-digit', minute: '2-digit', second: '2-digit' }, 'hour', 'second'));
  });

  it('renders minute-resolution labels with hh:mm (no seconds)', () => {
    const iso = '2026-04-18T14:32:00Z';
    const label = formatBucketLabel(iso, 'minute');
    expect(label).toContain(labelPart(
      iso, { hour: '2-digit', minute: '2-digit' }, 'hour', 'minute'));
    // A label with seconds would still contain hh:mm, so also
    // assert the hh:mm:ss form isn't there.
    expect(label).not.toContain(labelPart(
      iso, { hour: '2-digit', minute: '2-digit', second: '2-digit' }, 'hour', 'second'));
  });

  it('renders hour-resolution labels with a date prefix', () => {
    // Hour buckets can straddle midnight in a 24h window, so the
    // label has to carry a date token. The expected month-and-day
    // and time text are what the browser's own locale produces.
    const iso = '2026-04-18T14:00:00Z';
    const label = formatBucketLabel(iso, 'hour');
    expect(label).toContain(labelPart(iso, HOUR_OPTS, 'month', 'day'));
    expect(label).toContain(labelPart(iso, HOUR_OPTS, 'hour', 'minute'));
  });

  it('returns the original string on malformed input', () => {
    expect(formatBucketLabel('not-a-date', 'second')).toBe('not-a-date');
    expect(formatBucketLabel('', 'minute')).toBe('');
  });

  it('same instant renders distinctly at different resolutions', () => {
    const iso = '2026-04-18T14:32:05Z';
    // Expectation: second-label (hh:mm:ss) differs from minute
    // (hh:mm) and minute differs from hour (Apr 18 hh:mm). A
    // regression that ignored the bucket arg would collapse all
    // three to the same string.
    const sec = formatBucketLabel(iso, 'second');
    const min = formatBucketLabel(iso, 'minute');
    const hr  = formatBucketLabel(iso, 'hour');
    expect(sec).not.toBe(min);
    expect(min).not.toBe(hr);
  });
});

describe('formatHourLabel', () => {
  it('projects an ISO hour into a label that carries both date and hour', () => {
    const iso = '2026-04-18T14:00:00Z';
    const label = formatHourLabel(iso);
    // Exact format depends on the Karma host's locale, so don't
    // pin the string — just require that it's not the old buggy
    // shape (date only) by asserting BOTH the locale's month-and-day
    // *and* its time land in the output.
    expect(label).toContain(labelPart(iso, HOUR_OPTS, 'month', 'day'));
    expect(label).toContain(labelPart(iso, HOUR_OPTS, 'hour', 'minute'));
  });

  it('returns the original string when the input is unparseable', () => {
    // Shouldn't throw on malformed input — the chart might receive
    // a junk row from a misconfigured analytics backend, and the
    // panel should still render.
    expect(formatHourLabel('not-a-date')).toBe('not-a-date');
  });

  it('distinct ISO hours produce distinct labels', () => {
    expect(formatHourLabel('2026-04-18T14:00:00Z'))
      .not.toBe(formatHourLabel('2026-04-18T15:00:00Z'));
  });
});
