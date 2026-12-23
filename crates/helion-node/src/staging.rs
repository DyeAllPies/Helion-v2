//! Bridges the artifact store and the runtime. Ported from
//! `internal/staging` (`staging.go`, `sweep.go`).
//!
//! A job's dispatch carries `ArtifactBinding`s that name, URI, and
//! working-directory-relative path each input/output, but none of the
//! actual bytes. The node agent needs to:
//!
//!  1. Mint a working directory (unless the dispatch specified one).
//!  2. For each input, download the artifact from the store to
//!     `<workdir>/<local_path>` and expose `HELION_INPUT_<NAME>` to the
//!     job's env.
//!  3. Invoke the runtime (left to the caller — `Stager` only prepares
//!     and finalizes).
//!  4. For each declared output, upload `<workdir>/<local_path>` back to
//!     the store (only on success) and report the resulting URI.
//!  5. Tear the working directory down, unless the operator asked to
//!     keep it for debugging.
//!
//! Unlike the Go original's explicit `Cleanup()` (called via `defer`,
//! safe to call more than once), workdir teardown here rides on
//! `Prepared`'s `Drop` impl: a `Prepare` that fails partway drops its
//! half-built `Prepared` and the directory goes with it, and a
//! successful `Finalize` consumes `Prepared` by value so the same Drop
//! fires exactly once after upload. No manual rollback closure needed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use helion_artifacts::{ArtifactError, Store, Uri};
use helion_proto::ArtifactBinding;
use thiserror::Error;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

/// Caps a single input download so a malicious or misconfigured
/// artifact cannot fill the node's disk. Applied per binding; total
/// job budget is this x len(inputs).
pub const MAX_INPUT_DOWNLOAD_BYTES: u64 = 2 << 30; // 2 GiB

/// Caps a single output upload for the same reason.
pub const MAX_OUTPUT_UPLOAD_BYTES: u64 = 2 << 30; // 2 GiB

/// Age threshold [`Stager::sweep_stale_workdirs`] uses when the caller
/// does not supply one. One hour comfortably covers any job that could
/// still be in flight while reclaiming orphans from a crash hours ago.
pub const DEFAULT_SWEEP_AGE: Duration = Duration::from_secs(3600);

/// Interval between periodic sweep passes, run from `main.rs`'s
/// background loop. Independent of [`DEFAULT_SWEEP_AGE`] (how stale a
/// workdir must be) — this is how often we check.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(600);

#[derive(Debug, Error)]
pub enum StagingError {
    #[error("staging: {0}")]
    Other(String),
    #[error("staging: io: {0}")]
    Io(#[from] std::io::Error),
    #[error("staging: store: {0}")]
    Store(#[from] ArtifactError),
}

type Result<T> = std::result::Result<T, StagingError>;

/// Device and inode of a directory, which name it however its path changes.
type DirId = (u64, u64);

fn other(msg: impl Into<String>) -> StagingError {
    StagingError::Other(msg.into())
}

/// Resolved upload, returned per successful output by [`Stager::finalize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOutput {
    pub name: String,
    pub uri: Uri,
    pub size: u64,
    pub sha256: String,
    pub local_path: String,
}

/// Prepares working directories, stages inputs, and finalizes outputs
/// against an artifact [`Store`]. One `Stager` per node agent.
pub struct Stager {
    store: Arc<dyn Store>,
    work_root: PathBuf,
    keep: bool,
}

impl Stager {
    /// Places per-job working directories under `work_root`. If
    /// `work_root` is empty, falls back to the OS temp directory with a
    /// `helion-jobs` suffix.
    pub fn new(store: Arc<dyn Store>, work_root: impl Into<PathBuf>, keep_workdir: bool) -> Self {
        let work_root = work_root.into();
        let work_root = if work_root.as_os_str().is_empty() {
            std::env::temp_dir().join("helion-jobs")
        } else {
            work_root
        };
        Self {
            store,
            work_root,
            keep: keep_workdir,
        }
    }

