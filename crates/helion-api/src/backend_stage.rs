//! Stages a compute-backend job's `inputs` and `outputs` through one shared
//! directory (#61).
//!
//! A backend's compute nodes and the coordinator both mount one directory
//! ([`StageDirs`]). The coordinator copies each input into a per-job
//! directory there before the job is submitted, and uploads each output from
//! it after the backend reports the run Succeeded. Every check (checksum,
//! size cap, no-follow open, hard-link refusal) therefore stays in the
//! coordinator, and no credential or artifact URL is ever given to the
//! cluster: the job's environment carries paths only.
//!
//! The rules are ported from the node agent's stager (`helion-node`'s
//! `staging.rs`); that crate is a binary, so the logic is copied here rather
//! than depended on.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use helion_artifacts::{Store, Uri};
use helion_scheduler::backend::StageDirs;
use helion_scheduler::record::{ArtifactBindingRecord, ArtifactOutputRecord, JobRecord};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Caps one input copy so a misconfigured artifact cannot fill the shared
/// directory. Applied per input.
pub const MAX_INPUT_BYTES: u64 = 2 << 30; // 2 GiB

/// Caps one output upload for the same reason.
pub const MAX_OUTPUT_BYTES: u64 = 2 << 30; // 2 GiB

/// Age a job directory must have before [`sweep`] may remove it. One hour
/// covers a directory whose job record is not yet visible to the caller.
pub const SWEEP_MIN_AGE: Duration = Duration::from_secs(3600);

/// File that marks a directory as one this module made, so [`sweep`] never
/// removes something else that lives in the shared root.
const MARKER: &str = ".helion-stage";

/// Why an output upload failed. `Permanent` will fail the same way on a
/// retry (the job produced something unacceptable); `Transient` may succeed
/// on a retry (the store or the filesystem had a problem).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageError {
    Permanent(String),
    Transient(String),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StageError::Permanent(m) => write!(f, "staging: {m}"),
            StageError::Transient(m) => write!(f, "staging (transient): {m}"),
        }
    }
}

impl std::error::Error for StageError {}

fn permanent(msg: impl Into<String>) -> StageError {
    StageError::Permanent(msg.into())
}

fn transient(msg: impl Into<String>) -> StageError {
    StageError::Transient(msg.into())
}

/// Copies inputs in and uploads outputs for backend jobs, against an artifact
/// [`Store`].
pub struct BackendStager {
    store: Arc<dyn Store>,
}

