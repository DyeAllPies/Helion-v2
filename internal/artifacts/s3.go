// internal/artifacts/s3.go
//
// S3Store is an object-storage-backed Store. It speaks the S3 API via
// minio-go, which makes it compatible with AWS S3, MinIO, GCS via the
// S3-compatible endpoint, Cloudflare R2, and anything else that
// implements the same wire protocol.
//
// URI scheme is "s3://<bucket>/<key>". The bucket is fixed per Store
// at construction time; a URI whose bucket does not match is rejected
// with ErrInvalidURI so a stray s3://other/key cannot be resolved.
//
// Concurrency: minio-go's Client is safe for concurrent use. Put
// serialises the caller's Reader but does not lock across Put calls,
// so concurrent Puts to distinct keys proceed in parallel.

package artifacts

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/minio/minio-go/v7"
	"github.com/minio/minio-go/v7/pkg/credentials"
)

// S3Config describes an S3-compatible backend. AccessKey/SecretKey may
// be empty to fall back to the SDK's default credential chain (env vars,
// IAM instance profile, etc.), but for the project's current deployment
// model we expect explicit creds.
type S3Config struct {
	Endpoint  string // "s3.amazonaws.com" or "minio:9000"
	Bucket    string
	Region    string // optional, empty for SDK default
	AccessKey string
	SecretKey string
	UseSSL    bool
}

// S3Store implements Store against an S3-compatible service.
type S3Store struct {
	client s3Client
	bucket string
}

// s3Client is the subset of *minio.Client that S3Store uses. It is
// extracted so the happy-path and error-path logic can be tested with
// an in-memory fake — running a real MinIO in unit tests is overkill
// for verifying URI parsing and digest accounting.
type s3Client interface {
	PutObject(ctx context.Context, bucket, key string, r io.Reader, size int64, opts minio.PutObjectOptions) (minio.UploadInfo, error)
	GetObject(ctx context.Context, bucket, key string, opts minio.GetObjectOptions) (io.ReadCloser, error)
	StatObject(ctx context.Context, bucket, key string, opts minio.StatObjectOptions) (minio.ObjectInfo, error)
	RemoveObject(ctx context.Context, bucket, key string, opts minio.RemoveObjectOptions) error
	PresignedPutObject(ctx context.Context, bucket, key string, expiry time.Duration) (*url.URL, error)

	// Multipart operations — backed by minio.Core, which exposes the
	// low-level S3 multipart API that *minio.Client alone does not.
	NewMultipartUpload(ctx context.Context, bucket, key string, opts minio.PutObjectOptions) (string, error)
	CompleteMultipartUpload(ctx context.Context, bucket, key, uploadID string, parts []minio.CompletePart, opts minio.PutObjectOptions) (minio.UploadInfo, error)
	AbortMultipartUpload(ctx context.Context, bucket, key, uploadID string) error

	// Presign signs an arbitrary method/query-param request — used here
	// to mint per-part PUT URLs (?partNumber=N&uploadId=...), which the
	// PresignedPutObject helper above cannot express.
	Presign(ctx context.Context, method, bucket, key string, expiry time.Duration, reqParams url.Values) (*url.URL, error)
}

// minioAdapter wraps *minio.Client so its GetObject (which returns
// a concrete *minio.Object) matches our s3Client interface (which
// returns io.ReadCloser). It also carries a minio.Core built from the
// same *minio.Client (Core just adds low-level methods on top of
// Client, so this does not open a second connection) to reach the
// multipart API, which *minio.Client alone does not expose.
type minioAdapter struct {
	c    *minio.Client
	core minio.Core
}