    /// Creates the working directory (if `working_dir` is empty) and
    /// stages every input. Returns a [`Prepared`] handle; dropping it
    /// (explicitly, or via [`Stager::finalize`] consuming it) removes
    /// the working directory unless `keep_workdir` was set.
    ///
    /// On any failure the partially-built `Prepared` is dropped before
    /// returning, so no half-staged workdir survives a failed `prepare`.
    pub async fn prepare(
        &self,
        job_id: &str,
        working_dir: &str,
        inputs: &[ArtifactBinding],
        outputs: &[ArtifactBinding],
    ) -> Result<Prepared> {
        let (workdir, workdir_id) = self.mint_workdir(job_id, working_dir)?;

        let mut prepared = Prepared {
            working_dir: workdir,
            workdir_id,
            env_additions: HashMap::with_capacity(inputs.len() + outputs.len()),
            job_id: job_id.to_string(),
            outputs: outputs.to_vec(),
            keep: self.keep,
        };

        for input in inputs {
            let dest = match safe_join(&prepared.working_dir, &input.local_path) {
                Ok(d) => d,
                Err(e) => return Err(other(format!("input {}: {e}", input.name))),
            };
            if let Err(e) = self.download(input, &dest).await {
                return Err(other(format!("input {}: {e}", input.name)));
            }
            prepared.env_additions.insert(
                format!("HELION_INPUT_{}", input.name),
                path_to_string(&dest),
            );
        }

        for output in outputs {
            let dest = match safe_join(&prepared.working_dir, &output.local_path) {
                Ok(d) => d,
                Err(e) => return Err(other(format!("output {}: {e}", output.name))),
            };
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| other(format!("output {}: mkdir: {e}", output.name)))?;
            }
            prepared.env_additions.insert(
                format!("HELION_OUTPUT_{}", output.name),
                path_to_string(&dest),
            );
        }

