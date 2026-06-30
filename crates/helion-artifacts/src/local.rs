//! `LocalStore` — a filesystem-backed [`Store`]. Holds artifacts under a
//! single root directory and returns `file://` URIs into that root. Ported
//! from `local.go`.
//!
//! Concurrency: `put` is atomic via tempfile+rename on the same volume;
//! callers writing the same key concurrently will see last-writer-wins.
//! `get`/`stat`/`delete` hold no locks — the OS handles file locking.

use std::path::{Path, PathBuf};
use std::pin::Pin;

use async_trait::async_trait;
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::store::{
    ArtifactError, CompletedPart, KeyUrier, Metadata, Multiparter, PartPutter, Result, Store, Uri,
    MAX_MULTIPART_PARTS,
};

/// Bounds the accepted key length. S3 permits up to 1024 bytes; local
/// paths have tighter OS limits. 1024 matches the S3 ceiling and is well
/// below any OS `PATH_MAX` we care about once joined to root.
pub const MAX_KEY_LENGTH: usize = 1024;

const MULTIPART_ROOT: &str = ".multipart";

/// Stores artifacts on the local filesystem.
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    /// Creates a `LocalStore` rooted at `dir`. `dir` is created if it does
    /// not exist. The returned root is always absolute so URI translation
    /// is unambiguous.
    pub async fn new(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        if dir.as_os_str().is_empty() {
            return Err(ArtifactError::Other("local store root is required".into()));
        }
        let abs = std::path::absolute(dir)
            .map_err(|e| ArtifactError::Other(format!("resolve root: {e}")))?;
        // 0o700: the artifact root may hold model checkpoints, training
        // data, and the full set of job IDs on the host. World-readable
        // permissions would leak that metadata to any unprivileged user
        // on a shared machine.
        create_dir_private(&abs).await?;
        Ok(Self { root: abs })
    }

    /// The absolute root directory. Exposed for tests and for the
    /// coordinator's `/readyz` introspection.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn multipart_dir(&self, upload_id: &str) -> PathBuf {
        self.root.join(MULTIPART_ROOT).join(upload_id)
    }

    /// Validates that `upload_id` is well-formed (so it can never be used
    /// to escape `MULTIPART_ROOT` via "..", separators, etc) and that its
    /// scratch directory actually exists.
    async fn valid_multipart_dir(&self, upload_id: &str) -> Result<PathBuf> {
        if upload_id.len() != 32 || !upload_id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(ArtifactError::NotFound);
        }
        let dir = self.multipart_dir(upload_id);
        match fs::metadata(&dir).await {
            Ok(_) => Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ArtifactError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    fn part_path(dir: &Path, part_number: u32) -> PathBuf {
        dir.join(format!("part-{part_number:06}"))
    }

    fn path_for_uri(&self, uri: &Uri) -> Result<PathBuf> {
        let path = uri
            .0
            .strip_prefix("file://")
            .ok_or(ArtifactError::InvalidUri)?;
        let mut path = percent_decode(path);
        // On Windows, file_uri encodes "C:\foo" as "/C:/foo" (a leading
        // slash before the drive letter, mirroring how Go's url.Parse
        // represents "file:///C:/foo"). Trim it so the path is recognised
        // as drive-absolute rather than root-of-current-drive-relative.
        let bytes = path.as_bytes();
        if bytes.len() > 2 && bytes[0] == b'/' && bytes[2] == b':' {
            path = path[1..].to_string();
        }
        let path = PathBuf::from(path);
        let resolved = std::path::absolute(&path).map_err(|_| ArtifactError::InvalidUri)?;
        let root_with_sep = {
            let mut s = self.root.clone().into_os_string();
            s.push(std::path::MAIN_SEPARATOR.to_string());
            s
        };
        if !resolved
            .clone()
            .into_os_string()
            .to_string_lossy()
            .to_string()
            .starts_with(&root_with_sep.to_string_lossy().to_string())
        {
            return Err(ArtifactError::InvalidUri);
        }
        Ok(resolved)
    }
}

#[async_trait]
impl Store for LocalStore {
    async fn put(
        &self,
        key: &str,
        reader: &mut (dyn AsyncRead + Send + Unpin),
        size: Option<u64>,
    ) -> Result<Uri> {
        let rel = sanitize_key(key)?;
        let full = self.root.join(&rel);
        if let Some(parent) = full.parent() {
            create_dir_private(parent).await?;
        }
        let (tmp_path, mut tmp) =
            create_tempfile(full.parent().unwrap(), "helion-artifact").await?;
        let n = match copy_checked(reader, &mut tmp).await {
            Ok(n) => n,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(e);
            }
        };
        if let Some(size) = size {
            if n != size {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(ArtifactError::SizeMismatch {
                    declared: size,
                    wrote: n,
                });
            }
        }
        if let Err(e) = tmp.sync_all().await {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        drop(tmp);
        if let Err(e) = fs::rename(&tmp_path, &full).await {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        Ok(file_uri(&full))
    }

    async fn get(&self, uri: &Uri) -> Result<Pin<Box<dyn AsyncRead + Send>>> {
        let path = self.path_for_uri(uri)?;
        match fs::File::open(&path).await {
            Ok(f) => Ok(Box::pin(f)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ArtifactError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    async fn stat(&self, uri: &Uri) -> Result<Metadata> {
        let path = self.path_for_uri(uri)?;
        let info = match fs::metadata(&path).await {
            Ok(i) => i,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ArtifactError::NotFound)
            }
            Err(e) => return Err(e.into()),
        };
        let mut f = fs::File::open(&path).await?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(Metadata {
            size: info.len(),
            sha256: hex_lower(&hasher.finalize()),
            updated_at: info.modified()?,
        })
    }

    async fn delete(&self, uri: &Uri) -> Result<()> {
        let path = self.path_for_uri(uri)?;
        match fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ArtifactError::NotFound),
            Err(e) => Err(e.into()),
        }
    }
}

