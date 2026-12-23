//! `S3Store` — an S3-compatible object-storage-backed [`Store`]. Speaks the
//! S3 API via `aws-sdk-s3`, which works against AWS S3 itself and any
//! S3-compatible endpoint (MinIO, GCS's S3-compatible endpoint, R2, ...)
//! once pointed at a custom `endpoint_url`. Ported from `s3.go`.
//!
//! URI scheme is `s3://<bucket>/<key>`. The bucket is fixed per `S3Store`
//! at construction time; a URI whose bucket does not match is rejected
//! with [`ArtifactError::InvalidUri`].
//!
//! Where the Go original hid the real `*minio.Client` behind a narrow
//! `s3Client` interface so unit tests could inject a `fakeS3` rather than
//! standing up a real MinIO, this module does the same with an
//! [`S3Client`] trait: [`AwsS3Client`] is the real `aws-sdk-s3`-backed
//! implementation, and tests use an in-memory fake (see `tests` module
//! below) that mirrors the Go suite's `fakeS3`.

use std::pin::Pin;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::store::{
    sanitize_key, ArtifactError, CompletedPart, KeyUrier, Metadata, Multiparter, Presigner, Result,
    Store, Uri, MAX_MULTIPART_PARTS,
};

/// Describes an S3-compatible backend. `access_key`/`secret_key` may be
/// empty to fall back to the SDK's default credential chain (env vars,
/// IAM instance profile, etc.), but the project's current deployment
/// model expects explicit creds.
#[derive(Debug, Clone)]
pub struct S3Config {
    /// "s3.amazonaws.com" or "minio:9000". Combined with `use_ssl` to
    /// build the endpoint URL the SDK talks to.
    pub endpoint: String,
    pub bucket: String,
    /// Optional, empty for SDK default ("us-east-1").
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    pub use_ssl: bool,
}

/// Object info as reported by a backend's stat call — just enough for
/// [`S3Store::stat`] to build a [`Metadata`].
struct ObjectInfo {
    size: u64,
    last_modified: SystemTime,
}

/// The subset of S3 operations `S3Store` needs, extracted so production
/// code (backed by [`AwsS3Client`]) and tests (backed by an in-memory
/// fake) can share `S3Store`'s logic. Mirrors `s3Client` in `s3.go`.
#[async_trait]
trait S3Client: Send + Sync {
    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        body: &mut (dyn AsyncRead + Send + Unpin),
    ) -> Result<()>;
    async fn get_object(&self, bucket: &str, key: &str) -> Result<Pin<Box<dyn AsyncRead + Send>>>;
    async fn stat_object(&self, bucket: &str, key: &str) -> Result<ObjectInfo>;
    async fn remove_object(&self, bucket: &str, key: &str) -> Result<()>;
    async fn presigned_put_object(
        &self,
        bucket: &str,
        key: &str,
        expiry: Duration,
    ) -> Result<String>;
    async fn create_multipart_upload(&self, bucket: &str, key: &str) -> Result<String>;
    async fn presign_upload_part(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        part_number: u32,
        expiry: Duration,
    ) -> Result<String>;
    async fn complete_multipart_upload(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
    ) -> Result<()>;
    async fn abort_multipart_upload(&self, bucket: &str, key: &str, upload_id: &str) -> Result<()>;
}

/// Size of each chunk read into memory by [`AwsS3Client::put_object`]'s
/// streaming upload. 8 MiB comfortably clears S3's 5 MiB minimum part size
/// (every part but the last must meet it) while keeping peak memory use
/// for an upload bounded and small relative to typical ML artifact sizes.
const PUT_STREAM_CHUNK_SIZE: usize = 8 * 1024 * 1024;

/// Reads up to `chunk_size` bytes from `body`, looping on short reads.
/// Returns fewer than `chunk_size` bytes only at EOF.
async fn read_chunk(
    body: &mut (dyn AsyncRead + Send + Unpin),
    chunk_size: usize,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; chunk_size];
    let mut len = 0usize;
    while len < buf.len() {
        let n = body.read(&mut buf[len..]).await?;
        if n == 0 {
            break;
        }
        len += n;
    }
    buf.truncate(len);
    Ok(buf)
}