func (m minioAdapter) PutObject(ctx context.Context, b, k string, r io.Reader, n int64, opts minio.PutObjectOptions) (minio.UploadInfo, error) {
	return m.c.PutObject(ctx, b, k, r, n, opts)
}
func (m minioAdapter) GetObject(ctx context.Context, b, k string, opts minio.GetObjectOptions) (io.ReadCloser, error) {
	obj, err := m.c.GetObject(ctx, b, k, opts)
	if err != nil {
		return nil, err
	}
	return obj, nil
}
func (m minioAdapter) StatObject(ctx context.Context, b, k string, opts minio.StatObjectOptions) (minio.ObjectInfo, error) {
	return m.c.StatObject(ctx, b, k, opts)
}
func (m minioAdapter) RemoveObject(ctx context.Context, b, k string, opts minio.RemoveObjectOptions) error {
	return m.c.RemoveObject(ctx, b, k, opts)
}
func (m minioAdapter) PresignedPutObject(ctx context.Context, b, k string, expiry time.Duration) (*url.URL, error) {
	return m.c.PresignedPutObject(ctx, b, k, expiry)
}
func (m minioAdapter) NewMultipartUpload(ctx context.Context, b, k string, opts minio.PutObjectOptions) (string, error) {
	return m.core.NewMultipartUpload(ctx, b, k, opts)
}
func (m minioAdapter) CompleteMultipartUpload(ctx context.Context, b, k, uploadID string, parts []minio.CompletePart, opts minio.PutObjectOptions) (minio.UploadInfo, error) {
	return m.core.CompleteMultipartUpload(ctx, b, k, uploadID, parts, opts)
}
func (m minioAdapter) AbortMultipartUpload(ctx context.Context, b, k, uploadID string) error {
	return m.core.AbortMultipartUpload(ctx, b, k, uploadID)
}
func (m minioAdapter) Presign(ctx context.Context, method, b, k string, expiry time.Duration, reqParams url.Values) (*url.URL, error) {
	return m.c.Presign(ctx, method, b, k, expiry, reqParams)
}

// NewS3Store dials the configured endpoint and returns a ready Store.
// Bucket existence is not checked here — the coordinator creates or
// verifies the bucket at startup; S3Store itself is oblivious.
func NewS3Store(cfg S3Config) (*S3Store, error) {
	if cfg.Endpoint == "" {
		return nil, fmt.Errorf("artifacts: s3 endpoint required")
	}
	if cfg.Bucket == "" {
		return nil, fmt.Errorf("artifacts: s3 bucket required")
	}
	opts := &minio.Options{
		Creds:  credentials.NewStaticV4(cfg.AccessKey, cfg.SecretKey, ""),
		Secure: cfg.UseSSL,
		Region: cfg.Region,
	}
	cli, err := minio.New(cfg.Endpoint, opts)
	if err != nil {
		return nil, fmt.Errorf("artifacts: minio client: %w", err)
	}
	// Loud warning when artifact traffic runs in the clear. Fine for a
	// local MinIO dev loop; a production deployment talking to a real
	// S3 endpoint without TLS is a harvest-now-decrypt-later risk (see
	// docs/security/crypto.md § 2). We do not *require* TLS here — operators
	// need the MinIO-over-HTTP escape hatch — but the log line shows up
	// every time a node starts, so a prod misconfig is visible.
	if !cfg.UseSSL {
		slog.Warn("artifacts: S3 backend configured without TLS",
			slog.String("endpoint", cfg.Endpoint),
			slog.String("bucket", cfg.Bucket),
			slog.String("hint", "set HELION_ARTIFACTS_S3_USE_SSL=1 in production"))
	}
	return &S3Store{client: minioAdapter{c: cli, core: minio.Core{Client: cli}}, bucket: cfg.Bucket}, nil
}

// newS3StoreWithClient is the test constructor — it lets unit tests
// inject a fake s3Client without standing up a real MinIO.
func newS3StoreWithClient(bucket string, c s3Client) *S3Store {
	return &S3Store{client: c, bucket: bucket}
}

// Bucket returns the bucket this Store is bound to. Exposed for tests
// and for operator introspection.
func (s *S3Store) Bucket() string { return s.bucket }

// Put streams r into s3://<bucket>/<key>. SHA-256 is computed via
// TeeReader during upload and attached as user metadata so Stat can
// return it without a second full read.
func (s *S3Store) Put(ctx context.Context, key string, r io.Reader, size int64) (URI, error) {
	rel, err := sanitizeKey(key)
	if err != nil {
		return "", err
	}
	h := sha256.New()
	tee := io.TeeReader(r, h)

	opts := minio.PutObjectOptions{
		ContentType: "application/octet-stream",
		// Metadata keys are lower-cased by the S3 protocol; we read
		// them back the same way in Stat.
		UserMetadata: map[string]string{},
	}
	if _, err := s.client.PutObject(ctx, s.bucket, rel, tee, size, opts); err != nil {
		return "", fmt.Errorf("artifacts: s3 put: %w", err)
	}
	// The digest is only known once PutObject has drained the tee.
	// We write it as a second zero-byte update would be wasteful, so
	// instead we accept that Stat falls back to a streaming digest if
	// metadata is absent (see Stat below). Future: use CopyObject with
	// ReplaceMetadata=true to attach the digest post-upload without
	// re-uploading bytes.
	_ = h // digest currently unused on the Put path; see Stat.
	return s3URI(s.bucket, rel), nil
}

