// internal/api/handlers_dataset_multipart_test.go
//
// Issue #45 — multipart dataset upload. Covers both backend shapes
// (S3-style presigned part URLs vs. local-proxy per-part tokens), the
// not-supported / not-configured guards, request validation, and full
// round trips through init -> part PUT(s) -> complete, plus abort.

package api_test

import (
	"context"
	"encoding/json"
	"io"
	"net/url"
	"sort"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/artifacts"
)

// ── fake S3-shaped multipart store ──────────────────────────────────────────

// fakeMultipartS3Store implements artifacts.Store + Presigner +
// Multiparter + PartPresigner, standing in for S3Store's shape without
// pulling in minio.
type fakeMultipartS3Store struct {
	mu      sync.Mutex
	objects map[string][]byte
	uploads map[string]map[int][]byte
	nextID  int
}

func newFakeMultipartS3Store() *fakeMultipartS3Store {
	return &fakeMultipartS3Store{objects: map[string][]byte{}, uploads: map[string]map[int][]byte{}}
}

func (f *fakeMultipartS3Store) Put(_ context.Context, key string, r io.Reader, _ int64) (artifacts.URI, error) {
	b, err := io.ReadAll(r)
	if err != nil {
		return "", err
	}
	f.mu.Lock()
	f.objects[key] = b
	f.mu.Unlock()
	return artifacts.URI("fake://" + key), nil
}
func (f *fakeMultipartS3Store) Get(_ context.Context, uri artifacts.URI) (io.ReadCloser, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return io.NopCloser(strings.NewReader(string(f.objects[strings.TrimPrefix(string(uri), "fake://")]))), nil
}
func (f *fakeMultipartS3Store) Stat(context.Context, artifacts.URI) (artifacts.Metadata, error) {
	return artifacts.Metadata{}, nil
}
func (f *fakeMultipartS3Store) Delete(context.Context, artifacts.URI) error { return nil }
func (f *fakeMultipartS3Store) PresignPut(_ context.Context, key string, ttl time.Duration) (string, error) {
	return "https://example-s3.test/bucket/" + key + "?ttl=" + ttl.String(), nil
}

func (f *fakeMultipartS3Store) CreateMultipartUpload(_ context.Context, key string) (string, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.nextID++
	id := "upload-" + time.Now().Format("150405.000000") + "-" + key
	f.uploads[id] = map[int][]byte{}
	return id, nil
}
func (f *fakeMultipartS3Store) PresignUploadPart(_ context.Context, key, uploadID string, partNumber int, ttl time.Duration) (string, error) {
	return "https://example-s3.test/bucket/" + key + "?partNumber=" + strconv.Itoa(partNumber) + "&uploadId=" + uploadID, nil
}
func (f *fakeMultipartS3Store) CompleteMultipartUpload(_ context.Context, key, uploadID string, parts []artifacts.CompletedPart) (artifacts.URI, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	byPart, ok := f.uploads[uploadID]
	if !ok {
		return "", artifacts.ErrNotFound
	}
	sorted := append([]artifacts.CompletedPart(nil), parts...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].PartNumber < sorted[j].PartNumber })
	var out []byte
	for _, p := range sorted {
		out = append(out, byPart[p.PartNumber]...)
	}
	f.objects[key] = out
	delete(f.uploads, uploadID)
	return artifacts.URI("fake://" + key), nil
}
func (f *fakeMultipartS3Store) AbortMultipartUpload(_ context.Context, key, uploadID string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, ok := f.uploads[uploadID]; !ok {
		return artifacts.ErrNotFound
	}
	delete(f.uploads, uploadID)
	return nil
}

// putPart is a test-only helper standing in for the direct-to-S3 PUT a
// real client would make against the presigned part URL.
func (f *fakeMultipartS3Store) putPart(uploadID string, partNumber int, data []byte) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.uploads[uploadID][partNumber] = data
}

// ── tests: init ──────────────────────────────────────────────────────────────