/// `aws-sdk-s3`-backed [`S3Client`] — what [`S3Store::new`] builds in
/// production.
struct AwsS3Client {
    client: aws_sdk_s3::Client,
}

impl AwsS3Client {
    /// Uploads `first` as part 1, then keeps reading `body` in
    /// [`PUT_STREAM_CHUNK_SIZE`] chunks and uploading each as the next
    /// part until EOF. Returns the completed-part list for the caller to
    /// pass to `CompleteMultipartUpload`.
    async fn upload_parts(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        first: Vec<u8>,
        body: &mut (dyn AsyncRead + Send + Unpin),
    ) -> Result<Vec<aws_sdk_s3::types::CompletedPart>> {
        let mut parts = Vec::new();
        let mut part_number = 1i32;
        let mut chunk = first;
        loop {
            let out = self
                .client
                .upload_part()
                .bucket(bucket)
                .key(key)
                .upload_id(upload_id)
                .part_number(part_number)
                .body(aws_sdk_s3::primitives::ByteStream::from(chunk))
                .send()
                .await
                .map_err(|e| {
                    ArtifactError::Other(format!("artifacts: s3 multipart upload_part: {e}"))
                })?;
            let etag = out
                .e_tag()
                .ok_or_else(|| {
                    ArtifactError::Other("artifacts: s3 multipart upload_part: no etag".into())
                })?
                .to_string();
            parts.push(
                aws_sdk_s3::types::CompletedPart::builder()
                    .part_number(part_number)
                    .e_tag(etag)
                    .build(),
            );

            let next = read_chunk(body, PUT_STREAM_CHUNK_SIZE).await?;
            if next.is_empty() {
                break;
            }
            chunk = next;
            part_number += 1;
        }
        Ok(parts)
    }
}

