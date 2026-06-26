package metrics_test

import (
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/metrics"
)

func TestEventCounters_ExposedOnScrape(t *testing.T) {
	jobs := &mockJobCounter{byStatus: map[string]int{}, total: 0}
	nodes := &mockNodeCounter{}

	metrics.IncAuthFail("missing_token")
	metrics.IncSubmissionRejected("job")

	_, handler := metrics.NewRegistry(jobs, nodes, nil, nil, nil)
	req := httptest.NewRequest("GET", "/metrics", nil)
	rr := httptest.NewRecorder()
	handler.ServeHTTP(rr, req)

	body := rr.Body.String()
	if !strings.Contains(body, `helion_auth_fail_total{reason="missing_token"}`) {
		t.Errorf("expected helion_auth_fail_total with reason label, body: %s", body)
	}
	if !strings.Contains(body, `helion_submission_rejected_total{kind="job"}`) {
		t.Errorf("expected helion_submission_rejected_total with kind label, body: %s", body)
	}
}
