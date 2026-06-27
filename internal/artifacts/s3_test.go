package artifacts

import (
	"bytes"
	"context"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/minio/minio-go/v7"
)

// fakeS3 is an in-memory s3Client. It covers just enough of the S3
// surface to exercise S3Store logic without standing up MinIO.
type fakeS3 struct {
	mu      sync.Mutex
	objects map[string]fakeObject
	uploads map[string]map[int][]byte // uploadID -> partNumber -> bytes
	nextID  int
	// putErr / getErr / statErr / removeErr let individual tests
	// simulate backend failures on a specific call.
	putErr       error
	getErr       error
	statErr      error
	removeErr    error
	presignErr   error
	multipartErr error
}

type fakeObject struct {
	data     []byte
	modified time.Time
}

func newFakeS3() *fakeS3 {
	return &fakeS3{objects: map[string]fakeObject{}, uploads: map[string]map[int][]byte{}}
}

func (f *fakeS3) PutObject(ctx context.Context, bucket, key string, r io.Reader, size int64, _ minio.PutObjectOptions) (minio.UploadInfo, error) {
	if f.putErr != nil {
		return minio.UploadInfo{}, f.putErr
	}
	b, err := io.ReadAll(r)
	if err != nil {
		return minio.UploadInfo{}, err
	}
	f.mu.Lock()
	f.objects[bucket+"/"+key] = fakeObject{data: b, modified: time.Now()}
	f.mu.Unlock()
	return minio.UploadInfo{Bucket: bucket, Key: key, Size: int64(len(b))}, nil
}

func (f *fakeS3) GetObject(ctx context.Context, bucket, key string, _ minio.GetObjectOptions) (io.ReadCloser, error) {
	if f.getErr != nil {
		return nil, f.getErr
	}
	f.mu.Lock()
	obj, ok := f.objects[bucket+"/"+key]
	f.mu.Unlock()
	if !ok {
		return nil, noSuchKey()
	}
	return io.NopCloser(bytes.NewReader(obj.data)), nil
}

func (f *fakeS3) StatObject(ctx context.Context, bucket, key string, _ minio.StatObjectOptions) (minio.ObjectInfo, error) {
	if f.statErr != nil {
		return minio.ObjectInfo{}, f.statErr
	}
	f.mu.Lock()
	obj, ok := f.objects[bucket+"/"+key]
	f.mu.Unlock()
	if !ok {
		return minio.ObjectInfo{}, noSuchKey()
	}
	return minio.ObjectInfo{Key: key, Size: int64(len(obj.data)), LastModified: obj.modified}, nil
}

func (f *fakeS3) RemoveObject(ctx context.Context, bucket, key string, _ minio.RemoveObjectOptions) error {
	if f.removeErr != nil {
		return f.removeErr
	}
	f.mu.Lock()
	delete(f.objects, bucket+"/"+key)
	f.mu.Unlock()
	return nil
}

func (f *fakeS3) PresignedPutObject(ctx context.Context, bucket, key string, expiry time.Duration) (*url.URL, error) {
	if f.presignErr != nil {
		return nil, f.presignErr
	}
	return url.Parse("https://example-s3.test/" + bucket + "/" + key + "?presigned=1")
}

func (f *fakeS3) NewMultipartUpload(ctx context.Context, bucket, key string, _ minio.PutObjectOptions) (string, error) {
	if f.multipartErr != nil {
		return "", f.multipartErr
	}
	f.mu.Lock()
	f.nextID++
	id := "upload-" + strconv.Itoa(f.nextID)
	f.uploads[id] = map[int][]byte{}
	f.mu.Unlock()
	return id, nil
}

func (f *fakeS3) CompleteMultipartUpload(ctx context.Context, bucket, key, uploadID string, parts []minio.CompletePart, _ minio.PutObjectOptions) (minio.UploadInfo, error) {
	if f.multipartErr != nil {
		return minio.UploadInfo{}, f.multipartErr
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	byPart, ok := f.uploads[uploadID]
	if !ok {
		return minio.UploadInfo{}, noSuchKey()
	}
	sorted := append([]minio.CompletePart(nil), parts...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].PartNumber < sorted[j].PartNumber })
	var buf bytes.Buffer
	for _, p := range sorted {
		b, ok := byPart[p.PartNumber]
		if !ok {
			return minio.UploadInfo{}, errors.New("fakeS3: missing part")
		}
		buf.Write(b)
	}
	f.objects[bucket+"/"+key] = fakeObject{data: buf.Bytes(), modified: time.Now()}
	delete(f.uploads, uploadID)
	return minio.UploadInfo{Bucket: bucket, Key: key, Size: int64(buf.Len())}, nil
}

