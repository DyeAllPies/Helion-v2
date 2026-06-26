// internal/api/handlers_analytics_federation_test.go
//
// Issue #41 — federation read endpoint. Covers the same invariants as
// the other thin analytics handlers (empty result, DB error, cursor
// pagination) plus the admin-gating that distinguishes this endpoint
// from the dashboard panel endpoints in handlers_analytics_test.go.

package api_test

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"

	"github.com/DyeAllPies/Helion-v2/internal/api"
)

func TestAnalyticsFederationExport_EmptyResult_Returns200(t *testing.T) {
	db := &mockAnalyticsDB{rows: &mockRows{}}
	srv := newAnalyticsServer(db)
	rr := doGet(t, srv, "/api/analytics/federation-export")
	if rr.Code != 200 {
		t.Fatalf("code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.FederationExportResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v (body=%s)", err, rr.Body.String())
	}
	if len(resp.Rows) != 0 {
		t.Errorf("rows: got %d, want 0", len(resp.Rows))
	}
	if resp.NextCursor != "" {
		t.Errorf("next_cursor: got %q, want empty for a short result", resp.NextCursor)
	}
}

func TestAnalyticsFederationExport_DBError_Returns500(t *testing.T) {
	db := &mockAnalyticsDB{err: errors.New("pg down")}
	srv := newAnalyticsServer(db)
	rr := doGet(t, srv, "/api/analytics/federation-export")
	if rr.Code != 500 {
		t.Errorf("code: got %d want 500", rr.Code)
	}
}

func TestAnalyticsFederationExport_InvalidCursor_Returns400(t *testing.T) {
	db := &mockAnalyticsDB{rows: &mockRows{}}
	srv := newAnalyticsServer(db)
	rr := doGet(t, srv, "/api/analytics/federation-export?cursor=not-a-timestamp")
	if rr.Code != 400 {
		t.Errorf("code: got %d want 400", rr.Code)
	}
}

func TestAnalyticsFederationExport_CursorParsed_PassedAsArg(t *testing.T) {
	db := &mockAnalyticsDB{rows: &mockRows{}}
	srv := newAnalyticsServer(db)
	cursor := "2026-01-01T00:00:00Z"
	doGet(t, srv, "/api/analytics/federation-export?cursor="+cursor)

	if !strings.Contains(db.lastSQL, "FROM job_summary") {
		t.Errorf("expected query against job_summary, got: %s", db.lastSQL)
	}
	if len(db.lastArgs) != 2 {
		t.Fatalf("expected 2 args (cursor, limit+1), got %d: %v", len(db.lastArgs), db.lastArgs)
	}
	gotCursor, ok := db.lastArgs[0].(time.Time)
	if !ok {
		t.Fatalf("first arg not a time.Time: %v", db.lastArgs[0])
	}
	if gotCursor.Format(time.RFC3339) != cursor {
		t.Errorf("cursor arg: got %s, want %s", gotCursor.Format(time.RFC3339), cursor)
	}
}

// fedExportFakeRows yields a fixed set of job_summary rows so we can
// assert the "more available" pagination branch sets next_cursor and
// truncates to the requested limit.
type fedExportFakeRows struct {
	idx  int
	rows []time.Time
}

func (r *fedExportFakeRows) Close()                                       {}
func (r *fedExportFakeRows) Err() error                                   { return nil }
func (r *fedExportFakeRows) CommandTag() pgconn.CommandTag                { return pgconn.NewCommandTag("SELECT") }
func (r *fedExportFakeRows) FieldDescriptions() []pgconn.FieldDescription { return nil }
func (r *fedExportFakeRows) Next() bool {
	r.idx++
	return r.idx <= len(r.rows)
}
func (r *fedExportFakeRows) Scan(dest ...any) error {
	submittedAt := r.rows[r.idx-1]
	*dest[0].(*string) = "job-id"
	*dest[1].(*string) = "echo hi"
	*dest[2].(*int) = 0
	*dest[3].(*string) = ""
	*dest[4].(*string) = ""
	*dest[5].(*string) = "completed"
	*dest[6].(*time.Time) = submittedAt
	// dest[7] started_at, dest[8] completed_at, dest[9] duration_ms,
	// dest[12] last_exit_code are all nullable *T fields — left nil.
	*dest[10].(*int) = 1
	*dest[11].(*string) = ""
	return nil
}
func (r *fedExportFakeRows) Values() ([]any, error) { return nil, nil }
func (r *fedExportFakeRows) RawValues() [][]byte    { return nil }
func (r *fedExportFakeRows) Conn() *pgx.Conn        { return nil }

func TestAnalyticsFederationExport_MoreAvailable_SetsNextCursor(t *testing.T) {
	base := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	rows := &fedExportFakeRows{rows: []time.Time{
		base, base.Add(time.Minute), base.Add(2 * time.Minute),
	}}
	db := &mockAnalyticsDB{rows: rows}
	srv := newAnalyticsServer(db)

	// limit=2 but the fake yields 3 rows (the handler over-fetches by
	// one to detect "more available").
	rr := doGet(t, srv, "/api/analytics/federation-export?limit=2")
	if rr.Code != 200 {
		t.Fatalf("code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.FederationExportResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if len(resp.Rows) != 2 {
		t.Errorf("rows: got %d, want 2", len(resp.Rows))
	}
	wantCursor := base.Add(time.Minute).Format(time.RFC3339Nano)
	if resp.NextCursor != wantCursor {
		t.Errorf("next_cursor: got %q, want %q", resp.NextCursor, wantCursor)
	}
}

func TestAnalyticsFederationExport_NoAuth_Returns401(t *testing.T) {
	srv, _ := newAuthServer(t)
	srv.SetAnalyticsDB(&mockAnalyticsDB{rows: &mockRows{}})
	rr := doWithToken(srv, "GET", "/api/analytics/federation-export", "", "")
	if rr.Code != 401 {
		t.Errorf("code: got %d want 401 (no auth)", rr.Code)
	}
}

func TestAnalyticsFederationExport_JobRoleToken_Returns403(t *testing.T) {
	srv, tm := newAuthServer(t)
	srv.SetAnalyticsDB(&mockAnalyticsDB{rows: &mockRows{}})
	jobTok, err := tm.GenerateToken(context.Background(), "workflow:wf-1", "job", time.Hour)
	if err != nil {
		t.Fatalf("GenerateToken(job): %v", err)
	}
	rr := doWithToken(srv, "GET", "/api/analytics/federation-export", "", jobTok)
	if rr.Code != 403 {
		t.Errorf("job-role: got %d, want 403 (not admin)", rr.Code)
	}
}