#[async_trait]
impl S3Client for AwsS3Client {
    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        body: &mut (dyn AsyncRead + Send + Unpin),
    ) -> Result<()> {
        // Read at most one chunk into memory at a time rather than
        // buffering the whole payload up front — `helion-artifacts` exists
        // specifically to move multi-GB ML artifacts, so holding the full
        // payload in memory risks exhausting the uploading process. A
        // payload that fits in a single chunk goes through a plain (still
        // bounded) PutObject; anything larger streams part-by-part via a
        // server-side multipart upload, never holding more than one
        // chunk's worth of bytes at a time. Mirrors `s3.go`'s
        // `io.TeeReader`-into-`PutObject` streaming, adapted to the SDK's
        // lack of a non-`'static` streaming body type.
        let first = read_chunk(body, PUT_STREAM_CHUNK_SIZE).await?;
        if first.len() < PUT_STREAM_CHUNK_SIZE {
            self.client
                .put_object()
                .bucket(bucket)
                .key(key)
                .content_type("application/octet-stream")
                .body(aws_sdk_s3::primitives::ByteStream::from(first))
                .send()
                .await
                .map_err(|e| ArtifactError::Other(format!("artifacts: s3 put: {e}")))?;
            return Ok(());
        }

        let upload_id = self
            .client
            .create_multipart_upload()
            .bucket(bucket)
            .key(key)
            .content_type("application/octet-stream")
            .send()
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 multipart init: {e}")))?
            .upload_id()
            .ok_or_else(|| {
                ArtifactError::Other("artifacts: s3 multipart init: no upload id".into())
            })?
            .to_string();

        match self
            .upload_parts(bucket, key, &upload_id, first, body)
            .await
        {
            Ok(parts) => {
                let completed = aws_sdk_s3::types::CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build();
                self.client
                    .complete_multipart_upload()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .multipart_upload(completed)
                    .send()
                    .await
                    .map_err(|e| {
                        ArtifactError::Other(format!("artifacts: s3 multipart complete: {e}"))
                    })?;
                Ok(())
            }
            Err(e) => {
                let _ = self
                    .client
                    .abort_multipart_upload()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .send()
                    .await;
                Err(e)
            }
        }
    }

    async fn get_object(&self, bucket: &str, key: &str) -> Result<Pin<Box<dyn AsyncRead + Send>>> {
        let out = self
            .client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| match e.as_service_error() {
                Some(svc) if svc.is_no_such_key() => ArtifactError::NotFound,
                _ => ArtifactError::Other(format!("artifacts: s3: {e}")),
            })?;
        Ok(Box::pin(out.body.into_async_read()))
    }

    async fn stat_object(&self, bucket: &str, key: &str) -> Result<ObjectInfo> {
        let out = self
            .client
            .head_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| match e.as_service_error() {
                Some(svc) if svc.is_not_found() => ArtifactError::NotFound,
                _ => ArtifactError::Other(format!("artifacts: s3: {e}")),
            })?;
        let size = out.content_length().unwrap_or(0).max(0) as u64;
        let last_modified = out
            .last_modified()
            .and_then(|dt| SystemTime::try_from(dt.to_owned()).ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        Ok(ObjectInfo {
            size,
            last_modified,
        })
    }

    async fn remove_object(&self, bucket: &str, key: &str) -> Result<()> {
        self.client
            .delete_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 delete: {e}")))?;
        Ok(())
    }

    async fn presigned_put_object(
        &self,
        bucket: &str,
        key: &str,
        expiry: Duration,
    ) -> Result<String> {
        let presign_cfg = aws_sdk_s3::presigning::PresigningConfig::expires_in(expiry)
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 presign put: {e}")))?;
        let presigned = self
            .client
            .put_object()
            .bucket(bucket)
            .key(key)
            .presigned(presign_cfg)
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 presign put: {e}")))?;
        Ok(presigned.uri().to_string())
    }

    async fn create_multipart_upload(&self, bucket: &str, key: &str) -> Result<String> {
        let out = self
            .client
            .create_multipart_upload()
            .bucket(bucket)
            .key(key)
            .content_type("application/octet-stream")
            .send()
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 multipart init: {e}")))?;
        out.upload_id().map(str::to_string).ok_or_else(|| {
            ArtifactError::Other("artifacts: s3 multipart init: no upload id".into())
        })
    }

    async fn presign_upload_part(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        part_number: u32,
        expiry: Duration,
    ) -> Result<String> {
        let presign_cfg = aws_sdk_s3::presigning::PresigningConfig::expires_in(expiry)
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 presign part: {e}")))?;
        let presigned = self
            .client
            .upload_part()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(part_number as i32)
            .presigned(presign_cfg)
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 presign part: {e}")))?;
        Ok(presigned.uri().to_string())
    }

    async fn complete_multipart_upload(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
    ) -> Result<()> {
        let completed_parts: Vec<_> = parts
            .iter()
            .map(|p| {
                aws_sdk_s3::types::CompletedPart::builder()
                    .part_number(p.part_number as i32)
                    .e_tag(p.etag.clone())
                    .build()
            })
            .collect();
        let completed = aws_sdk_s3::types::CompletedMultipartUpload::builder()
            .set_parts(Some(completed_parts))
            .build();
        self.client
            .complete_multipart_upload()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(completed)
            .send()
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 multipart complete: {e}")))?;
        Ok(())
    }

    async fn abort_multipart_upload(&self, bucket: &str, key: &str, upload_id: &str) -> Result<()> {
        self.client
            .abort_multipart_upload()
            .bucket(bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
            .map_err(|e| ArtifactError::Other(format!("artifacts: s3 multipart abort: {e}")))?;
        Ok(())
    }
}

/// `S3Store` implements [`Store`] against an S3-compatible service.
pub struct S3Store {
    client: std::sync::Arc<dyn S3Client>,
    bucket: String,
}

