// internal/api/handlers_secretpolicy_test.go
//
// Issue #48 — enforcement-hook tests for key-level secret ACL
// rules. These exercise the actual HTTP wiring (POST /jobs and
// POST /admin/jobs/{id}/reveal-secret going through
// checkSecretSetPolicy / secretpolicy.Check), not just the
// internal/secretpolicy package in isolation.

package api_test

import (
	"context"
	"encoding/json"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/groups"
	"github.com/DyeAllPies/Helion-v2/internal/secretpolicy"
	"net/http"
)

// newSecretPolicyServer builds a server with groups + secret
// policy wired, so set/reveal enforcement has both halves of its
// substrate (group membership and policy rules) available.
func newSecretPolicyServer(t *testing.T) (*api.Server, *auth.TokenManager, groups.Store, secretpolicy.Store, *inMemoryAuditStore) {
	t.Helper()
	store := newTokenStore()
	tm, err := auth.NewTokenManager(context.Background(), store, nil)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}
	auditStore := newAuditStore()
	auditLog := audit.NewLogger(auditStore, 0)
	srv := api.NewServer(newMockJobStore(), nil, nil, auditLog, tm, nil, nil, nil)
	gs := groups.NewMemStore()
	srv.SetGroupsStore(gs)
	sp := secretpolicy.NewMemStore()
	srv.SetSecretPolicyStore(sp)
	return srv, tm, gs, sp, auditStore
}

// findDenyEvent scans the audit store for a EventSecretPolicyDeny
// entry matching action/key, so tests can assert the denial was
// actually recorded rather than only checking the HTTP status.
func findDenyEvent(t *testing.T, auditStore *inMemoryAuditStore, action, key string) *audit.Event {
	t.Helper()
	entries, err := auditStore.Scan(context.Background(), "audit:", 0)
	if err != nil {
		t.Fatalf("scan audit store: %v", err)
	}
	for _, raw := range entries {
		var ev audit.Event
		if err := json.Unmarshal(raw, &ev); err != nil {
			continue
		}
		if ev.Type != audit.EventSecretPolicyDeny {
			continue
		}
		if a, _ := ev.Details["action"].(string); a != action {
			continue
		}
		if k, _ := ev.Details["key"].(string); k != key {
			continue
		}
		return &ev
	}
	return nil
}

func TestSecretPolicy_Set_DeniedForNonMember(t *testing.T) {
	srv, tm, _, sp, auditStore := newSecretPolicyServer(t)
	if _, err := sp.Create(context.Background(), secretpolicy.Rule{
		Action:     secretpolicy.ActionSet,
		KeyPattern: "HF_TOKEN",
		Group:      "ml-training",
		CreatedBy:  "user:admin",
	}); err != nil {
		t.Fatalf("create rule: %v", err)
	}

	userTok, err := tm.GenerateToken(context.Background(), "bob", "user", time.Minute)
	if err != nil {
		t.Fatalf("token: %v", err)
	}
	body := `{"id":"job-set-denied","command":"echo","env":{"HF_TOKEN":"x"},"secret_keys":["HF_TOKEN"]}`
	rr := doWithToken(srv, "POST", "/jobs", body, userTok)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("want 403, got %d: %s", rr.Code, rr.Body.String())
	}

	ev := findDenyEvent(t, auditStore, "set", "HF_TOKEN")
	if ev == nil {
		t.Fatal("expected a secret_policy_deny audit event for the denied set")
	}
	if ev.Actor != "user:bob" {
		t.Errorf("audit actor: want user:bob, got %q", ev.Actor)
	}
}

func TestSecretPolicy_Set_AllowedForMember(t *testing.T) {
	srv, tm, gs, sp, _ := newSecretPolicyServer(t)
	if _, err := sp.Create(context.Background(), secretpolicy.Rule{
		Action:     secretpolicy.ActionSet,
		KeyPattern: "HF_TOKEN",
		Group:      "ml-training",
		CreatedBy:  "user:admin",
	}); err != nil {
		t.Fatalf("create rule: %v", err)
	}
	if err := gs.Create(context.Background(), groups.Group{Name: "ml-training", CreatedBy: "user:admin"}); err != nil {
		t.Fatalf("create group: %v", err)
	}
	if err := gs.AddMember(context.Background(), "ml-training", "user:carol"); err != nil {
		t.Fatalf("add member: %v", err)
	}

	userTok, err := tm.GenerateToken(context.Background(), "carol", "user", time.Minute)
	if err != nil {
		t.Fatalf("token: %v", err)
	}
	body := `{"id":"job-set-allowed","command":"echo","env":{"HF_TOKEN":"x"},"secret_keys":["HF_TOKEN"]}`
	rr := doWithToken(srv, "POST", "/jobs", body, userTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("want 201, got %d: %s", rr.Code, rr.Body.String())
	}
}

