//! Backend-agnostic artifact store contract. Ported from `store.go`.
//!
//! Where the Go interface used a `-1` sentinel for "size unknown" and
//! type-asserted an implementation for optional capabilities (`Presigner`,
//! `KeyURIer`, `Multiparter`, ...), this module uses `Option<u64>` for the
//! former and separate traits an implementation opts into for the latter —
//! callers that need a capability take `&dyn Multiparter` etc. rather than
//! downcasting a `&dyn Store`.

use std::fmt;
use std::pin::Pin;
use std::time::SystemTime;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// An opaque artifact reference, e.g. `file:///var/lib/helion/artifacts/run-42/model.pt`.
/// Only the [`Store`] that produced a `Uri` is guaranteed to understand it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Uri(pub String);

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Metadata describes a stored artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    pub size: u64,
    pub sha256: String,
    pub updated_at: SystemTime,
}

/// Sentinel errors returned by [`Store`] implementations.
#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("artifacts: not found")]
    NotFound,
    #[error("artifacts: invalid key")]
    InvalidKey,
    #[error("artifacts: invalid part number")]
    InvalidPart,
    #[error("artifacts: invalid uri")]
    InvalidUri,
    #[error("artifacts: sha256 mismatch")]
    ChecksumMismatch,
    #[error("artifacts: size mismatch: declared {declared}, wrote {wrote}")]
    SizeMismatch { declared: u64, wrote: u64 },
    #[error("artifacts: {0}")]
    Other(String),
    #[error("artifacts: io: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ArtifactError>;

/// Bounds the number of parts a multipart upload may have. 10000 matches
/// the S3 hard limit; backends enforce the same ceiling for consistency.
pub const MAX_MULTIPART_PARTS: u32 = 10000;

/// Describes one successfully-uploaded part, as reported back by the
/// caller when finishing a multipart upload. `part_number` is 1-based,
/// matching S3's convention.
#[derive(Debug, Clone)]
pub struct CompletedPart {
    pub part_number: u32,
    pub etag: String,
}

/// The artifact store backend contract. Implementations must be safe for
/// concurrent use (`Send + Sync`).
#[async_trait]
pub trait Store: Send + Sync {
    /// Writes the bytes read from `reader` under `key` and returns the
    /// resulting URI. `size` is `None` if unknown, in which case the
    /// store must still read to EOF.
    async fn put(
        &self,
        key: &str,
        reader: &mut (dyn AsyncRead + Send + Unpin),
        size: Option<u64>,
    ) -> Result<Uri>;

    /// Opens the artifact at `uri` for reading.
    async fn get(&self, uri: &Uri) -> Result<Pin<Box<dyn AsyncRead + Send>>>;

    /// Returns metadata for the artifact at `uri`, or [`ArtifactError::NotFound`].
    async fn stat(&self, uri: &Uri) -> Result<Metadata>;

    /// Removes the artifact at `uri`. Deleting a non-existent URI returns
    /// [`ArtifactError::NotFound`].
    async fn delete(&self, uri: &Uri) -> Result<()>;
}

/// Implemented by backends that can mint a one-shot upload URL the caller
/// can use directly without the coordinator mediating the byte transfer.
#[async_trait]
pub trait Presigner: Send + Sync {
    async fn presign_put(&self, key: &str, ttl: std::time::Duration) -> Result<String>;
}

/// Implemented by backends that can compute the final URI a key will
/// resolve to, without performing any I/O.
pub trait KeyUrier {
    fn uri_for_key(&self, key: &str) -> Result<Uri>;
}

/// Implemented by backends that support large-object uploads via the
/// multipart protocol: initiate, write parts independently, then
/// complete or abort.
#[async_trait]
pub trait Multiparter: Send + Sync {
    async fn create_multipart_upload(&self, key: &str) -> Result<String>;

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[CompletedPart],
    ) -> Result<Uri>;

    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<()>;
}

/// Implemented by backends with no out-of-band part-signing mechanism —
/// the caller must proxy each part's bytes itself.
#[async_trait]
pub trait PartPutter: Send + Sync {
    async fn put_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        reader: &mut (dyn AsyncRead + Send + Unpin),
        size: Option<u64>,
    ) -> Result<String>;
}

