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
//! The no-follow walk that opens an output is shared with the node agent
//! ([`helion_artifacts::nofollow`]). The other rules are ported from the node
//! agent's stager (`helion-node`'s `staging.rs`); that crate is a binary, so
//! that logic is copied here rather than depended on.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use helion_artifacts::nofollow::{dir_id, open_nofollow, DirId, FolderReplaced};
use helion_artifacts::{Store, Uri};
use helion_scheduler::backend::StageDirs;
use helion_scheduler::record::{
    ArtifactBindingRecord, ArtifactOutputRecord, JobRecord, StageDirRecord,
};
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

/// A directory held open. On Linux `path` leads to that very directory
/// whatever its own path has become, while this value lives. Elsewhere it is
/// the path it was opened by.
struct HeldDir {
    shown: PathBuf,
    #[cfg(target_os = "linux")]
    file: std::fs::File,
}

impl HeldDir {
    /// Opens the configured root, following a link in `path`: the operator
    /// chose that path.
    fn open(path: &Path) -> io::Result<HeldDir> {
        #[cfg(target_os = "linux")]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(path)?
        };
        Ok(HeldDir {
            shown: path.to_path_buf(),
            #[cfg(target_os = "linux")]
            file,
        })
    }

    /// Opens the directory `name` in this one. A link there is refused,
    /// because a job may be able to write here.
    fn child(&self, name: &OsStr) -> io::Result<HeldDir> {
        let path = self.path().join(name);
        #[cfg(target_os = "linux")]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&path)?
        };
        #[cfg(not(target_os = "linux"))]
        dir_id(&path)?;
        Ok(HeldDir {
            shown: self.shown.join(name),
            #[cfg(target_os = "linux")]
            file,
        })
    }

    /// The path to work below. On Linux it names the open handle, so it must
    /// not outlive this value, be logged, or be handed to a job.
    fn path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.shown.clone()
        }
    }

    /// Identity of the held directory. Read from the handle, because on Linux
    /// `path` is itself a link and would read as "not a directory".
    fn id(&self) -> io::Result<DirId> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = self.file.metadata()?;
            Ok((metadata.dev(), metadata.ino()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            dir_id(&self.shown)
        }
    }

    fn try_clone(&self) -> io::Result<HeldDir> {
        Ok(HeldDir {
            shown: self.shown.clone(),
            #[cfg(target_os = "linux")]
            file: self.file.try_clone()?,
        })
    }

    /// Opens the directory `parts` below this one, making what is missing. A
    /// link or a non-directory at any part fails.
    fn make_below(&self, parts: &[&OsStr]) -> io::Result<HeldDir> {
        let mut dir = self.try_clone()?;
        for part in parts {
            match make_dir(&dir.path().join(part), false) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
            dir = dir.child(part)?;
        }
        Ok(dir)
    }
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
    /// its `stage_dir` is the identity of the directory made (the caller
    /// persists it before submit), its `spec.working_dir` is the directory as
    /// the backend sees it, and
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
    /// The stage root and the new directory are held open, and the marker,
    /// inputs and output folders are written below the latter, so on Linux a
    /// folder swapped during a slow fetch does not redirect them. A link at a
    /// folder below the job directory is refused.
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
        let backend_dir = dirs.backend.join(&name);
        let backend_str = path_str(&backend_dir)?;

        let root = HeldDir::open(&dirs.coordinator).map_err(|e| format!("stage root: {e}"))?;
        make_dir(&root.path().join(&name), false)
            .map_err(|e| format!("create job directory: {e}"))?;
        let opened = root
            .child(OsStr::new(&name))
            .and_then(|held| held.id().map(|id| (held, id)));
        let (held, id) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                // Still empty, so `remove_dir` cannot take anything with it.
                let _ = std::fs::remove_dir(root.path().join(&name));
                return Err(format!("identify job directory: {e}"));
            }
        };

        match self
            .fill_job_dir(
                &held,
                &backend_dir,
                spec.inputs.as_slice(),
                spec.outputs.as_slice(),
            )
            .await
        {
            Ok(env_additions) => {
                let mut staged = job.clone();
                staged.stage_dir = Some(StageDirRecord {
                    dev: id.0,
                    ino: id.1,
                });
                if let Some(s) = staged.spec.as_mut() {
                    s.working_dir = backend_str;
                    for (k, v) in env_additions {
                        s.env.insert(k, v);
                    }
                }
                Ok(staged)
            }
            Err(e) => {
                remove_stage_dir(&dirs.coordinator, &name, Some(id));
                Err(e)
            }
        }
    }

    /// Everything `stage_in` does inside the freshly made job directory.
    /// Returns the env additions; the caller removes the directory on `Err`.
    async fn fill_job_dir(
        &self,
        job: &HeldDir,
        backend_dir: &Path,
        inputs: &[ArtifactBindingRecord],
        outputs: &[ArtifactBindingRecord],
    ) -> Result<Vec<(String, String)>, String> {
        let base = job.path();
        // Resolve every path first, so a bad or duplicate one fails before
        // any byte is copied.
        let mut seen: HashSet<PathBuf> = HashSet::new();
        seen.insert(base.join(MARKER));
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
                let dest = safe_join(&base, local)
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

        let marker = create_new_file(&base.join(MARKER), 0o640)
            .map_err(|e| format!("write stage marker: {e}"))?;
        drop(marker);

        for (b, dest) in inputs.iter().zip(input_dests.iter()) {
            let (parent, leaf) = open_parent(job, &base, dest)
                .map_err(|e| format!("input {}: mkdir: {e}", b.name))?;
            self.copy_input(b, &parent.path().join(leaf))
                .await
                .map_err(|e| format!("input {}: {e}", b.name))?;
        }
        for (b, dest) in outputs.iter().zip(output_dests.iter()) {
            open_parent(job, &base, dest).map_err(|e| format!("output {}: mkdir: {e}", b.name))?;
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
    ///
    /// On Unix the job directory must still be the one `job.stage_dir` names,
    /// so a swapped parent folder is refused; a job with outputs and no
    /// record is refused too. Both are `Permanent`. At most the size read
    /// from the handle is uploaded, so a file that grows after the size check
    /// cannot pass the cap.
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

            let Some(recorded) = job.stage_dir.as_ref() else {
                return Err(permanent("job has no recorded stage directory"));
            };
            let expected = (recorded.dev, recorded.ino);

            let wd = job_dir.clone();
            let opened = tokio::task::spawn_blocking(move || open_nofollow(&wd, expected, &parts))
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

            let mut file = tokio::fs::File::from_std(std_file).take(metadata.len());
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

/// Makes and opens the folder below `job` that is to hold `dest`, a path
/// resolved against `base`, and returns it with `dest`'s last component.
fn open_parent<'a>(job: &HeldDir, base: &Path, dest: &'a Path) -> io::Result<(HeldDir, &'a OsStr)> {
    let outside = || io::Error::other("path is not below the job directory");
    let rel = dest.strip_prefix(base).map_err(|_| outside())?;
    let leaf = rel.file_name().ok_or_else(outside)?;
    let parts: Vec<&OsStr> = rel.parent().map(|p| p.iter().collect()).unwrap_or_default();
    Ok((job.make_below(&parts)?, leaf))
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
/// any other error is logged and dropped. When `job.stage_dir` is set, a
/// directory at that path that is not the recorded one is left in place and
/// logged.
pub fn remove_job_dir(dirs: &StageDirs, job: &JobRecord) {
    let expected = job.stage_dir.as_ref().map(|d| (d.dev, d.ino));
    remove_stage_dir(&dirs.coordinator, &job_dir_name(job), expected);
}

/// Removes `<root>/<name>`, only if it has the identity `expected` when one
/// is given. A job that can rename the stage root or a folder above it could
/// otherwise send `remove_dir_all` to another directory. `root` is held open
/// ([`HeldDir`]) for the check and the removal, so on Linux swapping the root
/// or a folder above it between them cannot redirect the removal; elsewhere
/// they go by path.
fn remove_stage_dir(root: &Path, name: &str, expected: Option<DirId>) {
    let shown = root.join(name);
    let failed = |e: std::io::Error| {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %shown.display(), error = %e, "stage: remove job directory");
        }
    };

    let held = match HeldDir::open(root) {
        Ok(held) => held,
        Err(e) => return failed(e),
    };
    let path = held.path().join(name);

    if let Some(expected) = expected {
        match dir_id(&path) {
            Ok(id) if id == expected => {}
            Ok(_) => {
                tracing::warn!(path = %shown.display(), "stage: not the recorded job directory, left in place");
                return;
            }
            Err(e) => return failed(e),
        }
    }
    if let Err(e) = std::fs::remove_dir_all(&path) {
        failed(e);
    }
}