func TestSecretPolicy_Set_UnrestrictedKey_StillAllowed(t *testing.T) {
	srv, tm, _, sp, _ := newSecretPolicyServer(t)
	if _, err := sp.Create(context.Background(), secretpolicy.Rule{
		Action:     secretpolicy.ActionSet,
		KeyPattern: "HF_TOKEN",
		Group:      "ml-training",
		CreatedBy:  "user:admin",
	}); err != nil {
		t.Fatalf("create rule: %v", err)
	}

	userTok, err := tm.GenerateToken(context.Background(), "dave", "user", time.Minute)
	if err != nil {
		t.Fatalf("token: %v", err)
	}
	// OTHER_KEY has no matching rule — default allow.
	body := `{"id":"job-set-unrestricted","command":"echo","env":{"OTHER_KEY":"x"},"secret_keys":["OTHER_KEY"]}`
	rr := doWithToken(srv, "POST", "/jobs", body, userTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("want 201, got %d: %s", rr.Code, rr.Body.String())
	}
}

func TestSecretPolicy_Reveal_DeniedForAdminNotInGroup(t *testing.T) {
	// reveal-secret is already admin-only at the HTTP layer; a
	// matching policy rule narrows it further to a named group —
	// this is the literal example from issue #27 ("only members
	// of sre may reveal AWS_SECRET_ACCESS_KEY"). An admin token
	// with no group membership must still be denied, or the rule
	// would be a no-op.
	srv, tm, _, sp, auditStore := newSecretPolicyServer(t)
	adminTok := adminToken(t, tm)
	submitJobWithSecret(t, srv, adminTok, "job-reveal-policy-denied", "AWS_SECRET_ACCESS_KEY", "shh")

	if _, err := sp.Create(context.Background(), secretpolicy.Rule{
		Action:     secretpolicy.ActionReveal,
		KeyPattern: "AWS_SECRET_ACCESS_KEY",
		Group:      "sre",
		CreatedBy:  "user:admin",
	}); err != nil {
		t.Fatalf("create rule: %v", err)
	}

	body := `{"key":"AWS_SECRET_ACCESS_KEY","reason":"debug"}`
	rr := doWithToken(srv, "POST", "/admin/jobs/job-reveal-policy-denied/reveal-secret", body, adminTok)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("admin not in matching group: want 403, got %d: %s", rr.Code, rr.Body.String())
	}

	ev := findDenyEvent(t, auditStore, "reveal", "AWS_SECRET_ACCESS_KEY")
	if ev == nil {
		t.Fatal("expected a secret_policy_deny audit event for the denied reveal")
	}
	if jid, _ := ev.Details["job_id"].(string); jid != "job-reveal-policy-denied" {
		t.Errorf("audit job_id: want job-reveal-policy-denied, got %v", ev.Details["job_id"])
	}
}

func TestSecretPolicy_Reveal_AllowedForAdminInGroup(t *testing.T) {
	srv, tm, gs, sp, _ := newSecretPolicyServer(t)
	adminTok := adminToken(t, tm)
	submitJobWithSecret(t, srv, adminTok, "job-reveal-policy-allowed", "AWS_SECRET_ACCESS_KEY", "shh")

	if _, err := sp.Create(context.Background(), secretpolicy.Rule{
		Action:     secretpolicy.ActionReveal,
		KeyPattern: "AWS_SECRET_ACCESS_KEY",
		Group:      "sre",
		CreatedBy:  "user:admin",
	}); err != nil {
		t.Fatalf("create rule: %v", err)
	}
	if err := gs.Create(context.Background(), groups.Group{Name: "sre", CreatedBy: "user:admin"}); err != nil {
		t.Fatalf("create group: %v", err)
	}
	// The admin token's subject is "root" — see adminToken helper.
	if err := gs.AddMember(context.Background(), "sre", "user:root"); err != nil {
		t.Fatalf("add member: %v", err)
	}

	body := `{"key":"AWS_SECRET_ACCESS_KEY","reason":"debug"}`
	rr := doWithToken(srv, "POST", "/admin/jobs/job-reveal-policy-allowed/reveal-secret", body, adminTok)
	if rr.Code != http.StatusOK {
		t.Fatalf("admin in matching group: want 200, got %d: %s", rr.Code, rr.Body.String())
	}
}