impl BackendStager {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }

    /// Prepares the per-job directory and returns a copy of `job` to submit:
    /// its `spec.working_dir` is the directory as the backend sees it, and
    /// its `spec.env` also holds `HELION_INPUT_<NAME>` and
    /// `HELION_OUTPUT_<NAME>` (backend-side paths only, never a uri, token or
    /// URL; these win over a user key of the same name).
    ///
    /// A job with a `working_dir` of its own, or no spec, is refused. A job
    /// with no inputs and no outputs is returned unchanged and no directory
    /// is made. The directory is made with `create_dir`, so one that already
    /// exists (a symlink included) is refused and left alone; on any later
    /// failure the directory this call made is removed.
    ///
    /// The function does blocking file work inside an async body, so its
    /// caller drives it with `Handle::block_on` on a blocking thread, never
    /// from an async task.
    pub async fn stage_in(&self, dirs: &StageDirs, job: &JobRecord) -> Result<JobRecord, String> {
        let spec = job
            .spec
            .as_ref()
            .ok_or_else(|| "job has no spec".to_string())?;
        if !spec.working_dir.is_empty() {
            return Err("a job that names a backend cannot set working_dir".to_string());
        }
        if spec.inputs.is_empty() && spec.outputs.is_empty() {
            return Ok(job.clone());
        }

        match std::fs::metadata(&dirs.coordinator) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err("stage root is not a directory".to_string()),
            Err(e) => return Err(format!("stage root: {e}")),
        }

        let name = job_dir_name(job);
        let job_dir = dirs.coordinator.join(&name);
        let backend_dir = dirs.backend.join(&name);
        let backend_str = path_str(&backend_dir)?;

        make_dir(&job_dir, false).map_err(|e| format!("create job directory: {e}"))?;

        match self
            .fill_job_dir(
                &job_dir,
                &backend_dir,
                spec.inputs.as_slice(),
                spec.outputs.as_slice(),
            )
            .await
        {
            Ok(env_additions) => {
                let mut staged = job.clone();
                if let Some(s) = staged.spec.as_mut() {
                    s.working_dir = backend_str;
                    for (k, v) in env_additions {
                        s.env.insert(k, v);
                    }
                }
                Ok(staged)
            }
            Err(e) => {
                if let Err(rm) = std::fs::remove_dir_all(&job_dir) {
                    if rm.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(path = %job_dir.display(), error = %rm, "stage: remove job directory");
                    }
                }
                Err(e)
            }
        }
    }

    /// Everything `stage_in` does inside the freshly made job directory.
    /// Returns the env additions; the caller removes the directory on `Err`.
    async fn fill_job_dir(
        &self,
        job_dir: &Path,
        backend_dir: &Path,
        inputs: &[ArtifactBindingRecord],
        outputs: &[ArtifactBindingRecord],
    ) -> Result<Vec<(String, String)>, String> {
        // Resolve every path first, so a bad or duplicate one fails before
        // any byte is copied.
        let mut seen: HashSet<PathBuf> = HashSet::new();
        seen.insert(job_dir.join(MARKER));
        let mut env_additions: Vec<(String, String)> = Vec::new();
        let mut input_dests: Vec<PathBuf> = Vec::with_capacity(inputs.len());
        let mut output_dests: Vec<PathBuf> = Vec::with_capacity(outputs.len());

        for (kind, bindings, dests) in [
            ("INPUT", inputs, &mut input_dests),
            ("OUTPUT", outputs, &mut output_dests),
        ] {
            for b in bindings {
                check_binding_name(&b.name)?;
                let local = b.local_path.as_deref().unwrap_or("");
                let dest = safe_join(job_dir, local)
                    .map_err(|e| format!("{} {}: {e}", kind.to_lowercase(), b.name))?;
                if !seen.insert(dest.clone()) {
                    return Err(format!(
                        "{} {}: local_path {local:?} is used more than once",
                        kind.to_lowercase(),
                        b.name
                    ));
                }
                let backend_path = safe_join(backend_dir, local)
                    .map_err(|e| format!("{} {}: {e}", kind.to_lowercase(), b.name))?;
                env_additions.push((
                    format!("HELION_{kind}_{}", b.name),
                    path_str(&backend_path)?,
                ));
                dests.push(dest);
            }
        }

        let marker = create_new_file(&job_dir.join(MARKER), 0o640)
            .map_err(|e| format!("write stage marker: {e}"))?;
        drop(marker);

        for (b, dest) in inputs.iter().zip(input_dests.iter()) {
            self.copy_input(b, dest)
                .await
                .map_err(|e| format!("input {}: {e}", b.name))?;
        }
        for (b, dest) in outputs.iter().zip(output_dests.iter()) {
            if let Some(parent) = dest.parent() {
                make_dir(parent, true).map_err(|e| format!("output {}: mkdir: {e}", b.name))?;
            }
        }
        Ok(env_additions)
    }

    /// Copies one input to `dest` through a temp file in the same directory
    /// and a rename, so a failed or mismatching copy leaves nothing at
    /// `dest`. With a `sha256` the bytes go through
    /// [`helion_artifacts::get_and_verify_to`]; without one they are only
    /// size-capped.
    async fn copy_input(&self, binding: &ArtifactBindingRecord, dest: &Path) -> Result<(), String> {
        let uri = match binding.uri.as_deref() {
            Some(u) if !u.is_empty() => Uri(u.to_string()),
            _ => return Err("no uri (an unresolved `from`?)".to_string()),
        };
        let parent = dest
            .parent()
            .ok_or_else(|| "destination has no parent".to_string())?;
        make_dir(parent, true).map_err(|e| format!("mkdir: {e}"))?;

        let tmp_path = parent.join(format!(".helion-stage-{}.tmp", unique_suffix()));
        let std_file =
            create_new_file(&tmp_path, 0o640).map_err(|e| format!("create temp file: {e}"))?;
        let mut tmp = tokio::fs::File::from_std(std_file);

        let sha = binding.sha256.as_deref().unwrap_or("");
        let copied: Result<(), String> = async {
            if !sha.is_empty() {
                helion_artifacts::get_and_verify_to(
                    self.store.as_ref(),
                    &uri,
                    sha,
                    Some(MAX_INPUT_BYTES),
                    &mut tmp,
                )
                .await
                .map_err(|e| format!("fetch: {e}"))?;
            } else {
                let src = self
                    .store
                    .get(&uri)
                    .await
                    .map_err(|e| format!("fetch: {e}"))?;
                let mut limited = src.take(MAX_INPUT_BYTES + 1);
                let written = tokio::io::copy(&mut limited, &mut tmp)
                    .await
                    .map_err(|e| format!("write: {e}"))?;
                if written > MAX_INPUT_BYTES {
                    return Err(format!("exceeds {MAX_INPUT_BYTES}-byte cap"));
                }
            }
            tmp.flush().await.map_err(|e| format!("write: {e}"))?;
            tmp.sync_all().await.map_err(|e| format!("sync: {e}"))?;
            Ok(())
        }
        .await;
        drop(tmp);

        if let Err(e) = copied {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp_path, dest) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("rename: {e}"));
        }
        Ok(())
    }

    /// Uploads every declared output of `job` from its job directory and
    /// returns what was stored, in declaration order. Each file is opened
    /// without following a symlink in any component (the job directory
    /// included), then checked as a regular file within the size cap and with
    /// one hard link, on the opened handle. It is stored under
    /// `jobs/<job id>/<local_path>`, the key a node uses. The first failure
    /// returns and nothing is partially recorded.
    pub async fn upload_outputs(
        &self,
        dirs: &StageDirs,
        job: &JobRecord,
    ) -> Result<Vec<ArtifactOutputRecord>, StageError> {
        let Some(spec) = job.spec.as_ref() else {
            return Err(permanent("job has no spec"));
        };
        let job_dir = dirs.coordinator.join(job_dir_name(job));

        let mut records = Vec::with_capacity(spec.outputs.len());
        for binding in &spec.outputs {
            let local = binding.local_path.as_deref().unwrap_or("");
            let full = safe_join(&job_dir, local)
                .map_err(|e| permanent(format!("output {}: {e}", binding.name)))?;
            let rel = full
                .strip_prefix(&job_dir)
                .map_err(|_| permanent("output path escapes the job directory"))?;
            let parts: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();

            let wd = job_dir.clone();
            let opened = tokio::task::spawn_blocking(move || open_output_nofollow(&wd, &parts))
                .await
                .map_err(|e| transient(format!("open task: {e}")))?;
            let std_file = opened.map_err(|e| map_open_error(&e, local))?;

            let metadata = std_file
                .metadata()
                .map_err(|e| transient(format!("stat output: {e}")))?;
            if !metadata.is_file() {
                return Err(permanent(format!("output {local:?} is not a regular file")));
            }
            if metadata.len() > MAX_OUTPUT_BYTES {
                return Err(permanent(format!(
                    "output {local:?} exceeds {MAX_OUTPUT_BYTES}-byte cap"
                )));
            }
            // A job could hard-link a file the coordinator can read into its
            // directory. A legitimate output is created fresh and has one
            // link, so refusing fails closed and loses no good output.
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&metadata) > 1 {
                return Err(permanent(format!(
                    "output {local:?} has more than one hard link"
                )));
            }

            let mut file = tokio::fs::File::from_std(std_file);
            let key = format!("jobs/{}/{}", job.id, local.replace('\\', "/"));
            let uri = self
                .store
                .put(&key, &mut file, Some(metadata.len()))
                .await
                .map_err(|e| transient(format!("output {}: store put: {e}", binding.name)))?;
            let stat = self
                .store
                .stat(&uri)
                .await
                .map_err(|e| transient(format!("output {}: store stat: {e}", binding.name)))?;

            records.push(ArtifactOutputRecord {
                name: binding.name.clone(),
                uri: uri.0,
                size: i64::try_from(stat.size).unwrap_or(i64::MAX),
                sha256: Some(stat.sha256),
            });
        }
        Ok(records)
    }
}