        Ok(prepared)
    }

    /// Uploads every declared output (unless `run_succeeded` is false,
    /// in which case it only cleans up) and returns the resolved URIs.
    /// Always consumes `prepared`, tearing down its working directory.
    pub async fn finalize(
        &self,
        prepared: Prepared,
        run_succeeded: bool,
    ) -> Result<Vec<ResolvedOutput>> {
        if !run_succeeded {
            return Ok(Vec::new());
        }

        let mut resolved = Vec::with_capacity(prepared.outputs.len());
        for output in &prepared.outputs {
            let r = self
                .upload(
                    &prepared.job_id,
                    output,
                    &prepared.working_dir,
                    prepared.workdir_id,
                )
                .await
                .map_err(|e| other(format!("output {}: {e}", output.name)))?;
            resolved.push(r);
        }
        Ok(resolved)
    }

    /// Removes every direct child of `work_root` whose mtime is older
    /// than `max_age` (falls back to [`DEFAULT_SWEEP_AGE`] if zero).
    /// Returns the number of entries removed. Safe to call on an
    /// empty/non-existent `work_root` (returns `Ok(0)`), and safe to
    /// run concurrently with active `Stager`s on the same root — only
    /// stale-mtime entries are touched.
    pub fn sweep_stale_workdirs(&self, max_age: Duration) -> Result<usize> {
        let max_age = if max_age.is_zero() {
            DEFAULT_SWEEP_AGE
        } else {
            max_age
        };
        let entries = match std::fs::read_dir(&self.work_root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };

        let cutoff = std::time::SystemTime::now() - max_age;
        let mut removed = 0;
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            if modified > cutoff {
                continue;
            }
            if std::fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn mint_workdir(&self, job_id: &str, suffix: &str) -> Result<(PathBuf, DirId)> {
        std::fs::create_dir_all(&self.work_root)
            .map_err(|e| other(format!("create work root: {e}")))?;
        let name = sanitise_job_dir_name(job_id, suffix);
        let base = self.work_root.join(&name);
        match create_workdir(&self.work_root, &name) {
            Ok(id) => Ok((base, id)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(other(format!("workdir {} already exists", base.display())))
            }
            Err(e) => Err(other(format!("create workdir: {e}"))),
        }
    }

    /// Pulls `binding.uri` into `dest`. Enforces
    /// [`MAX_INPUT_DOWNLOAD_BYTES`]. When `binding.sha256` is non-empty,
    /// routes through [`helion_artifacts::get_and_verify_to`] so staged
    /// bytes are digest-checked via a tempfile-then-rename before
    /// landing under `dest` — a mismatch never leaves partial bytes
    /// visible. Memory use is O(64 KiB) regardless of artifact size.
    async fn download(&self, binding: &ArtifactBinding, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let uri = Uri(binding.uri.clone());

        if !binding.sha256.is_empty() {
            let parent = dest.parent().ok_or_else(|| other("dest has no parent"))?;
            let tmp_path = parent.join(format!(".helion-stage-{}.tmp", uuid_like()));
            let mut tmp = File::create(&tmp_path).await?;
            let verify_result = helion_artifacts::get_and_verify_to(
                self.store.as_ref(),
                &uri,
                &binding.sha256,
                Some(MAX_INPUT_DOWNLOAD_BYTES),
                &mut tmp,
            )
            .await;
            if let Err(e) = verify_result {
                let _ = tmp.shutdown().await;
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(e.into());
            }
            tmp.sync_all().await?;
            tmp.shutdown().await?;
            drop(tmp);
            tokio::fs::rename(&tmp_path, dest).await?;
            return Ok(());
        }

        // Unverified path: no digest committed, stream straight to dest.
        let mut src = self.store.get(&uri).await?;
        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
            .await?;
        let written = tokio::io::copy(
            &mut tokio::io::AsyncReadExt::take(&mut src, MAX_INPUT_DOWNLOAD_BYTES + 1),
            &mut out,
        )
        .await?;
        if written > MAX_INPUT_DOWNLOAD_BYTES {
            return Err(other(format!(
                "input exceeds {MAX_INPUT_DOWNLOAD_BYTES}-byte cap"
            )));
        }
        Ok(())
    }

    /// Opens `<workdir>/<local_path>` without following a symlink in any
    /// part below the workdir (or in the workdir's last component), reads
    /// type and size from the opened handle, pushes that same handle into
    /// the store under a job-scoped key, and reports back size + sha256.
    /// On Unix the workdir must still be the directory `workdir_id` names.
    /// At most the size read from the handle is uploaded, so a file that
    /// grows after the size check cannot pass the cap.
    /// An output path that points outside the workdir must not end up in
    /// the artifact store.
    async fn upload(
        &self,
        job_id: &str,
        binding: &ArtifactBinding,
        workdir: &Path,
        workdir_id: DirId,
    ) -> Result<ResolvedOutput> {
        let full = safe_join(workdir, &binding.local_path)
            .map_err(|e| other(format!("output {}: {e}", binding.name)))?;
        let rel = full
            .strip_prefix(workdir)
            .map_err(|_| other("output path escapes working directory"))?;
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();

        let wd = workdir.to_path_buf();
        let joined =
            tokio::task::spawn_blocking(move || open_output_nofollow(&wd, workdir_id, &parts));
        let opened = joined.await.map_err(|e| other(format!("open task: {e}")))?;
        let std_file = opened.map_err(|e| map_open_error(&e, &binding.local_path))?;

        let metadata = std_file.metadata()?;
        if !metadata.is_file() {
            return Err(other(format!(
                "output {:?} is not a regular file",
                binding.local_path
            )));
        }
        if metadata.len() > MAX_OUTPUT_UPLOAD_BYTES {
            return Err(other(format!(
                "output {:?} exceeds {MAX_OUTPUT_UPLOAD_BYTES}-byte cap",
                binding.local_path
            )));
        }
        // A job could hard-link a file the node can read into its workdir
        // where `fs.protected_hardlinks` is 0 or job and node share a uid.
        // A legitimate output is created fresh and has nlink 1, so refusing
        // fails closed and loses no good output. A hard link cannot cross
        // filesystems, so this matters only for a workdir on the target's
        // filesystem.
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&metadata) > 1 {
            return Err(other(format!(
                "output {:?} has more than one hard link",
                binding.local_path
            )));
        }

        let mut file = tokio::io::AsyncReadExt::take(File::from_std(std_file), metadata.len());
        let key = format!("jobs/{job_id}/{}", binding.local_path.replace('\\', "/"));
        let uri = self
            .store
            .put(&key, &mut file, Some(metadata.len()))
            .await?;
        let stat = self.store.stat(&uri).await?;

        Ok(ResolvedOutput {
            name: binding.name.clone(),
            uri,
            size: stat.size,
            sha256: stat.sha256,
            local_path: binding.local_path.clone(),
        })
    }
}