func TestSecretPolicy_Reveal_NonAdminWithMatchingRule(t *testing.T) {
	// reveal-secret is admin-only at the HTTP layer regardless of
	// secret-policy rules — a non-admin gets 403 from
	// adminMiddleware before secretpolicy.Check ever runs.
	srv, tm, _, sp, _ := newSecretPolicyServer(t)
	adminTok := adminToken(t, tm)
	submitJobWithSecret(t, srv, adminTok, "job-reveal-nonadmin-policy", "HF_TOKEN", "x")
	if _, err := sp.Create(context.Background(), secretpolicy.Rule{
		Action:     secretpolicy.ActionReveal,
		KeyPattern: "HF_TOKEN",
		Group:      "ml-training",
		CreatedBy:  "user:admin",
	}); err != nil {
		t.Fatalf("create rule: %v", err)
	}

	userTok, err := tm.GenerateToken(context.Background(), "erin", "user", time.Minute)
	if err != nil {
		t.Fatalf("token: %v", err)
	}
	body := `{"key":"HF_TOKEN","reason":"debug"}`
	rr := doWithToken(srv, "POST", "/admin/jobs/job-reveal-nonadmin-policy/reveal-secret", body, userTok)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("non-admin: want 403, got %d: %s", rr.Code, rr.Body.String())
	}
}

// ── Admin CRUD ──────────────────────────────────────────────

func TestSecretPolicy_AdminCRUD(t *testing.T) {
	srv, tm, _, _, _ := newSecretPolicyServer(t)
	adminTok := adminToken(t, tm)

	createBody := `{"action":"set","key_pattern":"HF_TOKEN","group":"ml-training"}`
	rr := doWithToken(srv, "POST", "/admin/secret-policies", createBody, adminTok)
	if rr.Code != http.StatusCreated {
		t.Fatalf("create: want 201, got %d: %s", rr.Code, rr.Body.String())
	}
	var created api.SecretPolicyResponse
	if err := json.NewDecoder(rr.Body).Decode(&created); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if created.ID == "" {
		t.Fatal("create did not return an ID")
	}

	rr = doWithToken(srv, "GET", "/admin/secret-policies", "", adminTok)
	if rr.Code != http.StatusOK {
		t.Fatalf("list: want 200, got %d: %s", rr.Code, rr.Body.String())
	}
	var list api.SecretPolicyListResponse
	if err := json.NewDecoder(rr.Body).Decode(&list); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if list.Total != 1 {
		t.Fatalf("list: want 1 rule, got %d", list.Total)
	}

	rr = doWithToken(srv, "DELETE", "/admin/secret-policies/"+created.ID, "", adminTok)
	if rr.Code != http.StatusNoContent {
		t.Fatalf("delete: want 204, got %d: %s", rr.Code, rr.Body.String())
	}

	rr = doWithToken(srv, "DELETE", "/admin/secret-policies/"+created.ID, "", adminTok)
	if rr.Code != http.StatusNotFound {
		t.Fatalf("delete again: want 404, got %d: %s", rr.Code, rr.Body.String())
	}
}

func TestSecretPolicy_NotConfigured_404(t *testing.T) {
	store := newTokenStore()
	tm, err := auth.NewTokenManager(context.Background(), store, nil)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}
	auditLog := audit.NewLogger(newAuditStore(), 0)
	srv := api.NewServer(newMockJobStore(), nil, nil, auditLog, tm, nil, nil, nil)
	adminTok := adminToken(t, tm)

	rr := doWithToken(srv, "GET", "/admin/secret-policies", "", adminTok)
	if rr.Code != http.StatusNotFound {
		t.Fatalf("want 404 when unconfigured, got %d: %s", rr.Code, rr.Body.String())
	}
}