/// Name of `job`'s directory under the stage root: the sanitised job id, a
/// dash, and the attempt's `dispatched_at_nanos` (0 when unset), so a re-run
/// gets a directory of its own.
pub fn job_dir_name(job: &JobRecord) -> String {
    format!(
        "{}-{}",
        sanitise_name(&job.id),
        job.dispatched_at_nanos.unwrap_or(0)
    )
}

/// Removes `job`'s directory under the stage root. A missing one is ignored;
/// any other error is logged and dropped.
pub fn remove_job_dir(dirs: &StageDirs, job: &JobRecord) {
    let path = dirs.coordinator.join(job_dir_name(job));
    if let Err(e) = std::fs::remove_dir_all(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), error = %e, "stage: remove job directory");
        }
    }
}

/// Removes the direct children of the stage root that this module made and
/// that no live job owns. A child is removed only when it is a real directory
/// (never a symlink), its name is not in `live` (the [`job_dir_name`] of every
/// job that may still run or be uploaded), its mtime is older than
/// `min_age`, and it holds the marker file as a regular file. Anything else
/// in the root is left alone. Returns the number removed.
pub fn sweep(dirs: &StageDirs, live: &HashSet<String>, min_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(&dirs.coordinator) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if live.contains(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        match now.duration_since(modified) {
            Ok(age) if age > min_age => {}
            _ => continue,
        }
        match std::fs::symlink_metadata(path.join(MARKER)) {
            Ok(m) if m.file_type().is_file() => {}
            _ => continue,
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "stage: sweep remove failed");
            }
        }
    }
    removed
}

