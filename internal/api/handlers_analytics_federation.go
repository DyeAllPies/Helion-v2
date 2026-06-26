// internal/api/handlers_analytics_federation.go
//
// Issue #41 — federation read endpoint (part 1 of the #29 federated-
// analytics breakdown). Exposes this coordinator's own job_summary rows
// for an external aggregator to pull. Purely a read of local rows: no
// cross-cluster aggregation happens here (that's #42's job once it
// exists), and there is no cluster-filtering UI yet (that's #43's job).
//
//   GET /api/analytics/federation-export
//
// Admin-gated (authMiddleware + adminMiddleware) — this endpoint hands a
// raw, unaggregated row dump to whatever calls it, which is more
// sensitive than the dashboard's bucketed/percentile analytics views, so
// it doesn't ride the regular analyticsPreflight (rate limit + plain
// audit) used by those.
//
// Cursor-based pagination keeps a coordinator with a large job_summary
// table from having to answer in one unbounded response: the cursor is
// the `submitted_at` of the last row returned, and the next call passes
// it back via `?cursor=`. Rows are ordered ascending by submitted_at so
// repeated calls walk the table forward in a stable order even as new
// rows are appended.

package api

import (
	"net/http"
	"strconv"
	"time"
)

// FederationExportRow is one job_summary row as handed to an external
// aggregator. Field names mirror job_summary's columns directly — no
// renaming/reshaping, since this endpoint's whole job is "expose my own
// rows" verbatim.
type FederationExportRow struct {
	JobID        string     `json:"job_id"`
	Command      string     `json:"command,omitempty"`
	Priority     int        `json:"priority"`
	WorkflowID   string     `json:"workflow_id,omitempty"`
	NodeID       string     `json:"node_id,omitempty"`
	FinalStatus  string     `json:"final_status,omitempty"`
	SubmittedAt  time.Time  `json:"submitted_at"`
	StartedAt    *time.Time `json:"started_at,omitempty"`
	CompletedAt  *time.Time `json:"completed_at,omitempty"`
	DurationMs   *int64     `json:"duration_ms,omitempty"`
	Attempts     int        `json:"attempts"`
	LastError    string     `json:"last_error,omitempty"`
	LastExitCode *int       `json:"last_exit_code,omitempty"`
}

// FederationExportResponse pages job_summary rows ascending by
// submitted_at. `next_cursor` is set whenever more rows are available —
// the caller passes it back as `?cursor=` to fetch the next page.
type FederationExportResponse struct {
	Rows       []FederationExportRow `json:"rows"`
	Total      int                   `json:"total"`
	NextCursor string                `json:"next_cursor,omitempty"`
}

func (s *Server) handleAnalyticsFederationExport(w http.ResponseWriter, r *http.Request) {
	actor := actorFromContext(r.Context())
	if !s.analyticsQueryAllow(actor) {
		writeError(w, http.StatusTooManyRequests, "analytics query rate limit exceeded")
		return
	}

	limit := parseLimit(r, 100, analyticsMaxLimit)

	var cursor time.Time
	if v := r.URL.Query().Get("cursor"); v != "" {
		t, err := time.Parse(time.RFC3339Nano, v)
		if err != nil {
			writeError(w, http.StatusBadRequest, "invalid 'cursor': must be RFC3339Nano")
			return
		}
		cursor = t
	}

	if s.audit != nil {
		if aerr := s.audit.Log(r.Context(), "analytics.federation_export", actor, map[string]interface{}{
			"cursor": cursor.Format(time.RFC3339Nano),
			"limit":  strconv.Itoa(limit),
		}); aerr != nil {
			logAuditErr(false, "analytics.federation_export", aerr)
		}
	}

	rows, err := s.analyticsDB.Query(r.Context(), `
		SELECT job_id, COALESCE(command, ''), COALESCE(priority, 0),
		       COALESCE(workflow_id, ''), COALESCE(node_id, ''),
		       COALESCE(final_status, ''), submitted_at, started_at,
		       completed_at, duration_ms, attempts,
		       COALESCE(last_error, ''), last_exit_code
		  FROM job_summary
		 WHERE submitted_at > $1
		 ORDER BY submitted_at ASC
		 LIMIT $2
	`, cursor, limit+1)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "internal error")
		return
	}
	defer rows.Close()

	var out []FederationExportRow
	for rows.Next() {
		var row FederationExportRow
		if err := rows.Scan(&row.JobID, &row.Command, &row.Priority,
			&row.WorkflowID, &row.NodeID, &row.FinalStatus, &row.SubmittedAt,
			&row.StartedAt, &row.CompletedAt, &row.DurationMs, &row.Attempts,
			&row.LastError, &row.LastExitCode); err != nil {
			writeError(w, http.StatusInternalServerError, "scan failed")
			return
		}
		out = append(out, row)
	}
	if err := rows.Err(); err != nil {
		writeError(w, http.StatusInternalServerError, "row iter failed")
		return
	}

	resp := FederationExportResponse{Rows: out, Total: len(out)}
	if len(out) > limit {
		resp.Rows = out[:limit]
		resp.Total = limit
		resp.NextCursor = resp.Rows[limit-1].SubmittedAt.Format(time.RFC3339Nano)
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleAnalyticsFederationExport", resp)
}