/// Per-run bookkeeping a `Stager` hands back after `prepare` succeeds.
/// Tears its working directory down on `Drop` (or earlier, via
/// `Stager::finalize` which consumes it) unless the `Stager` was built
/// with `keep_workdir`.
#[derive(Debug)]
pub struct Prepared {
    pub working_dir: PathBuf,
    /// `HELION_INPUT_<NAME>` / `HELION_OUTPUT_<NAME>` entries to merge
    /// into the job's env.
    pub env_additions: HashMap<String, String>,
    workdir_id: DirId,
    job_id: String,
    outputs: Vec<ArtifactBinding>,
    keep: bool,
}

// `remove_dir_all` does not follow symlinks (a symlink is unlinked, not entered).
impl Drop for Prepared {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.working_dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %self.working_dir.display(), error = %e, "staging: remove workdir");
            }
        }
    }
}

/// Creates `<root>/<name>` and returns its identity. Both steps go through
/// one handle on `root`, so swapping the work root between them does not
/// change which directory is identified. `root` itself may be a symlink.
#[cfg(unix)]
fn create_workdir(root: &Path, name: &str) -> std::io::Result<DirId> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    let root = std::fs::File::open(root)?;
    let name = CString::new(name).map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
    // SAFETY: `root` is a live descriptor, `name` a valid C string.
    if unsafe { libc::mkdirat(root.as_raw_fd(), name.as_ptr(), 0o777) } < 0 {
        return Err(Error::last_os_error());
    }
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: as above; the result is checked.
    let fd = unsafe { libc::openat(root.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened descriptor we own.
    let dir = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let metadata = dir.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Non-Unix fallback: no identity is recorded.
#[cfg(not(unix))]
fn create_workdir(root: &Path, name: &str) -> std::io::Result<DirId> {
    std::fs::create_dir(root.join(name))?;
    Ok((0, 0))
}

/// Opens `<workdir>/<parts...>` read-only, walking with `openat` and
/// `O_NOFOLLOW` on the workdir's last component and on every part, so a
/// symlink in any of them fails (ELOOP on Linux) instead of being followed.
/// A symlinked work root above the workdir still works. The last part is
/// opened `O_NONBLOCK` so a FIFO returns at once; the caller's type check
/// then refuses it. The opened workdir must have the identity `expected`,
/// which also refuses a swapped parent of the workdir.
#[cfg(unix)]
fn open_output_nofollow(
    workdir: &Path,
    expected: DirId,
    parts: &[String],
) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    fn cstr(bytes: &[u8]) -> std::io::Result<CString> {
        CString::new(bytes).map_err(|e| Error::new(ErrorKind::InvalidInput, e))
    }

    let (last, dirs) = parts
        .split_last()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "empty output path"))?;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    let root = cstr(workdir.as_os_str().as_bytes())?;
    // SAFETY: `root` is a valid NUL-terminated string; the result is checked.
    let fd = unsafe { libc::open(root.as_ptr(), dir_flags) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened descriptor we own.
    let root_dir = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let metadata = root_dir.metadata()?;
    if (metadata.dev(), metadata.ino()) != expected {
        return Err(Error::other("working directory was replaced"));
    }
    let mut dir = OwnedFd::from(root_dir);

    for part in dirs {
        let name = cstr(part.as_bytes())?;
        // SAFETY: `dir` is a live descriptor, `name` a valid C string.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), dir_flags) };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: `fd` is a freshly opened descriptor we own.
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }

    let name = cstr(last.as_bytes())?;
    let file_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `dir` is a live descriptor, `name` a valid C string.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), file_flags) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened descriptor we own.
    Ok(std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Non-Unix fallback: `symlink_metadata` on each prefix, then a plain
/// open. It does NOT stop a swap between the check and the open and may
/// miss Windows junctions; the real guarantee is Unix only.
#[cfg(not(unix))]
fn open_output_nofollow(
    workdir: &Path,
    _expected: DirId,
    parts: &[String],
) -> std::io::Result<std::fs::File> {
    let mut cur = workdir.to_path_buf();
    let check = |p: &Path| -> std::io::Result<()> {
        if std::fs::symlink_metadata(p)?.is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "path contains a symlink",
            ));
        }
        Ok(())
    };
    check(&cur)?;
    for part in parts {
        cur.push(part);
        check(&cur)?;
    }
    std::fs::File::open(&cur)
}