fn path_str(p: &Path) -> Result<String, String> {
    match p.to_str() {
        Some(s) if !s.contains('\0') => Ok(s.to_string()),
        _ => Err("path is not valid UTF-8 or holds a NUL".to_string()),
    }
}

/// A binding name becomes part of an environment variable name.
fn check_binding_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(format!(
            "binding name {name:?} cannot be an environment variable name"
        ));
    }
    Ok(())
}

/// Makes a directory with mode 0o770 (Unix); `recursive` also makes missing
/// parents. Without `recursive` it fails when the path already exists.
fn make_dir(path: &Path, recursive: bool) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o770);
    }
    b.create(path)
}

/// Creates a new file for writing; fails when the path exists (a symlink
/// included). `mode` applies on Unix.
fn create_new_file(path: &Path, mode: u32) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(mode);
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
    }
    o.open(path)
}

/// Bytes outside `[A-Za-z0-9._-]` become `_`; an empty id gives `job`.
fn sanitise_name(s: &str) -> String {
    let name: String = s
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => b as char,
            _ => '_',
        })
        .collect();
    if name.is_empty() {
        "job".to_string()
    } else {
        name
    }
}

/// Resolves `rel` against `root` and rejects any result that escapes `root`
/// (absolute paths, drive letters, NUL bytes, `..` traversal).
fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, &'static str> {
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
            ".." => return Err("local_path escapes the job directory"),
            seg => full.push(seg),
        }
    }
    if full == root {
        return Err("local_path names the job directory itself");
    }
    Ok(full)
}

/// Opens `<workdir>/<parts...>` read-only, walking with `openat` and
/// `O_NOFOLLOW` on the workdir's last component and on every part, so a
/// symlink in any of them fails (ELOOP on Linux) instead of being followed.
/// The last part is opened `O_NONBLOCK` so a FIFO returns at once; the
/// caller's type check then refuses it.
#[cfg(unix)]
fn open_output_nofollow(workdir: &Path, parts: &[String]) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::unix::ffi::OsStrExt;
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
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };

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

/// Non-Unix fallback: `symlink_metadata` on each prefix, then a plain open.
/// It does NOT stop a swap between the check and the open and may miss
/// Windows junctions; the real guarantee is Unix only.
#[cfg(not(unix))]
fn open_output_nofollow(workdir: &Path, parts: &[String]) -> std::io::Result<std::fs::File> {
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

/// Maps an error from [`open_output_nofollow`]: a missing file, a symlink or
/// a non-directory in the path is the job's doing (`Permanent`); any other
/// error may pass (`Transient`).
fn map_open_error(e: &std::io::Error, local_path: &str) -> StageError {
    if e.kind() == std::io::ErrorKind::NotFound {
        return permanent(format!("output file missing: {local_path}"));
    }
    #[cfg(unix)]
    match e.raw_os_error() {
        Some(libc::ELOOP) => {
            // The job directory itself being a symlink also lands here.
            return permanent(format!(
                "output {local_path:?} is a symlink, has a symlink in its path, \
                 or its job directory is a symlink"
            ));
        }
        Some(libc::ENOTDIR) => {
            return permanent(format!(
                "output {local_path:?} has a non-directory or a symlink in its path"
            ));
        }
        _ => {}
    }
    transient(format!("open output {local_path:?}: {e}"))
}

/// Suffix for stage temp files, unique within one process.
fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{nanos:x}-{:x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}