func (f *fakeS3) AbortMultipartUpload(ctx context.Context, bucket, key, uploadID string) error {
	if f.multipartErr != nil {
		return f.multipartErr
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	if _, ok := f.uploads[uploadID]; !ok {
		return noSuchKey()
	}
	delete(f.uploads, uploadID)
	return nil
}

// putPart is a test helper standing in for the part of a real S3 PUT
// that this fake doesn't otherwise model (presigned part URLs are
// signed-but-not-executed by this fake — see Presign below).
func (f *fakeS3) putPart(uploadID string, partNumber int, data []byte) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.uploads[uploadID][partNumber] = data
}

func (f *fakeS3) Presign(ctx context.Context, method, bucket, key string, expiry time.Duration, reqParams url.Values) (*url.URL, error) {
	if f.presignErr != nil {
		return nil, f.presignErr
	}
	return url.Parse("https://example-s3.test/" + bucket + "/" + key + "?" + reqParams.Encode())
}

// noSuchKey returns a minio.ErrorResponse shaped exactly like what a
// real S3 backend sends for a missing object. ToErrorResponse in s3.go
// inspects .Code, so that's the field we set.
func noSuchKey() error {
	return minio.ErrorResponse{
		StatusCode: http.StatusNotFound,
		Code:       "NoSuchKey",
		Message:    "The specified key does not exist.",
	}
}

// ---------- tests ----------

func newS3(t *testing.T) (*S3Store, *fakeS3) {
	t.Helper()
	f := newFakeS3()
	return newS3StoreWithClient("helion", f), f
}

func TestS3_PutGetRoundTrip(t *testing.T) {
	s, _ := newS3(t)
	ctx := context.Background()
	payload := []byte("hello s3")
	uri, err := s.Put(ctx, "run/1/model.pt", bytes.NewReader(payload), int64(len(payload)))
	if err != nil {
		t.Fatalf("Put: %v", err)
	}
	if got, want := string(uri), "s3://helion/run/1/model.pt"; got != want {
		t.Fatalf("URI: got %q want %q", got, want)
	}
	rc, err := s.Get(ctx, uri)
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	defer rc.Close()
	got, _ := io.ReadAll(rc)
	if !bytes.Equal(got, payload) {
		t.Fatalf("content mismatch: %q", got)
	}
}

func TestS3_Stat(t *testing.T) {
	s, _ := newS3(t)
	ctx := context.Background()
	payload := bytes.Repeat([]byte{'Z'}, 1024)
	uri, err := s.Put(ctx, "k", bytes.NewReader(payload), int64(len(payload)))
	if err != nil {
		t.Fatalf("Put: %v", err)
	}
	md, err := s.Stat(ctx, uri)
	if err != nil {
		t.Fatalf("Stat: %v", err)
	}
	if md.Size != int64(len(payload)) {
		t.Fatalf("size: %d", md.Size)
	}
	if md.SHA256 != sha(payload) {
		t.Fatalf("sha256: %s vs %s", md.SHA256, sha(payload))
	}
	if md.UpdatedAt.IsZero() {
		t.Fatal("UpdatedAt zero")
	}
}

func TestS3_GetStatDeleteNotFound(t *testing.T) {
	s, _ := newS3(t)
	missing := URI("s3://helion/absent")
	if _, err := s.Get(context.Background(), missing); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Get: %v", err)
	}
	if _, err := s.Stat(context.Background(), missing); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Stat: %v", err)
	}
	if err := s.Delete(context.Background(), missing); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Delete: %v", err)
	}
}

func TestS3_Delete(t *testing.T) {
	s, _ := newS3(t)
	ctx := context.Background()
	uri, _ := s.Put(ctx, "x", bytes.NewReader([]byte("x")), 1)
	if err := s.Delete(ctx, uri); err != nil {
		t.Fatalf("Delete: %v", err)
	}
	if _, err := s.Get(ctx, uri); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Get after delete: %v", err)
	}
}