/// Maps an error from [`open_output_nofollow`] to a staging error.
fn map_open_error(e: &std::io::Error, local_path: &str) -> StagingError {
    if e.kind() == std::io::ErrorKind::NotFound {
        return other(format!("output file missing: {local_path}"));
    }
    #[cfg(unix)]
    match e.raw_os_error() {
        Some(libc::ELOOP) => {
            // The working directory itself being a symlink also lands here.
            return other(format!(
                "output {local_path:?} is a symlink, has a symlink in its path, \
                 or its working directory is a symlink"
            ));
        }
        Some(libc::ENOTDIR) => {
            return other(format!(
                "output {local_path:?} has a non-directory or a symlink in its path"
            ));
        }
        _ => {}
    }
    other(format!("open: {e}"))
}

fn path_to_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Composes a collision-resistant directory name from the job id (and
/// optional caller-supplied suffix). Non-alphanumeric bytes collapse to
/// `_` so no path traversal is possible.
fn sanitise_job_dir_name(job_id: &str, suffix: &str) -> String {
    fn clean(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => b as char,
                _ => '_',
            })
            .collect()
    }
    let mut name = clean(job_id);
    if !suffix.is_empty() {
        name.push('-');
        name.push_str(&clean(suffix));
    }
    if name.is_empty() {
        name = "job".to_string();
    }
    name
}

/// Resolves `rel` against `root` and rejects any result that escapes
/// `root` (absolute paths, drive letters, NUL bytes, `..` traversal).
fn safe_join(root: &Path, rel: &str) -> std::result::Result<PathBuf, &'static str> {
    if rel.is_empty() {
        return Err("local_path is required");
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        return Err("local_path must be relative");
    }
    if rel.len() >= 2 && rel.as_bytes()[1] == b':' {
        return Err("local_path must be relative");
    }
    if rel.contains('\0') {
        return Err("local_path must not contain NUL");
    }
    let mut full = root.to_path_buf();
    for component in rel.replace('\\', "/").split('/') {
        match component {
            "" | "." => continue,
            ".." => return Err("local_path escapes working directory"),
            seg => full.push(seg),
        }
    }
    Ok(full)
}

