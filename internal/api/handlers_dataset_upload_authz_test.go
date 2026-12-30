// internal/api/handlers_dataset_upload_authz_test.go
//
// Who gets a dataset upload link (#288): the two link-issuing routes refuse
// job and node tokens before anything is minted, and still serve users and
// admins.

package api_test

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/artifacts"
	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
)

func newUploadAuthzServer(t *testing.T, store artifacts.Store) (*api.Server, *auth.TokenManager, *inMemoryTokenStore, *inMemoryAuditStore) {
	t.Helper()
	tm, err := auth.NewTokenManager(context.Background(), newTokenStore(), nil)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}
	auditStore := newAuditStore()
	srv := api.NewServer(newMockJobStore(), nil, nil, audit.NewLogger(auditStore, 0), tm, nil, nil, nil)
	uploadTokens := newTokenStore()
	srv.SetArtifactStore(store, uploadTokens)
	return srv, tm, uploadTokens, auditStore
}

func newUploadAuthzLocalStore(t *testing.T) artifacts.Store {
	t.Helper()
	store, err := artifacts.NewLocalStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	return store
}

func postUploadLink(srv *api.Server, path, token, body string) *httptest.ResponseRecorder {
	rr := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPost, path, strings.NewReader(body))
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Content-Type", "application/json")
	srv.Handler().ServeHTTP(rr, req)
	return rr
}

func uploadAuditRows(t *testing.T, store *inMemoryAuditStore, eventType string) []audit.Event {
	t.Helper()
	raws, err := store.Scan(context.Background(), "audit:", 1000)
	if err != nil {
		t.Fatalf("scan: %v", err)
	}
	var rows []audit.Event
	for _, raw := range raws {
		var ev audit.Event
		if err := json.Unmarshal(raw, &ev); err != nil {
			t.Fatalf("decode audit row: %v", err)
		}
		if ev.Type == eventType {
			rows = append(rows, ev)
		}
	}
	return rows
}

// assertUploadRefused reports every broken promise of a refusal, not just the
// first: status and code, nothing minted, one deny row, no issuance row.
func assertUploadRefused(t *testing.T, rr *httptest.ResponseRecorder, code, issuedEvent string,
	uploadTokens *inMemoryTokenStore, auditStore *inMemoryAuditStore) {
	t.Helper()
	if rr.Code != http.StatusForbidden {
		t.Errorf("status = %d, want 403; body=%s", rr.Code, rr.Body.String())
	}
	var body api.ForbiddenResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &body); err != nil || body.Code != code {
		t.Errorf("code = %q (err %v), want %q", body.Code, err, code)
	}
	if len(uploadTokens.data) != 0 {
		t.Errorf("upload token store holds %d records, want none", len(uploadTokens.data))
	}
	denies := uploadAuditRows(t, auditStore, audit.EventAuthzDeny)
	if len(denies) != 1 {
		t.Errorf("authz_deny rows = %d, want 1", len(denies))
	} else {
		for key, want := range map[string]string{
			"code": code, "action": "write", "resource_kind": "dataset", "resource_id": "foo/1",
		} {
			if got := denies[0].Details[key]; got != want {
				t.Errorf("deny %s = %v, want %q", key, got, want)
			}
		}
	}
	if n := len(uploadAuditRows(t, auditStore, issuedEvent)); n != 0 {
		t.Errorf("%s rows = %d, want none", issuedEvent, n)
	}
}

func testUploadURLRefused(t *testing.T, subject, role, code string) {
	t.Helper()
	srv, tm, uploadTokens, auditStore := newUploadAuthzServer(t, newUploadAuthzLocalStore(t))
	rr := postUploadLink(srv, "/api/datasets/upload-url", tokenFor(t, tm, subject, role),
		`{"name":"foo","version":"1"}`)
	assertUploadRefused(t, rr, code, "datasets.upload_url_issued", uploadTokens, auditStore)
}

func testUploadURLAllowed(t *testing.T, subject, role string) {
	t.Helper()
	srv, tm, _, auditStore := newUploadAuthzServer(t, newUploadAuthzLocalStore(t))
	rr := postUploadLink(srv, "/api/datasets/upload-url", tokenFor(t, tm, subject, role),
		`{"name":"foo","version":"1"}`)
	if rr.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetUploadURLResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil || resp.URL == "" {
		t.Fatalf("no upload URL (err %v); body=%s", err, rr.Body.String())
	}
	if n := len(uploadAuditRows(t, auditStore, audit.EventAuthzDeny)); n != 0 {
		t.Fatalf("authz_deny rows = %d, want none", n)
	}
}

func testUploadInitRefused(t *testing.T, subject, role, code string) {
	t.Helper()
	store := newFakeMultipartS3Store()
	srv, tm, uploadTokens, auditStore := newUploadAuthzServer(t, store)
	rr := postUploadLink(srv, "/api/datasets/multipart-init", tokenFor(t, tm, subject, role),
		`{"name":"foo","version":"1","parts":2}`)
	assertUploadRefused(t, rr, code, "datasets.multipart_init", uploadTokens, auditStore)
	if store.nextID != 0 {
		t.Errorf("multipart uploads created = %d, want none", store.nextID)
	}
}

func testUploadInitAllowed(t *testing.T, subject, role string) {
	t.Helper()
	srv, tm, _, auditStore := newUploadAuthzServer(t, newFakeMultipartS3Store())
	rr := postUploadLink(srv, "/api/datasets/multipart-init", tokenFor(t, tm, subject, role),
		`{"name":"foo","version":"1","parts":2}`)
	if rr.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil || resp.Token == "" || len(resp.Parts) != 2 {
		t.Fatalf("want a token and 2 parts (err %v); body=%s", err, rr.Body.String())
	}
	if n := len(uploadAuditRows(t, auditStore, audit.EventAuthzDeny)); n != 0 {
		t.Fatalf("authz_deny rows = %d, want none", n)
	}
}

func TestDatasetUploadAuthz_URL_Job(t *testing.T) {
	testUploadURLRefused(t, "workflow:wf-1", "job", "job_scope_mismatch")
}

func TestDatasetUploadAuthz_URL_Node(t *testing.T) {
	testUploadURLRefused(t, "node-1", "node", "node_not_allowed")
}

func TestDatasetUploadAuthz_URL_User(t *testing.T) {
	testUploadURLAllowed(t, "alice", "user")
}

func TestDatasetUploadAuthz_URL_Admin(t *testing.T) {
	testUploadURLAllowed(t, "root", "admin")
}

func TestDatasetUploadAuthz_Init_Job(t *testing.T) {
	testUploadInitRefused(t, "workflow:wf-1", "job", "job_scope_mismatch")
}

func TestDatasetUploadAuthz_Init_Node(t *testing.T) {
	testUploadInitRefused(t, "node-1", "node", "node_not_allowed")
}

func TestDatasetUploadAuthz_Init_User(t *testing.T) {
	testUploadInitAllowed(t, "alice", "user")
}

func TestDatasetUploadAuthz_Init_Admin(t *testing.T) {
	testUploadInitAllowed(t, "root", "admin")
}