func TestS3_InvalidKeys(t *testing.T) {
	s, _ := newS3(t)
	bad := []string{"", "/abs", "../esc", "a/..", "c:\\x"}
	for _, k := range bad {
		if _, err := s.Put(context.Background(), k, bytes.NewReader(nil), 0); !errors.Is(err, ErrInvalidKey) {
			t.Errorf("key %q: %v", k, err)
		}
	}
}

func TestS3_URI_RejectsWrongBucketAndScheme(t *testing.T) {
	s, _ := newS3(t)
	cases := []URI{
		"s3://other-bucket/key",
		"file:///tmp/x",
		"",
		"s3://helion/",
	}
	for _, u := range cases {
		if _, err := s.Stat(context.Background(), u); !errors.Is(err, ErrInvalidURI) {
			t.Errorf("uri %q: %v", u, err)
		}
	}
}

func TestS3_PutError_Propagated(t *testing.T) {
	s, f := newS3(t)
	f.putErr = errors.New("connection refused")
	_, err := s.Put(context.Background(), "k", bytes.NewReader([]byte("x")), 1)
	if err == nil || !strings.Contains(err.Error(), "connection refused") {
		t.Fatalf("Put error not propagated: %v", err)
	}
}

func TestS3_GetError_NonNotFoundPropagated(t *testing.T) {
	s, f := newS3(t)
	f.getErr = errors.New("network down")
	_, err := s.Get(context.Background(), "s3://helion/k")
	if err == nil || errors.Is(err, ErrNotFound) {
		t.Fatalf("expected wrapped error, got %v", err)
	}
}

func TestS3_PresignPut(t *testing.T) {
	s, _ := newS3(t)
	u, err := s.PresignPut(context.Background(), "datasets/foo/1/upload", time.Minute)
	if err != nil {
		t.Fatalf("PresignPut: %v", err)
	}
	if !strings.Contains(u, "datasets/foo/1/upload") {
		t.Fatalf("presigned URL missing key: %s", u)
	}
}

func TestS3_PresignPut_InvalidKey(t *testing.T) {
	s, _ := newS3(t)
	if _, err := s.PresignPut(context.Background(), "../escape", time.Minute); !errors.Is(err, ErrInvalidKey) {
		t.Fatalf("expected ErrInvalidKey, got %v", err)
	}
}

func TestS3_PresignPut_Error_Propagated(t *testing.T) {
	s, f := newS3(t)
	f.presignErr = errors.New("presign backend down")
	_, err := s.PresignPut(context.Background(), "k", time.Minute)
	if err == nil || !strings.Contains(err.Error(), "presign backend down") {
		t.Fatalf("PresignPut error not propagated: %v", err)
	}
}

func TestS3_URIForKey(t *testing.T) {
	s, _ := newS3(t)
	uri, err := s.URIForKey("datasets/foo/1/upload")
	if err != nil {
		t.Fatalf("URIForKey: %v", err)
	}
	if uri != "s3://helion/datasets/foo/1/upload" {
		t.Fatalf("URIForKey: got %q", uri)
	}
}

func TestS3_URIForKey_InvalidKey(t *testing.T) {
	s, _ := newS3(t)
	if _, err := s.URIForKey("../escape"); !errors.Is(err, ErrInvalidKey) {
		t.Fatalf("expected ErrInvalidKey, got %v", err)
	}
}