impl S3Store {
    /// Dials the configured endpoint and returns a ready `S3Store`.
    /// Bucket existence is not checked here — the coordinator creates or
    /// verifies the bucket at startup; `S3Store` itself is oblivious.
    pub async fn new(cfg: S3Config) -> Result<Self> {
        if cfg.endpoint.is_empty() {
            return Err(ArtifactError::Other(
                "artifacts: s3 endpoint required".into(),
            ));
        }
        if cfg.bucket.is_empty() {
            return Err(ArtifactError::Other("artifacts: s3 bucket required".into()));
        }
        let scheme = if cfg.use_ssl { "https" } else { "http" };
        let endpoint_url = format!("{scheme}://{}", cfg.endpoint);

        // Loud warning when artifact traffic runs in the clear. Fine for
        // a local MinIO dev loop; a production deployment talking to a
        // real S3 endpoint without TLS is a harvest-now-decrypt-later
        // risk (see docs/security/crypto.md § 2). We do not *require*
        // TLS here — operators need the MinIO-over-HTTP escape hatch —
        // but this log line shows up every time a node starts, so a prod
        // misconfig is visible.
        if !cfg.use_ssl {
            tracing::warn!(
                endpoint = %cfg.endpoint,
                bucket = %cfg.bucket,
                hint = "set HELION_ARTIFACTS_S3_USE_SSL=1 in production",
                "artifacts: S3 backend configured without TLS",
            );
        }

        let region = if cfg.region.is_empty() {
            "us-east-1".to_string()
        } else {
            cfg.region.clone()
        };
        let creds = aws_credential_types::Credentials::new(
            cfg.access_key.clone(),
            cfg.secret_key.clone(),
            None,
            None,
            "helion-artifacts-s3-config",
        );
        // With BehaviorVersion::latest() (v2026_01_12 or later) the SDK uses its
        // hyper 1.x client with an aws-lc-rs rustls provider whose key exchange
        // list is hybrid first (rustls `prefer-post-quantum`), falling back to
        // classical groups. An older behavior version would select the legacy
        // rustls 0.21 + ring client, which has no hybrid group: do not pin one.
        let sdk_config = aws_config::SdkConfig::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region))
            .endpoint_url(endpoint_url)
            .credentials_provider(
                aws_credential_types::provider::SharedCredentialsProvider::new(creds),
            )
            .build();
        let s3_config = aws_sdk_s3::config::Builder::from(&sdk_config)
            // Path-style addressing (https://endpoint/bucket/key) is what
            // MinIO and most non-AWS S3-compatible backends expect;
            // virtual-hosted style requires DNS wildcarding the SDK
            // assumes is set up, which a local dev MinIO never has.
            .force_path_style(true)
            .build();
        let client = aws_sdk_s3::Client::from_conf(s3_config);

        Ok(Self {
            client: std::sync::Arc::new(AwsS3Client { client }),
            bucket: cfg.bucket,
        })
    }

    /// The bucket this store is bound to. Exposed for introspection.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    fn key_for_uri(&self, uri: &Uri) -> Result<String> {
        let rest = uri
            .0
            .strip_prefix("s3://")
            .ok_or(ArtifactError::InvalidUri)?;
        let (bucket, key) = rest.split_once('/').ok_or(ArtifactError::InvalidUri)?;
        if bucket != self.bucket || key.is_empty() {
            return Err(ArtifactError::InvalidUri);
        }
        Ok(key.to_string())
    }

    fn s3_uri(&self, key: &str) -> Uri {
        Uri(format!("s3://{}/{key}", self.bucket))
    }

    /// Streams the object at `key` and returns its SHA-256, the same
    /// fallback `Stat` uses on every backend in this crate (`LocalStore`
    /// also hashes by re-reading rather than trusting cached metadata).
    async fn stream_digest(&self, key: &str) -> Result<String> {
        let mut rc = self.client.get_object(&self.bucket, key).await?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = rc.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_lower(&hasher.finalize()))
    }
}

#[async_trait]
impl Store for S3Store {
    async fn put(
        &self,
        key: &str,
        reader: &mut (dyn AsyncRead + Send + Unpin),
        _size: Option<u64>,
    ) -> Result<Uri> {
        let rel = sanitize_key(key)?;
        self.client.put_object(&self.bucket, &rel, reader).await?;
        Ok(self.s3_uri(&rel))
    }

