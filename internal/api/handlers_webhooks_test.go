// internal/api/handlers_webhooks_test.go
//
// Issue #9 — HTTP-layer tests for webhook registration: admin-only
// access, secret never echoed back, and basic CRUD.

package api_test

import (
	"context"
	"encoding/json"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/cluster"
	"github.com/DyeAllPies/Helion-v2/internal/webhooks"
)

func webhookFixture(t *testing.T) (*api.Server, *auth.TokenManager) {
	t.Helper()
	store := newTokenStore()
	tmgr, err := auth.NewTokenManager(context.Background(), store, nil)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}
	aStore := newAuditStore()
	aLog := audit.NewLogger(aStore, 0)

	cs := cluster.NewJobStore(cluster.NewMemJobPersister(), nil)
	adapter := api.NewJobStoreAdapter(cs)
	s := api.NewServer(adapter, nil, nil, aLog, tmgr, nil, nil, nil)

	s.SetWebhooksStore(webhooks.NewMemStore())
	return s, tmgr
}

func tokenForWebhooks(t *testing.T, tm *auth.TokenManager, subject, role string) string {
	t.Helper()
	tok, err := tm.GenerateToken(context.Background(), subject, role, time.Minute)
	if err != nil {
		t.Fatalf("GenerateToken %s/%s: %v", subject, role, err)
	}
	return tok
}

func TestWebhooks_AdminCanCreateListDelete(t *testing.T) {
	srv, tm := webhookFixture(t)
	adminTok := tokenForWebhooks(t, tm, "root", "admin")

	rr := doWithToken(srv, "POST", "/webhooks", `{
		"url":"https://example.com/hook",
		"topics":["job.completed"],
		"secret":"s3cret"
	}`, adminTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("create: %d %s", rr.Code, rr.Body.String())
	}
	var created api.WebhookResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &created); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if created.ID == "" {
		t.Fatal("expected non-empty ID")
	}
	// Secret must never be present in the response body.
	if strings.Contains(rr.Body.String(), "s3cret") {
		t.Error("response leaked the webhook secret")
	}

	rr = doWithToken(srv, "GET", "/webhooks", "", adminTok)
	if rr.Code != http.StatusOK {
		t.Fatalf("list: %d %s", rr.Code, rr.Body.String())
	}
	var listResp api.WebhookListResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &listResp); err != nil {
		t.Fatalf("unmarshal list: %v", err)
	}
	if listResp.Total != 1 {
		t.Fatalf("Total = %d, want 1", listResp.Total)
	}

	rr = doWithToken(srv, "DELETE", "/webhooks/"+created.ID, "", adminTok)
	if rr.Code != http.StatusNoContent {
		t.Fatalf("delete: %d %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "GET", "/webhooks", "", adminTok)
	if err := json.Unmarshal(rr.Body.Bytes(), &listResp); err != nil {
		t.Fatalf("unmarshal list after delete: %v", err)
	}
	if listResp.Total != 0 {
		t.Errorf("Total after delete = %d, want 0", listResp.Total)
	}
}

func TestWebhooks_NonAdminForbidden(t *testing.T) {
	srv, tm := webhookFixture(t)
	userTok := tokenForWebhooks(t, tm, "alice", "user")

	rr := doWithToken(srv, "POST", "/webhooks", `{
		"url":"https://example.com/hook",
		"topics":["job.completed"],
		"secret":"s3cret"
	}`, userTok)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for non-admin, got %d %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "GET", "/webhooks", "", userTok)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("expected 403 for non-admin list, got %d %s", rr.Code, rr.Body.String())
	}
}

func TestWebhooks_InvalidURLRejected(t *testing.T) {
	srv, tm := webhookFixture(t)
	adminTok := tokenForWebhooks(t, tm, "root", "admin")

	rr := doWithToken(srv, "POST", "/webhooks", `{
		"url":"not-a-url",
		"topics":["job.completed"],
		"secret":"s3cret"
	}`, adminTok)
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("expected 400 for invalid url, got %d %s", rr.Code, rr.Body.String())
	}
}

func TestWebhooks_DeleteUnknownReturns404(t *testing.T) {
	srv, tm := webhookFixture(t)
	adminTok := tokenForWebhooks(t, tm, "root", "admin")

	rr := doWithToken(srv, "DELETE", "/webhooks/does-not-exist", "", adminTok)
	if rr.Code != http.StatusNotFound {
		t.Fatalf("expected 404, got %d %s", rr.Code, rr.Body.String())
	}
}