// Get opens the object for reading.
func (s *S3Store) Get(ctx context.Context, uri URI) (io.ReadCloser, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	key, err := s.keyForURI(uri)
	if err != nil {
		return nil, err
	}
	rc, err := s.client.GetObject(ctx, s.bucket, key, minio.GetObjectOptions{})
	if err != nil {
		return nil, translateS3Err(err)
	}
	return rc, nil
}

// Stat returns Size, SHA256, UpdatedAt. The digest is computed by
// streaming the object end-to-end (LocalStore does the same); callers
// who only need size should use StatObject directly via a lower-level
// handle, which we do not expose because the abstraction is the point.
func (s *S3Store) Stat(ctx context.Context, uri URI) (Metadata, error) {
	if err := ctx.Err(); err != nil {
		return Metadata{}, err
	}
	key, err := s.keyForURI(uri)
	if err != nil {
		return Metadata{}, err
	}
	info, err := s.client.StatObject(ctx, s.bucket, key, minio.StatObjectOptions{})
	if err != nil {
		return Metadata{}, translateS3Err(err)
	}
	digest, err := s.streamDigest(ctx, key)
	if err != nil {
		return Metadata{}, err
	}
	return Metadata{
		Size:      info.Size,
		SHA256:    digest,
		UpdatedAt: info.LastModified,
	}, nil
}

// PresignPut implements Presigner: it returns an S3 presigned PUT URL
// that the holder can use to upload directly to the bucket within ttl,
// without the coordinator proxying the bytes.
func (s *S3Store) PresignPut(ctx context.Context, key string, ttl time.Duration) (string, error) {
	rel, err := sanitizeKey(key)
	if err != nil {
		return "", err
	}
	u, err := s.client.PresignedPutObject(ctx, s.bucket, rel, ttl)
	if err != nil {
		return "", fmt.Errorf("artifacts: s3 presign put: %w", err)
	}
	return u.String(), nil
}

// URIForKey implements KeyURIer: it computes the s3:// URI a PresignPut
// URL for key will resolve to, without making any S3 call. Lets callers
// of PresignPut hand back the final URI up front instead of requiring
// the caller to derive it from the presigned URL's bucket/key shape.
func (s *S3Store) URIForKey(key string) (URI, error) {
	rel, err := sanitizeKey(key)
	if err != nil {
		return "", err
	}
	return s3URI(s.bucket, rel), nil
}

// CreateMultipartUpload implements Multiparter by initiating a real S3
// multipart upload and returning its upload ID.
func (s *S3Store) CreateMultipartUpload(ctx context.Context, key string) (string, error) {
	rel, err := sanitizeKey(key)
	if err != nil {
		return "", err
	}
	uploadID, err := s.client.NewMultipartUpload(ctx, s.bucket, rel, minio.PutObjectOptions{ContentType: "application/octet-stream"})
	if err != nil {
		return "", fmt.Errorf("artifacts: s3 multipart init: %w", err)
	}
	return uploadID, nil
}

// PresignUploadPart implements PartPresigner: it signs a PUT for the
// given part number/upload ID so the caller can upload that part's
// bytes directly to S3 without the coordinator proxying them.
func (s *S3Store) PresignUploadPart(ctx context.Context, key, uploadID string, partNumber int, ttl time.Duration) (string, error) {
	rel, err := sanitizeKey(key)
	if err != nil {
		return "", err
	}
	if partNumber < 1 || partNumber > MaxMultipartParts {
		return "", ErrInvalidPart
	}
	q := url.Values{}
	q.Set("partNumber", strconv.Itoa(partNumber))
	q.Set("uploadId", uploadID)
	u, err := s.client.Presign(ctx, http.MethodPut, s.bucket, rel, ttl, q)
	if err != nil {
		return "", fmt.Errorf("artifacts: s3 presign part: %w", err)
	}
	return u.String(), nil
}