/// Cheap collision-resistant suffix for stage tempfiles — doesn't need
/// real UUID semantics, just uniqueness within one process's lifetime.
fn uuid_like() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos.wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_artifacts::LocalStore;
    use std::io::Cursor;

    fn binding(name: &str, uri: &str, local_path: &str, sha256: &str) -> ArtifactBinding {
        ArtifactBinding {
            name: name.into(),
            uri: uri.into(),
            local_path: local_path.into(),
            sha256: sha256.into(),
        }
    }

    async fn fixture() -> (tempfile::TempDir, tempfile::TempDir, Stager) {
        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = LocalStore::new(artifacts_dir.path().to_str().unwrap())
            .await
            .unwrap();
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        (artifacts_dir, work_dir, stager)
    }

    // --- ported from staging_test.go / sanitise_test.go -------------------

    #[test]
    fn sanitise_job_dir_name_collapses_unsafe_bytes() {
        assert_eq!(sanitise_job_dir_name("job/../etc", ""), "job_.._etc");
        assert_eq!(sanitise_job_dir_name("", ""), "job");
        assert_eq!(sanitise_job_dir_name("abc", "suffix"), "abc-suffix");
    }

    #[test]
    fn safe_join_rejects_absolute_and_traversal_paths() {
        let root = Path::new("/work/job-1");
        assert!(safe_join(root, "").is_err());
        assert!(safe_join(root, "/etc/passwd").is_err());
        assert!(safe_join(root, "../escape").is_err());
        assert!(safe_join(root, "in/../../escape").is_err());
        assert!(safe_join(root, "c:\\windows").is_err());
        assert_eq!(
            safe_join(root, "in/train").unwrap(),
            root.join("in").join("train")
        );
    }

    #[tokio::test]
    async fn prepare_downloads_input_and_exposes_env() {
        let (_artifacts_dir, _work_dir, stager) = fixture().await;
        let mut payload = Cursor::new(b"training-data".to_vec());
        let uri = stager
            .store
            .put("seed/train.bin", &mut payload, Some(13))
            .await
            .unwrap();

        let inputs = vec![binding("DATA", &uri.0, "in/train.bin", "")];
        let prepared = stager.prepare("job-1", "", &inputs, &[]).await.unwrap();

        let dest = prepared.working_dir.join("in").join("train.bin");
        assert_eq!(std::fs::read(&dest).unwrap(), b"training-data");
        assert_eq!(
            prepared.env_additions.get("HELION_INPUT_DATA").unwrap(),
            &path_to_string(&dest)
        );
    }

    #[tokio::test]
    async fn prepare_verifies_input_checksum_and_rejects_mismatch() {
        let (_artifacts_dir, _work_dir, stager) = fixture().await;
        let mut payload = Cursor::new(b"training-data".to_vec());
        let uri = stager
            .store
            .put("seed/train.bin", &mut payload, Some(13))
            .await
            .unwrap();

        let inputs = vec![binding(
            "DATA",
            &uri.0,
            "in/train.bin",
            "0000000000000000000000000000000000000000000000000000000000000000",
        )];
        let err = stager.prepare("job-2", "", &inputs, &[]).await.unwrap_err();
        assert!(err.to_string().contains("checksum") || err.to_string().contains("store"));
    }

    #[tokio::test]
    async fn prepare_rejects_path_traversal_in_local_path() {
        let (_artifacts_dir, _work_dir, stager) = fixture().await;
        let inputs = vec![binding("DATA", "file:///x", "../escape", "")];
        let err = stager.prepare("job-3", "", &inputs, &[]).await.unwrap_err();
        assert!(err.to_string().contains("escapes"));
    }

    #[tokio::test]
    async fn prepare_failure_cleans_up_workdir() {
        let (_artifacts_dir, work_dir, stager) = fixture().await;
        let inputs = vec![binding("DATA", "file:///does/not/exist", "in/x", "")];
        let result = stager.prepare("job-4", "", &inputs, &[]).await;
        assert!(result.is_err());

        let entries: Vec<_> = std::fs::read_dir(work_dir.path()).unwrap().collect();
        assert!(
            entries.is_empty(),
            "expected no leftover workdir after a failed prepare"
        );
    }

    #[tokio::test]
    async fn finalize_uploads_outputs_only_on_success() {
        let (_artifacts_dir, _work_dir, stager) = fixture().await;
        let outputs = vec![binding("MODEL", "", "out/model.bin", "")];
        let prepared = stager.prepare("job-5", "", &[], &outputs).await.unwrap();
        std::fs::write(
            prepared.working_dir.join("out").join("model.bin"),
            b"weights",
        )
        .unwrap();

        let resolved = stager.finalize(prepared, true).await.unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "MODEL");
        assert_eq!(resolved[0].size, 7);
    }

    #[tokio::test]
    async fn finalize_skips_uploads_and_still_cleans_up_on_failure() {
        let (_artifacts_dir, work_dir, stager) = fixture().await;
        let outputs = vec![binding("MODEL", "", "out/model.bin", "")];
        let prepared = stager.prepare("job-6", "", &[], &outputs).await.unwrap();
        // Deliberately do NOT write the output file — run "failed".

        let resolved = stager.finalize(prepared, false).await.unwrap();
        assert!(resolved.is_empty());

        let entries: Vec<_> = std::fs::read_dir(work_dir.path()).unwrap().collect();
        assert!(
            entries.is_empty(),
            "expected workdir removed after finalize"
        );
    }

    #[tokio::test]
    async fn finalize_rejects_symlinked_output() {
        #[cfg(unix)]
        {
            let (_artifacts_dir, _work_dir, stager) = fixture().await;
            let outputs = vec![binding("MODEL", "", "out/model.bin", "")];
            let prepared = stager.prepare("job-7", "", &[], &outputs).await.unwrap();
            let target = prepared.working_dir.join("target.bin");
            std::fs::write(&target, b"weights").unwrap();
            std::os::unix::fs::symlink(&target, prepared.working_dir.join("out").join("model.bin"))
                .unwrap();

            let err = stager.finalize(prepared, true).await.unwrap_err();
            assert!(err.to_string().contains("symlink"));
        }
    }

    // --- output uploads stay inside the working directory (#228) -----------

    #[cfg(unix)]
    const MODEL: &str = "out/model.bin";

    /// A directory outside every working directory, holding a secret.
    #[cfg(unix)]
    fn outside_dir() -> tempfile::TempDir {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"node-secret").unwrap();
        outside
    }

    #[cfg(unix)]
    fn put_file(path: &Path, body: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[cfg(unix)]
    fn holds_regular_file(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().any(|entry| {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            kind.is_file() || (kind.is_dir() && holds_regular_file(&entry.path()))
        })
    }

    #[cfg(unix)]
    async fn prepare_output(stager: &Stager, local_path: &str) -> Prepared {
        let outputs = vec![binding("MODEL", "", local_path, "")];
        stager.prepare("job-out", "", &[], &outputs).await.unwrap()
    }

    #[cfg(unix)]
    async fn assert_refused(
        stager: &Stager,
        prepared: Prepared,
        artifacts_dir: &Path,
        reason: &str,
    ) {
        let err = stager.finalize(prepared, true).await.unwrap_err();
        assert!(err.to_string().contains(reason), "unexpected error: {err}");
        assert!(!holds_regular_file(artifacts_dir), "something was stored");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_file_linked_outside_is_refused() {
        let (artifacts_dir, _work_dir, stager) = fixture().await;
        let outside = outside_dir();
        let prepared = prepare_output(&stager, MODEL).await;
        std::os::unix::fs::symlink(
            outside.path().join("secret"),
            prepared.working_dir.join(MODEL),
        )
        .unwrap();

        assert_refused(&stager, prepared, artifacts_dir.path(), "symlink").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_folder_linked_outside_is_refused() {
        let (artifacts_dir, _work_dir, stager) = fixture().await;
        let outside = outside_dir();
        put_file(&outside.path().join("model.bin"), b"node-secret");
        let prepared = prepare_output(&stager, MODEL).await;
        let folder = prepared.working_dir.join("out");
        std::fs::remove_dir(&folder).unwrap();
        std::os::unix::fs::symlink(outside.path(), &folder).unwrap();

        assert_refused(&stager, prepared, artifacts_dir.path(), "symlink").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_of_output_folder_linked_outside_is_refused() {
        let (artifacts_dir, _work_dir, stager) = fixture().await;
        let outside = outside_dir();
        put_file(&outside.path().join("b/model.bin"), b"node-secret");
        let prepared = prepare_output(&stager, "a/b/model.bin").await;
        let parent = prepared.working_dir.join("a");
        std::fs::remove_dir_all(&parent).unwrap();
        std::os::unix::fs::symlink(outside.path(), &parent).unwrap();

        assert_refused(&stager, prepared, artifacts_dir.path(), "symlink").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn working_dir_linked_outside_is_refused() {
        let (artifacts_dir, _work_dir, stager) = fixture().await;
        let outside = outside_dir();
        put_file(&outside.path().join(MODEL), b"node-secret");
        let prepared = prepare_output(&stager, MODEL).await;
        std::fs::remove_dir_all(&prepared.working_dir).unwrap();
        std::os::unix::fs::symlink(outside.path(), &prepared.working_dir).unwrap();

        assert_refused(&stager, prepared, artifacts_dir.path(), "symlink").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn work_root_swapped_under_the_working_dir_is_refused() {
        let (artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let stager = Stager::new(fixture_stager.store.clone(), root.clone(), false);
        let outside = outside_dir();
        let prepared = prepare_output(&stager, MODEL).await;
        std::fs::rename(&root, tmp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root).unwrap();
        let decoy = outside
            .path()
            .join(prepared.working_dir.file_name().unwrap());
        put_file(&decoy.join(MODEL), b"node-secret");

        assert_refused(&stager, prepared, artifacts_dir.path(), "replaced").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nested_regular_output_uploads() {
        let (_artifacts_dir, _work_dir, stager) = fixture().await;
        let prepared = prepare_output(&stager, "a/b/c/model.bin").await;
        std::fs::write(prepared.working_dir.join("a/b/c/model.bin"), b"weights").unwrap();

        let resolved = stager.finalize(prepared, true).await.unwrap();
        assert_eq!(resolved[0].size, 7);
        let mut stored = Vec::new();
        let mut reader = stager.store.get(&resolved[0].uri).await.unwrap();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut stored)
            .await
            .unwrap();
        assert_eq!(stored, b"weights");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hard_linked_output_is_refused() {
        let (artifacts_dir, _work_dir, stager) = fixture().await;
        let outside = outside_dir();
        let prepared = prepare_output(&stager, MODEL).await;
        std::fs::hard_link(
            outside.path().join("secret"),
            prepared.working_dir.join(MODEL),
        )
        .unwrap();

        assert_refused(&stager, prepared, artifacts_dir.path(), "hard link").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fifo_output_is_refused_without_hanging() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        let (artifacts_dir, _work_dir, stager) = fixture().await;
        let prepared = prepare_output(&stager, MODEL).await;
        let fifo = prepared.working_dir.join(MODEL);
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated string; the result is checked.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        // Pinned and passed by reference: dropping the future would drop
        // `Prepared`, unlink the FIFO and leave the blocking open stuck.
        let mut fut = std::pin::pin!(stager.finalize(prepared, true));
        let Ok(result) = tokio::time::timeout(Duration::from_secs(5), &mut fut).await else {
            // A writer releases the stuck open, or the runtime never shuts down.
            let _writer = std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo);
            panic!("finalize hung on a FIFO output");
        };
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("not a regular file"),
            "unexpected error: {err}"
        );
        assert!(!holds_regular_file(artifacts_dir.path()));
    }

    /// Appends to the output file between the size check and the read.
    #[cfg(unix)]
    struct GrowingStore {
        inner: LocalStore,
        work_root: PathBuf,
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl Store for GrowingStore {
        async fn put(
            &self,
            key: &str,
            reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            let output = self.work_root.join("job-out").join(MODEL);
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(output)
                .unwrap();
            std::io::Write::write_all(&mut file, b"appended-later").unwrap();
            self.inner.put(key, reader, size).await
        }
        async fn get(
            &self,
            uri: &Uri,
        ) -> helion_artifacts::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            self.inner.get(uri).await
        }
        async fn stat(&self, uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            self.inner.stat(uri).await
        }
        async fn delete(&self, uri: &Uri) -> helion_artifacts::Result<()> {
            self.inner.delete(uri).await
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_growing_after_the_size_check_uploads_only_that_size() {
        let artifacts_dir = tempfile::tempdir().unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let store = GrowingStore {
            inner: LocalStore::new(artifacts_dir.path().to_str().unwrap())
                .await
                .unwrap(),
            work_root: work_dir.path().to_path_buf(),
        };
        let stager = Stager::new(Arc::new(store), work_dir.path().to_path_buf(), false);
        let prepared = prepare_output(&stager, MODEL).await;
        std::fs::write(prepared.working_dir.join(MODEL), b"weights").unwrap();

        let resolved = stager.finalize(prepared, true).await.unwrap();
        assert_eq!(resolved[0].size, 7);
    }

    // --- sweep (ported from sweep_test.go) ---------------------------------

    #[test]
    fn sweep_removes_only_stale_entries() {
        let work_dir = tempfile::tempdir().unwrap();
        let stale = work_dir.path().join("stale-job");
        let fresh = work_dir.path().join("fresh-job");
        std::fs::create_dir(&stale).unwrap();
        std::fs::create_dir(&fresh).unwrap();

        let old_time = std::time::SystemTime::now() - Duration::from_secs(7200);
        filetime::set_file_mtime(&stale, filetime::FileTime::from_system_time(old_time)).unwrap();

        let stager = Stager {
            store: Arc::new(NoopStore),
            work_root: work_dir.path().to_path_buf(),
            keep: false,
        };
        let removed = stager
            .sweep_stale_workdirs(Duration::from_secs(3600))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!stale.exists());
        assert!(fresh.exists());
    }

    #[test]
    fn sweep_is_noop_on_missing_root() {
        let stager = Stager {
            store: Arc::new(NoopStore),
            work_root: PathBuf::from("/does/not/exist/helion-jobs-test"),
            keep: false,
        };
        assert_eq!(
            stager
                .sweep_stale_workdirs(Duration::from_secs(3600))
                .unwrap(),
            0
        );
    }

    // Minimal Store stub so sweep tests don't need a real backend.
    struct NoopStore;

    #[async_trait::async_trait]
    impl Store for NoopStore {
        async fn put(
            &self,
            _key: &str,
            _reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            _size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            unimplemented!()
        }
        async fn get(
            &self,
            _uri: &Uri,
        ) -> helion_artifacts::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            unimplemented!()
        }
        async fn stat(&self, _uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            unimplemented!()
        }
        async fn delete(&self, _uri: &Uri) -> helion_artifacts::Result<()> {
            unimplemented!()
        }
    }
}