func TestS3_MultipartRoundTrip(t *testing.T) {
	s, f := newS3(t)
	ctx := context.Background()

	uploadID, err := s.CreateMultipartUpload(ctx, "datasets/big/1/upload")
	if err != nil {
		t.Fatalf("CreateMultipartUpload: %v", err)
	}

	part1, part2 := []byte("hello "), []byte("multipart")
	url1, err := s.PresignUploadPart(ctx, "datasets/big/1/upload", uploadID, 1, time.Minute)
	if err != nil {
		t.Fatalf("PresignUploadPart(1): %v", err)
	}
	if !strings.Contains(url1, "partNumber=1") || !strings.Contains(url1, "uploadId="+uploadID) {
		t.Fatalf("part URL missing partNumber/uploadId: %s", url1)
	}
	if _, err := s.PresignUploadPart(ctx, "datasets/big/1/upload", uploadID, 2, time.Minute); err != nil {
		t.Fatalf("PresignUploadPart(2): %v", err)
	}
	// Simulate the caller's direct-to-S3 PUTs that the presigned URLs
	// above would otherwise drive.
	f.putPart(uploadID, 1, part1)
	f.putPart(uploadID, 2, part2)

	uri, err := s.CompleteMultipartUpload(ctx, "datasets/big/1/upload", uploadID, []CompletedPart{
		{PartNumber: 2, ETag: "ignored-by-fake-2"},
		{PartNumber: 1, ETag: "ignored-by-fake-1"},
	})
	if err != nil {
		t.Fatalf("CompleteMultipartUpload: %v", err)
	}
	rc, err := s.Get(ctx, uri)
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	defer rc.Close()
	got, _ := io.ReadAll(rc)
	if string(got) != "hello multipart" {
		t.Fatalf("assembled content = %q", got)
	}
}

func TestS3_MultipartUpload_InvalidKey(t *testing.T) {
	s, _ := newS3(t)
	if _, err := s.CreateMultipartUpload(context.Background(), "../escape"); !errors.Is(err, ErrInvalidKey) {
		t.Fatalf("expected ErrInvalidKey, got %v", err)
	}
}

func TestS3_PresignUploadPart_InvalidPartNumber(t *testing.T) {
	s, _ := newS3(t)
	ctx := context.Background()
	uploadID, _ := s.CreateMultipartUpload(ctx, "k")
	for _, n := range []int{0, -1, MaxMultipartParts + 1} {
		if _, err := s.PresignUploadPart(ctx, "k", uploadID, n, time.Minute); !errors.Is(err, ErrInvalidPart) {
			t.Fatalf("part %d: expected ErrInvalidPart, got %v", n, err)
		}
	}
}

func TestS3_CompleteMultipartUpload_NoParts(t *testing.T) {
	s, _ := newS3(t)
	ctx := context.Background()
	uploadID, _ := s.CreateMultipartUpload(ctx, "k")
	if _, err := s.CompleteMultipartUpload(ctx, "k", uploadID, nil); err == nil {
		t.Fatal("expected error for empty parts")
	}
}

func TestS3_AbortMultipartUpload(t *testing.T) {
	s, f := newS3(t)
	ctx := context.Background()
	uploadID, _ := s.CreateMultipartUpload(ctx, "k")
	if err := s.AbortMultipartUpload(ctx, "k", uploadID); err != nil {
		t.Fatalf("AbortMultipartUpload: %v", err)
	}
	if _, ok := f.uploads[uploadID]; ok {
		t.Fatal("upload should be discarded after abort")
	}
	if err := s.AbortMultipartUpload(ctx, "k", uploadID); err == nil {
		t.Fatal("double abort: expected error for unknown upload ID")
	}
}

func TestS3_ContextCancelled(t *testing.T) {
	s, _ := newS3(t)
	// Seed an object so the cancellation path has to trip during the
	// digest stream, not during Stat.
	ctx := context.Background()
	uri, _ := s.Put(ctx, "k", bytes.NewReader([]byte("abc")), 3)

	cctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := s.Stat(cctx, uri); err == nil {
		t.Fatal("expected cancellation error")
	}
}

func TestNewS3Store_RequiresEndpointAndBucket(t *testing.T) {
	if _, err := NewS3Store(S3Config{}); err == nil {
		t.Fatal("expected endpoint error")
	}
	if _, err := NewS3Store(S3Config{Endpoint: "minio:9000"}); err == nil {
		t.Fatal("expected bucket error")
	}
	if _, err := NewS3Store(S3Config{Endpoint: "minio:9000", Bucket: "b"}); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
}