    async fn get(&self, uri: &Uri) -> Result<Pin<Box<dyn AsyncRead + Send>>> {
        let key = self.key_for_uri(uri)?;
        self.client.get_object(&self.bucket, &key).await
    }

    async fn stat(&self, uri: &Uri) -> Result<Metadata> {
        let key = self.key_for_uri(uri)?;
        let info = self.client.stat_object(&self.bucket, &key).await?;
        let digest = self.stream_digest(&key).await?;
        Ok(Metadata {
            size: info.size,
            sha256: digest,
            updated_at: info.last_modified,
        })
    }

    async fn delete(&self, uri: &Uri) -> Result<()> {
        let key = self.key_for_uri(uri)?;
        // S3's RemoveObject silently succeeds on missing keys, which does
        // not match the Store contract (Delete-missing -> NotFound).
        // Probe with stat first so we can return a faithful error.
        self.client.stat_object(&self.bucket, &key).await?;
        self.client.remove_object(&self.bucket, &key).await
    }
}

#[async_trait]
impl Presigner for S3Store {
    async fn presign_put(&self, key: &str, ttl: Duration) -> Result<String> {
        let rel = sanitize_key(key)?;
        self.client
            .presigned_put_object(&self.bucket, &rel, ttl)
            .await
    }
}

impl KeyUrier for S3Store {
    fn uri_for_key(&self, key: &str) -> Result<Uri> {
        let rel = sanitize_key(key)?;
        Ok(self.s3_uri(&rel))
    }
}

impl S3Store {
    /// Signs a PUT for the given part number/upload ID so the caller can
    /// upload that part's bytes directly to S3 without the coordinator
    /// proxying them. Not part of the [`Multiparter`] trait (which models
    /// a complete/abort lifecycle backends without out-of-band part
    /// signing can't offer) — mirrors `PresignUploadPart` in `s3.go`.
    pub async fn presign_upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        ttl: Duration,
    ) -> Result<String> {
        let rel = sanitize_key(key)?;
        if !(1..=MAX_MULTIPART_PARTS).contains(&part_number) {
            return Err(ArtifactError::InvalidPart);
        }
        self.client
            .presign_upload_part(&self.bucket, &rel, upload_id, part_number, ttl)
            .await
    }
}