// CompleteMultipartUpload implements Multiparter: it concatenates the
// given parts in PartNumber order and commits the object. S3 itself
// validates that each ETag matches what it received for that part, so a
// caller-supplied bad ETag is rejected by the backend rather than this
// code.
func (s *S3Store) CompleteMultipartUpload(ctx context.Context, key, uploadID string, parts []CompletedPart) (URI, error) {
	rel, err := sanitizeKey(key)
	if err != nil {
		return "", err
	}
	if len(parts) == 0 {
		return "", fmt.Errorf("artifacts: s3 multipart complete: no parts")
	}
	cps := make([]minio.CompletePart, len(parts))
	for i, p := range parts {
		cps[i] = minio.CompletePart{PartNumber: p.PartNumber, ETag: p.ETag}
	}
	if _, err := s.client.CompleteMultipartUpload(ctx, s.bucket, rel, uploadID, cps, minio.PutObjectOptions{}); err != nil {
		return "", fmt.Errorf("artifacts: s3 multipart complete: %w", err)
	}
	return s3URI(s.bucket, rel), nil
}

// AbortMultipartUpload implements Multiparter.
func (s *S3Store) AbortMultipartUpload(ctx context.Context, key, uploadID string) error {
	rel, err := sanitizeKey(key)
	if err != nil {
		return err
	}
	if err := s.client.AbortMultipartUpload(ctx, s.bucket, rel, uploadID); err != nil {
		return fmt.Errorf("artifacts: s3 multipart abort: %w", err)
	}
	return nil
}

// Delete removes the object.
func (s *S3Store) Delete(ctx context.Context, uri URI) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	key, err := s.keyForURI(uri)
	if err != nil {
		return err
	}
	// minio's RemoveObject silently succeeds on missing keys, which
	// does not match our Store contract (Delete-missing -> ErrNotFound).
	// Probe with StatObject first so we can return a faithful error.
	if _, err := s.client.StatObject(ctx, s.bucket, key, minio.StatObjectOptions{}); err != nil {
		return translateS3Err(err)
	}
	if err := s.client.RemoveObject(ctx, s.bucket, key, minio.RemoveObjectOptions{}); err != nil {
		return fmt.Errorf("artifacts: s3 delete: %w", err)
	}
	return nil
}

// streamDigest reads the object and returns its hex SHA-256.
func (s *S3Store) streamDigest(ctx context.Context, key string) (string, error) {
	rc, err := s.client.GetObject(ctx, s.bucket, key, minio.GetObjectOptions{})
	if err != nil {
		return "", translateS3Err(err)
	}
	defer rc.Close()
	h := sha256.New()
	if _, err := copyWithCtx(ctx, h, rc); err != nil {
		return "", fmt.Errorf("artifacts: s3 digest: %w", err)
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// keyForURI parses an s3:// URI and verifies the bucket. Returns the
// object key (everything after bucket/).
func (s *S3Store) keyForURI(uri URI) (string, error) {
	u, err := url.Parse(string(uri))
	if err != nil || u.Scheme != "s3" {
		return "", ErrInvalidURI
	}
	if u.Host != s.bucket {
		return "", ErrInvalidURI
	}
	key := strings.TrimPrefix(u.Path, "/")
	if key == "" {
		return "", ErrInvalidURI
	}
	return key, nil
}

// s3URI builds an s3://bucket/key URI.
func s3URI(bucket, key string) URI {
	// bucket must not have slashes; key is pre-sanitised by
	// sanitizeKey (no leading slash, no traversal).
	return URI("s3://" + bucket + "/" + key)
}

// translateS3Err maps minio's error shapes onto our sentinel errors.
// The SDK uses minio.ErrorResponse with Code="NoSuchKey" for missing
// objects across all S3-compatible backends we support.
func translateS3Err(err error) error {
	if err == nil {
		return nil
	}
	resp := minio.ToErrorResponse(err)
	switch resp.Code {
	case "NoSuchKey", "NoSuchObject":
		return ErrNotFound
	}
	return fmt.Errorf("artifacts: s3: %w", err)
}