/// Streams the artifact at `uri` into `dst`, computing a rolling SHA-256
/// as each chunk passes through. On EOF the digest is compared to
/// `expected_hex` (case-insensitive); a mismatch returns
/// [`ArtifactError::ChecksumMismatch`]. The number of bytes written is
/// returned in both the success and mismatch cases — callers are
/// expected to truncate/unlink `dst` on mismatch.
///
/// `max_bytes` bounds the object size. `None` means no caller cap. A
/// `Some` value returns an error if the backend produces more bytes than
/// expected.
pub async fn get_and_verify_to(
    store: &dyn Store,
    uri: &Uri,
    expected_hex: &str,
    max_bytes: Option<u64>,
    dst: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<u64> {
    if expected_hex.is_empty() {
        return Err(ArtifactError::Other(
            "GetAndVerifyTo requires expected sha256".into(),
        ));
    }
    let mut src = store.get(uri).await?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if let Some(max) = max_bytes {
            if total > max {
                return Err(ArtifactError::Other(format!("GetAndVerifyTo size > {max}")));
            }
        }
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n]).await?;
    }

    let digest = hex_lower(&hasher.finalize());
    if !digest.eq_ignore_ascii_case(expected_hex) {
        return Err(ArtifactError::ChecksumMismatch);
    }
    Ok(total)
}

/// Reads the artifact at `uri` and returns its bytes only if their
/// SHA-256 matches `expected_hex`. Convenience wrapper around
/// [`get_and_verify_to`] for small artifacts; for multi-GB downloads use
/// `get_and_verify_to` with a file writer to avoid holding everything in
/// memory.
pub async fn get_and_verify(
    store: &dyn Store,
    uri: &Uri,
    expected_hex: &str,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    get_and_verify_to(store, uri, expected_hex, max_bytes, &mut buf).await?;
    Ok(buf)
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Bounds the accepted key length. S3 permits up to 1024 bytes; local
/// paths have tighter OS limits, but both backends share this ceiling
/// for consistency (matches `MaxKeyLength` in `local.go`/`s3.go`).
pub const MAX_KEY_LENGTH: usize = 1024;

/// Rejects keys that would let a caller write outside a backend's root
/// (absolute paths, "..", empty segments), keys containing NUL/control
/// bytes, backslashes, or Windows drive letters, plus oversize keys.
/// Returns a cleaned, relative, forward-slash path. Shared by every
/// backend (`local.rs`, `s3.rs`) so they agree on what's a valid key —
/// ported from `sanitizeKey` in `local.go`, used by both `local.go` and
/// `s3.go` in the Go original.
pub(crate) fn sanitize_key(key: &str) -> Result<String> {
    if key.is_empty() || key.len() > MAX_KEY_LENGTH {
        return Err(ArtifactError::InvalidKey);
    }
    if key
        .bytes()
        .any(|b| b == 0 || b < 0x20 || b == 0x7f || b == b'\\')
    {
        return Err(ArtifactError::InvalidKey);
    }
    if key.starts_with('/') {
        return Err(ArtifactError::InvalidKey);
    }
    if key.len() >= 2 && key.as_bytes()[1] == b':' {
        return Err(ArtifactError::InvalidKey);
    }
    let mut segs = Vec::new();
    for seg in key.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err(ArtifactError::InvalidKey),
            s => segs.push(s),
        }
    }
    if segs.is_empty() {
        return Err(ArtifactError::InvalidKey);
    }
    Ok(segs.join("/"))
}

/// Reports whether `uri` ends with the location a store returns for `key`.
/// `LocalStore` percent-encodes the path of its `file://` uris and `S3Store`
/// writes the key raw into `s3://bucket/key`, so a raw string comparison
/// would drop a legitimate output (a key with a space, `%` or a non-ASCII
/// letter) and report it as an attack. The expected key is encoded here; the
/// reported uri is never decoded. This is a suffix match, so it cannot tell
/// which store or bucket the uri points into. Any other scheme, or a key that
/// fails `sanitize_key`, is `false`.
pub fn uri_has_key(uri: &str, key: &str) -> bool {
    let Ok(clean) = sanitize_key(key) else {
        return false;
    };
    let tail = if uri.starts_with("file://") {
        crate::local::percent_encode(&clean)
    } else if uri.starts_with("s3://") {
        clean
    } else {
        return false;
    };
    uri.strip_suffix(tail.as_str())
        .is_some_and(|rest| rest.ends_with('/'))
}