func TestDatasetMultipartInit_NotConfigured_Returns404(t *testing.T) {
	srv, tm := newAuthServer(t)
	tok := adminToken(t, tm)
	rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	if rr.Code != 404 {
		t.Fatalf("code: got %d want 404. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetMultipartInit_BackendNotSupported_Returns404(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakePresignStore())
	rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	if rr.Code != 404 {
		t.Fatalf("code: got %d want 404. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetMultipartInit_NoAuth_Returns401(t *testing.T) {
	srv, _ := newArtifactUploadServer(t, newFakeMultipartS3Store())
	rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, "")
	if rr.Code != 401 {
		t.Fatalf("code: got %d want 401. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetMultipartInit_InvalidPartsCount_Returns400(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakeMultipartS3Store())
	for _, body := range []string{
		`{"name":"foo","version":"1","parts":1}`,
		`{"name":"foo","version":"1","parts":0}`,
		`{"name":"foo","version":"1","parts":-1}`,
		`{"name":"foo","version":"1","parts":10001}`,
	} {
		rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", body, tok)
		if rr.Code != 400 {
			t.Errorf("body=%s: code: got %d want 400. resp=%s", body, rr.Code, rr.Body.String())
		}
	}
}

func TestDatasetMultipartInit_InvalidName_Returns400(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakeMultipartS3Store())
	rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"Bad Name!","version":"1","parts":2}`, tok)
	if rr.Code != 400 {
		t.Fatalf("code: got %d want 400. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetMultipartInit_S3Backend_ReturnsPresignedPartURLs(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakeMultipartS3Store())
	rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":3}`, tok)
	if rr.Code != 200 {
		t.Fatalf("code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if resp.Token == "" {
		t.Fatal("expected non-empty session token")
	}
	if len(resp.Parts) != 3 {
		t.Fatalf("parts: got %d want 3", len(resp.Parts))
	}
	for i, p := range resp.Parts {
		if p.PartNumber != i+1 {
			t.Errorf("part %d: PartNumber=%d", i, p.PartNumber)
		}
		if !strings.Contains(p.URL, "example-s3.test") || !strings.Contains(p.URL, "partNumber=") {
			t.Errorf("part %d: url=%q, want a presigned s3 part url", i, p.URL)
		}
	}
}

func TestDatasetMultipartInit_LocalBackend_ReturnsProxyPartURLs(t *testing.T) {
	store, err := artifacts.NewLocalStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, tok := newArtifactUploadServer(t, store)
	rr := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	if rr.Code != 200 {
		t.Fatalf("code: got %d want 200. body=%s", rr.Code, rr.Body.String())
	}
	var resp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(rr.Body.Bytes(), &resp); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	for i, p := range resp.Parts {
		if !strings.HasPrefix(p.URL, "/api/datasets/multipart-part?token=") {
			t.Errorf("part %d: url=%q, want a proxy url", i, p.URL)
		}
	}
}

// ── tests: local-backend full round trip ────────────────────────────────────

func TestDatasetMultipart_LocalBackend_RoundTrip(t *testing.T) {
	store, err := artifacts.NewLocalStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, tok := newArtifactUploadServer(t, store)

	initRR := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	if initRR.Code != 200 {
		t.Fatalf("init code: got %d want 200. body=%s", initRR.Code, initRR.Body.String())
	}
	var initResp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(initRR.Body.Bytes(), &initResp); err != nil {
		t.Fatalf("unmarshal init: %v", err)
	}

	var tags []api.DatasetMultipartPartTag
	bodies := []string{"hello ", "multipart"}
	for i, p := range initResp.Parts {
		u, err := url.Parse(p.URL)
		if err != nil {
			t.Fatalf("parse part url: %v", err)
		}
		putRR := do(srv, "PUT", u.String(), bodies[i])
		if putRR.Code != 200 {
			t.Fatalf("part %d PUT code: got %d want 200. body=%s", i, putRR.Code, putRR.Body.String())
		}
		var tag api.DatasetMultipartPartTag
		if err := json.Unmarshal(putRR.Body.Bytes(), &tag); err != nil {
			t.Fatalf("unmarshal part resp: %v", err)
		}
		tags = append(tags, tag)
	}

	completeBody, _ := json.Marshal(api.DatasetMultipartCompleteRequest{Token: initResp.Token, Parts: tags})
	completeRR := do(srv, "POST", "/api/datasets/multipart-complete", string(completeBody))
	if completeRR.Code != 200 {
		t.Fatalf("complete code: got %d want 200. body=%s", completeRR.Code, completeRR.Body.String())
	}
	var completeResp map[string]string
	if err := json.Unmarshal(completeRR.Body.Bytes(), &completeResp); err != nil {
		t.Fatalf("unmarshal complete: %v", err)
	}
	if completeResp["uri"] == "" {
		t.Fatal("expected non-empty uri")
	}

	// Token must be single-use: a second complete call fails.
	secondRR := do(srv, "POST", "/api/datasets/multipart-complete", string(completeBody))
	if secondRR.Code != 401 {
		t.Errorf("second complete code: got %d want 401 (token must be single-use)", secondRR.Code)
	}
}

func TestDatasetMultipart_S3Backend_RoundTrip(t *testing.T) {
	fake := newFakeMultipartS3Store()
	srv, tok := newArtifactUploadServer(t, fake)

	initRR := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	if initRR.Code != 200 {
		t.Fatalf("init code: got %d want 200. body=%s", initRR.Code, initRR.Body.String())
	}
	var initResp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(initRR.Body.Bytes(), &initResp); err != nil {
		t.Fatalf("unmarshal init: %v", err)
	}

	// Extract the uploadID the fake minted, embedded in its presigned URL.
	u, err := url.Parse(initResp.Parts[0].URL)
	if err != nil {
		t.Fatalf("parse part url: %v", err)
	}
	uploadID := u.Query().Get("uploadId")
	if uploadID == "" {
		t.Fatal("expected uploadId in presigned part url")
	}
	fake.putPart(uploadID, 1, []byte("hello "))
	fake.putPart(uploadID, 2, []byte("multipart"))

	completeBody, _ := json.Marshal(api.DatasetMultipartCompleteRequest{
		Token: initResp.Token,
		Parts: []api.DatasetMultipartPartTag{{PartNumber: 1, ETag: "x"}, {PartNumber: 2, ETag: "y"}},
	})
	completeRR := do(srv, "POST", "/api/datasets/multipart-complete", string(completeBody))
	if completeRR.Code != 200 {
		t.Fatalf("complete code: got %d want 200. body=%s", completeRR.Code, completeRR.Body.String())
	}
	if string(fake.objects["datasets/foo/1/upload"]) != "hello multipart" {
		t.Fatalf("assembled object = %q", fake.objects["datasets/foo/1/upload"])
	}
}

// ── tests: abort ─────────────────────────────────────────────────────────────

func TestDatasetMultipartAbort_RoundTrip(t *testing.T) {
	store, err := artifacts.NewLocalStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, tok := newArtifactUploadServer(t, store)

	initRR := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	var initResp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(initRR.Body.Bytes(), &initResp); err != nil {
		t.Fatalf("unmarshal init: %v", err)
	}

	abortBody, _ := json.Marshal(api.DatasetMultipartAbortRequest{Token: initResp.Token})
	abortRR := do(srv, "POST", "/api/datasets/multipart-abort", string(abortBody))
	if abortRR.Code != 200 {
		t.Fatalf("abort code: got %d want 200. body=%s", abortRR.Code, abortRR.Body.String())
	}

	// Token must be single-use: a second abort call fails.
	secondRR := do(srv, "POST", "/api/datasets/multipart-abort", string(abortBody))
	if secondRR.Code != 401 {
		t.Errorf("second abort code: got %d want 401 (token must be single-use)", secondRR.Code)
	}
}

// ── tests: part proxy edge cases ─────────────────────────────────────────────

func TestDatasetMultipartPart_MissingToken_Returns400(t *testing.T) {
	store, err := artifacts.NewLocalStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, _ := newArtifactUploadServer(t, store)
	rr := do(srv, "PUT", "/api/datasets/multipart-part?part=1", "bytes")
	if rr.Code != 400 {
		t.Fatalf("code: got %d want 400. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetMultipartPart_InvalidToken_Returns401(t *testing.T) {
	store, err := artifacts.NewLocalStore(t.TempDir())
	if err != nil {
		t.Fatalf("NewLocalStore: %v", err)
	}
	srv, _ := newArtifactUploadServer(t, store)
	rr := do(srv, "PUT", "/api/datasets/multipart-part?token=not-real&part=1", "bytes")
	if rr.Code != 401 {
		t.Fatalf("code: got %d want 401. body=%s", rr.Code, rr.Body.String())
	}
}

func TestDatasetMultipartPart_S3Backend_NotSupported_Returns404(t *testing.T) {
	srv, tok := newArtifactUploadServer(t, newFakeMultipartS3Store())
	initRR := doWithToken(srv, "POST", "/api/datasets/multipart-init", `{"name":"foo","version":"1","parts":2}`, tok)
	var initResp api.DatasetMultipartInitResponse
	if err := json.Unmarshal(initRR.Body.Bytes(), &initResp); err != nil {
		t.Fatalf("unmarshal init: %v", err)
	}
	// The S3 backend doesn't implement PartPutter, so even hitting the
	// proxy endpoint directly (bypassing the presigned URL) must 404.
	rr := do(srv, "PUT", "/api/datasets/multipart-part?token="+initResp.Token+"&part=1", "bytes")
	if rr.Code != 404 {
		t.Fatalf("code: got %d want 404. body=%s", rr.Code, rr.Body.String())
	}
}