#[async_trait]
impl Multiparter for S3Store {
    async fn create_multipart_upload(&self, key: &str) -> Result<String> {
        let rel = sanitize_key(key)?;
        self.client
            .create_multipart_upload(&self.bucket, &rel)
            .await
    }

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
    ) -> Result<Uri> {
        let rel = sanitize_key(key)?;
        if parts.is_empty() {
            return Err(ArtifactError::Other(
                "artifacts: s3 multipart complete: no parts".into(),
            ));
        }
        self.client
            .complete_multipart_upload(&self.bucket, &rel, upload_id, parts)
            .await?;
        Ok(self.s3_uri(&rel))
    }

    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<()> {
        let rel = sanitize_key(key)?;
        self.client
            .abort_multipart_upload(&self.bucket, &rel, upload_id)
            .await
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Wraps a `Vec<u8>` reader so each [`AsyncRead::poll_read`] only ever
/// returns a few bytes at a time, regardless of the caller's buffer size —
/// exercises [`read_chunk`]'s short-read loop the way a real socket would.
#[cfg(test)]
struct TrickleReader {
    data: std::io::Cursor<Vec<u8>>,
}

#[cfg(test)]
impl AsyncRead for TrickleReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut small = [0u8; 3];
        let mut limited = tokio::io::ReadBuf::new(&mut small);
        match std::pin::Pin::new(&mut self.data).poll_read(cx, &mut limited) {
            std::task::Poll::Ready(Ok(())) => {
                buf.put_slice(limited.filled());
                std::task::Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::io::AsyncReadExt;

    /// In-memory [`S3Client`] fake — mirrors `fakeS3` in `s3_test.go` so
    /// the contract tests below exercise `S3Store`'s logic the same way
    /// the Go suite does, without a live MinIO.
    #[derive(Default)]
    struct FakeS3 {
        objects: Mutex<HashMap<String, Vec<u8>>>,
        uploads: Mutex<HashMap<String, HashMap<u32, Vec<u8>>>>,
        next_id: Mutex<u32>,
    }

    impl FakeS3 {
        fn obj_key(bucket: &str, key: &str) -> String {
            format!("{bucket}/{key}")
        }

        /// Test helper standing in for the part of a real S3 PUT this
        /// fake doesn't otherwise model (presigned part URLs are
        /// signed-but-not-executed by this fake).
        fn put_part(&self, upload_id: &str, part_number: u32, data: Vec<u8>) {
            self.uploads
                .lock()
                .unwrap()
                .get_mut(upload_id)
                .expect("upload exists")
                .insert(part_number, data);
        }
    }

    #[async_trait]
    impl S3Client for FakeS3 {
        async fn put_object(
            &self,
            bucket: &str,
            key: &str,
            body: &mut (dyn AsyncRead + Send + Unpin),
        ) -> Result<()> {
            let mut buf = Vec::new();
            body.read_to_end(&mut buf).await?;
            self.objects
                .lock()
                .unwrap()
                .insert(Self::obj_key(bucket, key), buf);
            Ok(())
        }

        async fn get_object(
            &self,
            bucket: &str,
            key: &str,
        ) -> Result<Pin<Box<dyn AsyncRead + Send>>> {
            let data = self
                .objects
                .lock()
                .unwrap()
                .get(&Self::obj_key(bucket, key))
                .cloned()
                .ok_or(ArtifactError::NotFound)?;
            Ok(Box::pin(std::io::Cursor::new(data)))
        }

        async fn stat_object(&self, bucket: &str, key: &str) -> Result<ObjectInfo> {
            let len = self
                .objects
                .lock()
                .unwrap()
                .get(&Self::obj_key(bucket, key))
                .map(|d| d.len() as u64)
                .ok_or(ArtifactError::NotFound)?;
            Ok(ObjectInfo {
                size: len,
                last_modified: SystemTime::now(),
            })
        }

        async fn remove_object(&self, bucket: &str, key: &str) -> Result<()> {
            self.objects
                .lock()
                .unwrap()
                .remove(&Self::obj_key(bucket, key));
            Ok(())
        }

        async fn presigned_put_object(
            &self,
            bucket: &str,
            key: &str,
            _expiry: Duration,
        ) -> Result<String> {
            Ok(format!(
                "https://example-s3.test/{bucket}/{key}?presigned=1"
            ))
        }

        async fn create_multipart_upload(&self, _bucket: &str, _key: &str) -> Result<String> {
            let mut next_id = self.next_id.lock().unwrap();
            *next_id += 1;
            let id = format!("upload-{next_id}");
            self.uploads
                .lock()
                .unwrap()
                .insert(id.clone(), HashMap::new());
            Ok(id)
        }

        async fn presign_upload_part(
            &self,
            bucket: &str,
            key: &str,
            upload_id: &str,
            part_number: u32,
            _expiry: Duration,
        ) -> Result<String> {
            Ok(format!(
                "https://example-s3.test/{bucket}/{key}?partNumber={part_number}&uploadId={upload_id}"
            ))
        }

        async fn complete_multipart_upload(
            &self,
            bucket: &str,
            key: &str,
            upload_id: &str,
            parts: &[CompletedPart],
        ) -> Result<()> {
            let mut uploads = self.uploads.lock().unwrap();
            let by_part = uploads.remove(upload_id).ok_or(ArtifactError::NotFound)?;
            let mut sorted = parts.to_vec();
            sorted.sort_by_key(|p| p.part_number);
            let mut buf = Vec::new();
            for p in &sorted {
                let part = by_part
                    .get(&p.part_number)
                    .ok_or_else(|| ArtifactError::Other("fake s3: missing part".into()))?;
                buf.extend_from_slice(part);
            }
            self.objects
                .lock()
                .unwrap()
                .insert(Self::obj_key(bucket, key), buf);
            Ok(())
        }

        async fn abort_multipart_upload(
            &self,
            _bucket: &str,
            _key: &str,
            upload_id: &str,
        ) -> Result<()> {
            self.uploads
                .lock()
                .unwrap()
                .remove(upload_id)
                .ok_or(ArtifactError::NotFound)?;
            Ok(())
        }
    }

    fn new_s3() -> (S3Store, std::sync::Arc<FakeS3>) {
        let fake = std::sync::Arc::new(FakeS3::default());
        let store = S3Store {
            client: fake.clone(),
            bucket: "helion".to_string(),
        };
        (store, fake)
    }

    #[tokio::test]
    async fn put_get_round_trip() {
        let (s, _) = new_s3();
        let payload = b"hello s3".to_vec();
        let uri = s
            .put(
                "run/1/model.pt",
                &mut std::io::Cursor::new(payload.clone()),
                Some(8),
            )
            .await
            .unwrap();
        assert_eq!(uri.0, "s3://helion/run/1/model.pt");

        let mut rc = s.get(&uri).await.unwrap();
        let mut got = Vec::new();
        rc.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, payload);
    }

    #[tokio::test]
    async fn stat_returns_size_and_digest() {
        let (s, _) = new_s3();
        let payload = b"contract-check payload".to_vec();
        let uri = s
            .put(
                "contract/roundtrip",
                &mut std::io::Cursor::new(payload.clone()),
                Some(payload.len() as u64),
            )
            .await
            .unwrap();
        let meta = s.stat(&uri).await.unwrap();
        assert_eq!(meta.size, payload.len() as u64);
        let want_digest = {
            let mut h = Sha256::new();
            h.update(&payload);
            hex_lower(&h.finalize())
        };
        assert_eq!(meta.sha256, want_digest);
    }

    #[tokio::test]
    async fn delete_then_get_and_stat_return_not_found() {
        let (s, _) = new_s3();
        let payload = b"bye".to_vec();
        let uri = s
            .put("k", &mut std::io::Cursor::new(payload.clone()), Some(3))
            .await
            .unwrap();
        s.delete(&uri).await.unwrap();

        assert!(matches!(s.get(&uri).await, Err(ArtifactError::NotFound)));
        assert!(matches!(s.stat(&uri).await, Err(ArtifactError::NotFound)));
        assert!(matches!(s.delete(&uri).await, Err(ArtifactError::NotFound)));
    }

    #[tokio::test]
    async fn put_empty_payload_round_trips() {
        let (s, _) = new_s3();
        let uri = s
            .put(
                "empty",
                &mut std::io::Cursor::new(Vec::<u8>::new()),
                Some(0),
            )
            .await
            .unwrap();
        let mut rc = s.get(&uri).await.unwrap();
        let mut got = Vec::new();
        rc.read_to_end(&mut got).await.unwrap();
        assert!(got.is_empty());
    }

    #[tokio::test]
    async fn key_for_uri_rejects_wrong_bucket() {
        let (s, _) = new_s3();
        let uri = Uri("s3://other-bucket/some/key".to_string());
        assert!(matches!(s.get(&uri).await, Err(ArtifactError::InvalidUri)));
    }

    #[tokio::test]
    async fn key_for_uri_rejects_non_s3_uri() {
        let (s, _) = new_s3();
        let uri = Uri("file:///some/key".to_string());
        assert!(matches!(s.get(&uri).await, Err(ArtifactError::InvalidUri)));
    }

    #[tokio::test]
    async fn presign_put_returns_url() {
        let (s, _) = new_s3();
        let url = s
            .presign_put("run/1/model.pt", Duration::from_secs(60))
            .await
            .unwrap();
        assert!(url.contains("run/1/model.pt"));
    }

    #[tokio::test]
    async fn uri_for_key_matches_put_uri() {
        let (s, _) = new_s3();
        let uri = s.uri_for_key("run/1/model.pt").unwrap();
        assert_eq!(uri.0, "s3://helion/run/1/model.pt");
    }

    #[tokio::test]
    async fn multipart_round_trip() {
        let (s, fake) = new_s3();
        let upload_id = s.create_multipart_upload("big/file.bin").await.unwrap();

        let part1 = b"first-half-".to_vec();
        let part2 = b"second-half".to_vec();
        fake.put_part(&upload_id, 1, part1.clone());
        fake.put_part(&upload_id, 2, part2.clone());

        let parts = vec![
            CompletedPart {
                part_number: 1,
                etag: "ignored-by-fake".to_string(),
            },
            CompletedPart {
                part_number: 2,
                etag: "ignored-by-fake".to_string(),
            },
        ];
        let uri = s
            .complete_multipart_upload("big/file.bin", &upload_id, &parts)
            .await
            .unwrap();
        assert_eq!(uri.0, "s3://helion/big/file.bin");

        let mut rc = s.get(&uri).await.unwrap();
        let mut got = Vec::new();
        rc.read_to_end(&mut got).await.unwrap();
        let mut want = part1;
        want.extend_from_slice(&part2);
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn multipart_complete_rejects_empty_parts() {
        let (s, _) = new_s3();
        let upload_id = s.create_multipart_upload("k").await.unwrap();
        let result = s.complete_multipart_upload("k", &upload_id, &[]).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn multipart_abort_then_complete_fails() {
        let (s, _) = new_s3();
        let upload_id = s.create_multipart_upload("k").await.unwrap();
        s.abort_multipart_upload("k", &upload_id).await.unwrap();
        let parts = vec![CompletedPart {
            part_number: 1,
            etag: "x".to_string(),
        }];
        assert!(matches!(
            s.complete_multipart_upload("k", &upload_id, &parts).await,
            Err(ArtifactError::NotFound)
        ));
    }

    #[tokio::test]
    async fn presign_upload_part_rejects_invalid_part_number() {
        let (s, _) = new_s3();
        let upload_id = s.create_multipart_upload("k").await.unwrap();
        assert!(matches!(
            s.presign_upload_part("k", &upload_id, 0, Duration::from_secs(60))
                .await,
            Err(ArtifactError::InvalidPart)
        ));
        assert!(matches!(
            s.presign_upload_part(
                "k",
                &upload_id,
                MAX_MULTIPART_PARTS + 1,
                Duration::from_secs(60)
            )
            .await,
            Err(ArtifactError::InvalidPart)
        ));
    }

    #[tokio::test]
    async fn put_rejects_invalid_key() {
        let (s, _) = new_s3();
        let result = s
            .put(
                "../escape",
                &mut std::io::Cursor::new(Vec::<u8>::new()),
                Some(0),
            )
            .await;
        assert!(matches!(result, Err(ArtifactError::InvalidKey)));
    }

    #[tokio::test]
    async fn read_chunk_returns_full_chunk_when_available() {
        let mut reader = std::io::Cursor::new(vec![7u8; 10]);
        let chunk = read_chunk(&mut reader, 4).await.unwrap();
        assert_eq!(chunk.len(), 4);
        assert_eq!(chunk, vec![7u8; 4]);
    }

    #[tokio::test]
    async fn read_chunk_returns_short_chunk_at_eof() {
        let mut reader = std::io::Cursor::new(vec![1, 2, 3]);
        let chunk = read_chunk(&mut reader, 10).await.unwrap();
        assert_eq!(chunk, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn read_chunk_returns_empty_at_eof() {
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let chunk = read_chunk(&mut reader, 10).await.unwrap();
        assert!(chunk.is_empty());
    }

    #[tokio::test]
    async fn read_chunk_loops_over_short_reads_to_fill_the_chunk() {
        let payload: Vec<u8> = (0u8..20).collect();
        let mut reader = TrickleReader {
            data: std::io::Cursor::new(payload.clone()),
        };
        let chunk = read_chunk(&mut reader, payload.len()).await.unwrap();
        assert_eq!(chunk, payload);
    }
}