impl KeyUrier for LocalStore {
    fn uri_for_key(&self, key: &str) -> Result<Uri> {
        let rel = sanitize_key(key)?;
        Ok(file_uri(&self.root.join(rel)))
    }
}

#[async_trait]
impl Multiparter for LocalStore {
    async fn create_multipart_upload(&self, key: &str) -> Result<String> {
        sanitize_key(key)?;
        let mut buf = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut buf);
        let upload_id = hex_lower(&buf);
        create_dir_private(&self.multipart_dir(&upload_id)).await?;
        Ok(upload_id)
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
                "local multipart complete: no parts".into(),
            ));
        }
        let dir = self.valid_multipart_dir(upload_id).await?;

        let mut sorted: Vec<&CompletedPart> = parts.iter().collect();
        sorted.sort_by_key(|p| p.part_number);

        let full = self.root.join(&rel);
        if let Some(parent) = full.parent() {
            create_dir_private(parent).await?;
        }
        let (tmp_path, mut tmp) =
            create_tempfile(full.parent().unwrap(), "helion-artifact").await?;

        for p in &sorted {
            let pf_path = Self::part_path(&dir, p.part_number);
            let mut pf = match fs::File::open(&pf_path).await {
                Ok(f) => f,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path).await;
                    return Err(e.into());
                }
            };
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = match pf.read(&mut buf).await {
                    Ok(n) => n,
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_path).await;
                        return Err(e.into());
                    }
                };
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                if let Err(e) = tmp.write_all(&buf[..n]).await {
                    let _ = fs::remove_file(&tmp_path).await;
                    return Err(e.into());
                }
            }
            let etag = hex_lower(&hasher.finalize());
            if !etag.eq_ignore_ascii_case(&p.etag) {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(ArtifactError::Other(format!(
                    "part {} etag mismatch",
                    p.part_number
                )));
            }
        }

        if let Err(e) = tmp.sync_all().await {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        drop(tmp);
        if let Err(e) = fs::rename(&tmp_path, &full).await {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        let _ = fs::remove_dir_all(&dir).await;
        Ok(file_uri(&full))
    }

    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<()> {
        sanitize_key(key)?;
        let dir = self.valid_multipart_dir(upload_id).await?;
        fs::remove_dir_all(&dir).await?;
        Ok(())
    }
}

#[async_trait]
impl PartPutter for LocalStore {
    async fn put_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        reader: &mut (dyn AsyncRead + Send + Unpin),
        size: Option<u64>,
    ) -> Result<String> {
        sanitize_key(key)?;
        if !(1..=MAX_MULTIPART_PARTS).contains(&part_number) {
            return Err(ArtifactError::InvalidPart);
        }
        let dir = self.valid_multipart_dir(upload_id).await?;

        let (tmp_path, mut tmp) = create_tempfile(&dir, "part").await?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut n: u64 = 0;
        loop {
            let read = match reader.read(&mut buf).await {
                Ok(r) => r,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_path).await;
                    return Err(e.into());
                }
            };
            if read == 0 {
                break;
            }
            n += read as u64;
            hasher.update(&buf[..read]);
            if let Err(e) = tmp.write_all(&buf[..read]).await {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(e.into());
            }
        }
        if let Some(size) = size {
            if n != size {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(ArtifactError::SizeMismatch {
                    declared: size,
                    wrote: n,
                });
            }
        }
        if let Err(e) = tmp.sync_all().await {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        drop(tmp);
        let etag = hex_lower(&hasher.finalize());
        if let Err(e) = fs::rename(&tmp_path, Self::part_path(&dir, part_number)).await {
            let _ = fs::remove_file(&tmp_path).await;
            return Err(e.into());
        }
        Ok(etag)
    }
}

async fn create_dir_private(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        fs::set_permissions(dir, perms).await?;
    }
    Ok(())
}

async fn create_tempfile(dir: &Path, prefix: &str) -> Result<(PathBuf, fs::File)> {
    let mut rng_buf = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut rng_buf);
    let name = format!(".{prefix}-{}.tmp", hex_lower(&rng_buf));
    let path = dir.join(name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(&path).await?;
    Ok((path, f))
}

async fn copy_checked(
    reader: &mut (dyn AsyncRead + Send + Unpin),
    dst: &mut fs::File,
) -> Result<u64> {
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).await?;
        total += n as u64;
    }
    Ok(total)
}

/// Rejects keys that would let a caller write outside the store root
/// (absolute paths, "..", empty segments), keys containing NUL/control
/// bytes, backslashes, or Windows drive letters, plus oversize keys.
/// Returns a cleaned, relative, forward-slash path safe to join onto root.
fn sanitize_key(key: &str) -> Result<String> {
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

fn file_uri(path: &Path) -> Uri {
    let p = path
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    let p = if p.starts_with('/') {
        p
    } else {
        format!("/{p}")
    };
    Uri(format!("file://{}", percent_encode(&p)))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}