// TestNewS3Store_WarnsWhenUseSSLDisabled captures slog output and
// confirms the WARN line fires whenever an S3Store is constructed
// with UseSSL=false. This is the alarm an operator sees on every
// node startup if they forget `HELION_ARTIFACTS_S3_USE_SSL=1` in
// production — a silent regression (the Warn gets removed or
// gated) would let artifact traffic run in the clear without any
// visible signal, a harvest-now-decrypt-later risk that
// docs/security/crypto.md § 2 explicitly calls out.
//
// The matching negative case (UseSSL=true produces no WARN) is
// covered implicitly by the whole test suite running without
// emitting the warning string.
func TestNewS3Store_WarnsWhenUseSSLDisabled(t *testing.T) {
	// Capture slog output to an in-memory buffer. Using the JSON
	// handler makes the assertions robust against cosmetic
	// reordering of attributes.
	var buf bytes.Buffer
	handler := slog.NewJSONHandler(&buf, &slog.HandlerOptions{Level: slog.LevelInfo})
	prev := slog.Default()
	slog.SetDefault(slog.New(handler))
	t.Cleanup(func() { slog.SetDefault(prev) })

	_, err := NewS3Store(S3Config{
		Endpoint: "minio:9000",
		Bucket:   "helion",
		UseSSL:   false,
	})
	if err != nil {
		t.Fatalf("NewS3Store: %v", err)
	}

	out := buf.String()
	if !strings.Contains(out, `"level":"WARN"`) {
		t.Errorf("expected a WARN-level record, got:\n%s", out)
	}
	if !strings.Contains(out, "S3 backend configured without TLS") {
		t.Errorf("expected the documented warning message in the log, got:\n%s", out)
	}
	if !strings.Contains(out, "HELION_ARTIFACTS_S3_USE_SSL=1") {
		t.Errorf("expected the remediation hint in the log, got:\n%s", out)
	}

	// Sanity: with UseSSL=true, no WARN about TLS should fire.
	buf.Reset()
	_, err = NewS3Store(S3Config{
		Endpoint: "s3.amazonaws.com",
		Bucket:   "helion",
		UseSSL:   true,
	})
	if err != nil {
		t.Fatalf("NewS3Store (UseSSL=true): %v", err)
	}
	if strings.Contains(buf.String(), "S3 backend configured without TLS") {
		t.Errorf("unexpected TLS warning when UseSSL=true:\n%s", buf.String())
	}
}

// TestS3_LiveIntegration runs against a real S3-compatible endpoint if
// MINIO_TEST_ENDPOINT is set. Skipped otherwise so unit runs stay
// hermetic. Set:
//
//	MINIO_TEST_ENDPOINT=localhost:9000
//	MINIO_TEST_BUCKET=helion-test
//	MINIO_TEST_ACCESS=minioadmin
//	MINIO_TEST_SECRET=minioadmin
func TestS3_LiveIntegration(t *testing.T) {
	ep := os.Getenv("MINIO_TEST_ENDPOINT")
	if ep == "" {
		t.Skip("MINIO_TEST_ENDPOINT not set; skipping live S3 test")
	}
	cfg := S3Config{
		Endpoint:  ep,
		Bucket:    os.Getenv("MINIO_TEST_BUCKET"),
		AccessKey: os.Getenv("MINIO_TEST_ACCESS"),
		SecretKey: os.Getenv("MINIO_TEST_SECRET"),
		UseSSL:    truthy(os.Getenv("MINIO_TEST_SSL")),
	}
	s, err := NewS3Store(cfg)
	if err != nil {
		t.Fatalf("NewS3Store: %v", err)
	}
	ctx := context.Background()
	key := "unit-test/" + time.Now().UTC().Format("20060102T150405.000000000")
	payload := []byte("live s3 round-trip")

	uri, err := s.Put(ctx, key, bytes.NewReader(payload), int64(len(payload)))
	if err != nil {
		t.Fatalf("Put: %v", err)
	}
	t.Cleanup(func() { _ = s.Delete(ctx, uri) })

	rc, err := s.Get(ctx, uri)
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	got, _ := io.ReadAll(rc)
	_ = rc.Close()
	if !bytes.Equal(got, payload) {
		t.Fatalf("content mismatch: %q", got)
	}
	md, err := s.Stat(ctx, uri)
	if err != nil {
		t.Fatalf("Stat: %v", err)
	}
	if md.Size != int64(len(payload)) || md.SHA256 != sha(payload) {
		t.Fatalf("metadata: %+v", md)
	}
}