/// Removes the direct children of the stage root that this module made and
/// that no live job owns. A child is removed only when it is a real directory
/// (never a symlink), its name is not in `live` (the [`job_dir_name`] of every
/// job that may still run or be uploaded), its mtime is older than
/// `min_age`, and it holds the marker file as a regular file. Anything else
/// in the root is left alone. Returns the number removed.
///
/// The root is opened once and listed, checked and removed below that handle,
/// so on Linux swapping it or a folder above it during the sweep cannot send a
/// removal elsewhere; elsewhere the sweep goes by path.
pub fn sweep(dirs: &StageDirs, live: &HashSet<String>, min_age: Duration) -> usize {
    sweep_with(dirs, live, min_age, || {})
}

/// [`sweep`], calling `before_child` before each child that is not live is
/// checked, so that a test can swap folders there.
fn sweep_with(
    dirs: &StageDirs,
    live: &HashSet<String>,
    min_age: Duration,
    mut before_child: impl FnMut(),
) -> usize {
    let Ok(root) = HeldDir::open(&dirs.coordinator) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(root.path()) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if live.contains(file_name.to_string_lossy().as_ref()) {
            continue;
        }
        before_child();
        let path = root.path().join(&file_name);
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
                let shown = dirs.coordinator.join(&file_name);
                tracing::warn!(path = %shown.display(), error = %e, "stage: sweep remove failed");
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

/// Maps an error from [`open_nofollow`]: a missing file, a symlink or a
/// non-directory in the path, or a job directory that was replaced, is the
/// job's doing (`Permanent`); any other error may pass (`Transient`).
fn map_open_error(e: &std::io::Error, local_path: &str) -> StageError {
    if e.kind() == std::io::ErrorKind::NotFound {
        return permanent(format!("output file missing: {local_path}"));
    }
    if e.get_ref()
        .is_some_and(|inner| inner.is::<FolderReplaced>())
    {
        return permanent(format!(
            "output {local_path:?}: its job directory was replaced"
        ));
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use helion_artifacts::LocalStore;
    use helion_scheduler::record::JobSpec;

    const MODEL: &str = "out/model.bin";

    struct Fixture {
        tmp: tempfile::TempDir,
        artifacts: tempfile::TempDir,
        dirs: StageDirs,
        stager: BackendStager,
    }

    async fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let artifacts = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let dirs = StageDirs {
            coordinator: root.clone(),
            backend: root,
        };
        let store = LocalStore::new(artifacts.path().to_str().unwrap())
            .await
            .unwrap();
        let stager = BackendStager::new(Arc::new(store));
        Fixture {
            tmp,
            artifacts,
            dirs,
            stager,
        }
    }

    fn output_job() -> JobRecord {
        let mut job = JobRecord::new("j1");
        job.spec = Some(JobSpec {
            backend: "fake".to_string(),
            outputs: vec![ArtifactBindingRecord {
                name: "MODEL".to_string(),
                local_path: Some(MODEL.to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        job
    }

    /// Stages [`output_job`] and writes its output as the run would.
    async fn finished_job(f: &Fixture) -> (JobRecord, PathBuf) {
        let job = f.stager.stage_in(&f.dirs, &output_job()).await.unwrap();
        let job_dir = f.dirs.coordinator.join(job_dir_name(&job));
        std::fs::write(job_dir.join(MODEL), b"weights").unwrap();
        (job, job_dir)
    }

    /// Moves the stage root aside and puts another real directory at its
    /// path, holding a job directory of the same name with `file` in it.
    fn swap_root(f: &Fixture, job: &JobRecord, file: &str) -> PathBuf {
        std::fs::rename(&f.dirs.coordinator, f.tmp.path().join("moved")).unwrap();
        let decoy = f.dirs.coordinator.join(job_dir_name(job)).join(file);
        std::fs::create_dir_all(decoy.parent().unwrap()).unwrap();
        std::fs::write(&decoy, b"coordinator-secret").unwrap();
        decoy
    }

    fn holds_regular_file(dir: &Path) -> bool {
        std::fs::read_dir(dir).unwrap().any(|entry| {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            kind.is_file() || (kind.is_dir() && holds_regular_file(&entry.path()))
        })
    }

    async fn assert_refused(f: &Fixture, job: &JobRecord, needle: &str) {
        let err = f.stager.upload_outputs(&f.dirs, job).await.unwrap_err();
        assert!(
            matches!(&err, StageError::Permanent(m) if m.contains(needle)),
            "unexpected error: {err}"
        );
        assert!(!holds_regular_file(f.artifacts.path()));
    }

    #[tokio::test]
    async fn stage_in_records_its_job_directory() {
        let f = fixture().await;
        let (job, job_dir) = finished_job(&f).await;

        let (dev, ino) = dir_id(&job_dir).unwrap();
        assert_eq!(job.stage_dir, Some(StageDirRecord { dev, ino }));
        let uploaded = f.stager.upload_outputs(&f.dirs, &job).await.unwrap();
        assert_eq!(uploaded[0].size, 7);
    }

    #[tokio::test]
    async fn upload_refuses_a_swapped_stage_root() {
        let f = fixture().await;
        let (job, _job_dir) = finished_job(&f).await;
        swap_root(&f, &job, MODEL);

        assert_refused(&f, &job, "replaced").await;
    }

    #[tokio::test]
    async fn upload_without_a_recorded_directory_is_refused() {
        let f = fixture().await;
        let (mut job, _job_dir) = finished_job(&f).await;
        job.stage_dir = None;

        assert_refused(&f, &job, "no recorded").await;
    }

    /// Appends to the output file between the size check and the read.
    struct GrowingStore {
        inner: LocalStore,
        output: PathBuf,
    }

    #[async_trait::async_trait]
    impl Store for GrowingStore {
        async fn put(
            &self,
            key: &str,
            reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.output)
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

    #[tokio::test]
    async fn upload_reads_at_most_the_checked_size() {
        let f = fixture().await;
        let (job, job_dir) = finished_job(&f).await;
        let store = GrowingStore {
            inner: LocalStore::new(f.artifacts.path().to_str().unwrap())
                .await
                .unwrap(),
            output: job_dir.join(MODEL),
        };

        let uploaded = BackendStager::new(Arc::new(store))
            .upload_outputs(&f.dirs, &job)
            .await
            .unwrap();
        assert_eq!(uploaded[0].size, 7);
    }

    #[tokio::test]
    async fn remove_job_dir_leaves_a_directory_that_is_not_the_jobs() {
        let f = fixture().await;
        let (job, _job_dir) = finished_job(&f).await;
        let keep = swap_root(&f, &job, "keep");

        remove_job_dir(&f.dirs, &job);

        assert!(keep.exists());
    }

    #[tokio::test]
    async fn remove_job_dir_removes_the_jobs_directory() {
        let f = fixture().await;
        let (job, job_dir) = finished_job(&f).await;

        remove_job_dir(&f.dirs, &job);

        assert!(!job_dir.exists());
    }

    /// An open job directory, made through an open stage root as `stage_in`
    /// makes it, and the bindings of a job with one input and [`MODEL`].
    #[cfg(target_os = "linux")]
    async fn held_job(
        f: &Fixture,
    ) -> (
        JobRecord,
        HeldDir,
        Vec<ArtifactBindingRecord>,
        Vec<ArtifactBindingRecord>,
    ) {
        let mut bytes: &[u8] = b"input-bytes";
        let uri = f
            .stager
            .store
            .put("in/data", &mut bytes, Some(11))
            .await
            .unwrap();
        let inputs = vec![ArtifactBindingRecord {
            name: "DATA".to_string(),
            local_path: Some("data/in.bin".to_string()),
            uri: Some(uri.0),
            ..Default::default()
        }];
        let job = output_job();
        let outputs = job.spec.as_ref().unwrap().outputs.clone();
        let name = job_dir_name(&job);
        let root = HeldDir::open(&f.dirs.coordinator).unwrap();
        make_dir(&root.path().join(&name), false).unwrap();
        let held = root.child(OsStr::new(&name)).unwrap();
        (job, held, inputs, outputs)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stage_in_writes_through_the_held_job_directory() {
        let f = fixture().await;
        let (job, held, inputs, outputs) = held_job(&f).await;
        let name = job_dir_name(&job);
        let decoy = swap_root(&f, &job, "keep");

        f.stager
            .fill_job_dir(&held, &f.dirs.backend.join(&name), &inputs, &outputs)
            .await
            .unwrap();

        let moved = f.tmp.path().join("moved").join(&name);
        assert!(moved.join(MARKER).is_file());
        assert_eq!(
            std::fs::read(moved.join("data/in.bin")).unwrap(),
            b"input-bytes"
        );
        assert!(moved.join("out").is_dir());
        let other = decoy.parent().unwrap();
        for written in [MARKER, "data", "out"] {
            assert!(!other.join(written).exists(), "{written} in the decoy");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stage_in_refuses_a_link_below_the_job_directory() {
        let f = fixture().await;
        let (job, held, inputs, outputs) = held_job(&f).await;
        let name = job_dir_name(&job);
        let outside = f.tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, f.dirs.coordinator.join(&name).join("data")).unwrap();

        let result = f
            .stager
            .fill_job_dir(&held, &f.dirs.backend.join(&name), &inputs, &outputs)
            .await;

        assert!(result.is_err(), "a linked folder was accepted");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sweep_checks_and_removes_below_the_held_root() {
        let f = fixture().await;
        let (job, _job_dir) = finished_job(&f).await;
        let mut decoy = None;

        let removed = sweep_with(&f.dirs, &HashSet::new(), Duration::ZERO, || {
            if decoy.is_none() {
                decoy = Some(swap_root(&f, &job, "keep"));
            }
        });

        assert_eq!(removed, 1);
        assert!(decoy.unwrap().exists());
        assert!(!f.tmp.path().join("moved").join(job_dir_name(&job)).exists());
    }
}
