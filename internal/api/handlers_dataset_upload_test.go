// internal/api/handlers_dataset_upload_test.go
//
// Issue #44 — signed-URL dataset upload endpoint. Covers both backend
// shapes (S3 presign vs. local-proxy token), the artifact-store-not-
// configured guard, request validation, auth gating, and the
// proxy-PUT round trip including single-use token redemption.

package api_test

import (
	"context"
	"encoding/json"
	"io"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/artifacts"
)

// ── fake presigning store (s3-shaped backend) ───────────────────────────────

type fakePresignStore struct {
	objects map[string][]byte
}

func newFakePresignStore() *fakePresignStore {
	return &fakePresignStore{objects: map[string][]byte{}}
}

func (f *fakePresignStore) Put(_ context.Context, key string, r io.Reader, _ int64) (artifacts.URI, error) {
	b, err := io.ReadAll(r)
	if err != nil {
		return "", err
	}
	f.objects[key] = b
	return artifacts.URI("fake://" + key), nil
}
func (f *fakePresignStore) Get(_ context.Context, uri artifacts.URI) (io.ReadCloser, error) {
	return io.NopCloser(strings.NewReader(string(f.objects[strings.TrimPrefix(string(uri), "fake://")]))), nil
}
func (f *fakePresignStore) Stat(context.Context, artifacts.URI) (artifacts.Metadata, error) {
	return artifacts.Metadata{}, nil
}
func (f *fakePresignStore) Delete(context.Context, artifacts.URI) error { return nil }
func (f *fakePresignStore) PresignPut(_ context.Context, key string, ttl time.Duration) (string, error) {
	return "https://example-s3.test/bucket/" + key + "?ttl=" + ttl.String(), nil
}
func (f *fakePresignStore) URIForKey(key string) (artifacts.URI, error) {
	return artifacts.URI("s3://bucket/" + key), nil
}

// ── helpers ──────────────────────────────────────────────────────────────────

func newArtifactUploadServer(t *testing.T, store artifacts.Store) (*api.Server, string) {
	t.Helper()
	srv, tm := newAuthServer(t)
	uploadTokens := newTokenStore()
	srv.SetArtifactStore(store, uploadTokens)
	tok, err := tm.GenerateToken(context.Background(), "alice", "user", time.Hour)
	if err != nil {
		t.Fatalf("GenerateToken: %v", err)
	}
	return srv, tok
}

// ── tests ────────────────────────────────────────────────────────────────────

func TestDatasetUploadURL_NotConfigured_Returns404(t *testing.T) {
	srv, tm := newAuthServer(t)
	tok := adminToken(t, tm)
	body := `{"name":"foo","version":"1"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", body, tok)
	if rr.Code != 404 {
		t.Fatalf("code: got %d want 404. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetUploadURL_NoAuth_Returns401(t *testing.T) {
	srv, _ := newArtifactUploadServer(t, newFakePresignStore())
	body := `{"name":"foo","version":"1"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", body, "")
	if rr.Code != 401 {
		t.Fatalf("code: got %d want 401. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetUploadURL_InvalidName_Returns400(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakePresignStore())
	body := `{"name":"Bad Name!","version":"1"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", body, tok)
	if rr.Code != 400 {
		t.Fatalf("code: got %d want 400. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetUploadURL_MissingVersion_Returns400(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakePresignStore())
	body := `{"name":"foo"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", body, tok)
	if rr.Code != 400 {
		t.Fatalf("code: got %d want 400. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetUploadURL_S3Backend_ReturnsPresignedURL(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakePresignStore())
	body := `{"name":"foo","version":"1"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", body, tok)
	if rr.Code != 200 {
		t.Fatalf("code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetUploadURLResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if resp.Method != "PUT" {
		t.Errorf("method: got %q want PUT", resp.Method)
	}
	if !strings.Contains(resp.URL, "example-s3.test") {
		t.Errorf("url: got %q, want a presigned s3 url", resp.URL)
	}
	if resp.URI != "s3://bucket/datasets/foo/1/upload" {
		t.Errorf("uri: got %q, want the server-computed s3 uri", resp.URI)
	}
	if resp.ExpiresAt.Before(time.Now()) {
		t.Errorf("expires_at: got %v, want in the future", resp.ExpiresAt)
	}
}

func TestDatasetUploadURL_LocalBackend_ReturnsProxyURL(t *testing.T) {
	dir := t.TempDir()
	store, err := artifacts.NewLocalStore(dir)
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, tok := newArtifactUploadServer(t, store)
	body := `{"name":"foo","version":"1"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", body, tok)
	if rr.Code != 200 {
		t.Fatalf("code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetUploadURLResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if !strings.HasPrefix(resp.URL, "/api/datasets/upload-proxy?token=") {
		t.Errorf("url: got %q, want a proxy url", resp.URL)
	}
	if resp.URI != "" {
		t.Errorf("uri: got %q, want empty for the proxy flow (uri only known once the PUT completes)", resp.URI)
	}
}

func TestDatasetUploadProxy_RoundTrip(t *testing.T) {
	dir := t.TempDir()
	store, err := artifacts.NewLocalStore(dir)
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, tok := newArtifactUploadServer(t, store)

	urlBody := `{"name":"foo","version":"1"}`
	rr := doWithToken(srv, "POST", "/api/datasets/upload-url", urlBody, tok)
	if rr.Code != 200 {
		t.Fatalf("upload-url code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetUploadURLResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	u, err := url.Parse(resp.URL)
	if err != nil {
		t.Fatalf("parse proxy url: %v", err)
	}

	putRR := do(srv, "PUT", u.String(), "hello dataset bytes")
	if putRR.Code != 200 {
		t.Fatalf("proxy PUT code: got %d want 200. body=%s", putRR.Code, putRR.Body.String())
	}
	var putResp map[string]string
	if err := json.Unmarshal(putRR.Body.Bytes(), &putResp); err != nil {
		t.Fatalf("unmarshal put resp: %v", err)
	}
	if putResp["uri"] == "" {
		t.Errorf("expected non-empty uri in proxy PUT response")
	}

	// Single-use: a second PUT with the same token must fail.
	secondRR := do(srv, "PUT", u.String(), "more bytes")
	if secondRR.Code != 401 {
		t.Errorf("second PUT code: got %d want 401 (token must be single-use)", secondRR.Code)
	}
}

func TestDatasetUploadProxy_MissingToken_Returns400(t *testing.T) {
	dir := t.TempDir()
	store, err := artifacts.NewLocalStore(dir)
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, _ := newArtifactUploadServer(t, store)
	rr := do(srv, "PUT", "/api/datasets/upload-proxy", "bytes")
	if rr.Code != 400 {
		t.Fatalf("code: got %d want 400. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetUploadProxy_InvalidToken_Returns401(t *testing.T) {
	dir := t.TempDir()
	store, err := artifacts.NewLocalStore(dir)
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, _ := newArtifactUploadServer(t, store)
	rr := do(srv, "PUT", "/api/datasets/upload-proxy?token=not-a-real-token", "bytes")
	if rr.Code != 401 {
		t.Fatalf("code: got %d want 401. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetUploadProxy_NotConfigured_Returns404(t *testing.T) {
	srv, tm := newAuthServer(t)
	_ = tm
	rr := do(srv, "PUT", "/api/datasets/upload-proxy?token=x", "bytes")
	if rr.Code != 404 {
		t.Fatalf("code: got %d want 404. body=%s", rr.Code, rr.Body.String())
	}
}
