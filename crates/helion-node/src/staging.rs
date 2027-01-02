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
//!
//! Jobs can write to the folders around the work root, and could swap the
//! root or a job folder for a link. The `Stager` therefore holds the root
//! open, and each `Prepared` its own workdir, and the sweep, the removal and
//! input staging work relative to those handles (Linux; elsewhere by path).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use helion_artifacts::nofollow::{open_nofollow, DirId};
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

fn other(msg: impl Into<String>) -> StagingError {
    StagingError::Other(msg.into())
}

/// `create_dir_all`, with mode 0700 on Unix for every directory it makes: a job's
/// files are not for other local users. A directory that exists keeps its mode.
fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// A directory the node holds open. [`HeldDir::path`] leads to that very
/// directory whatever its own path has become, and only while this value
/// lives, so keep it alive across every use of the path.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct HeldDir(std::fs::File);

#[cfg(target_os = "linux")]
impl HeldDir {
    /// The number can be reused once this value is dropped, so a file call made
    /// on another thread must own a share of it (`in_held`): a dropped caller
    /// leaves such a call queued.
    fn path(&self) -> PathBuf {
        use std::os::unix::io::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }

    /// Opens the directory `parts` below this one, making what is missing.
    /// A symlink at any part fails.
    fn below(&self, parts: &[&OsStr]) -> io::Result<HeldDir> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        let mut dir = self.0.try_clone()?;
        let below_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        for part in parts {
            let name = CString::new(part.as_bytes())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            // SAFETY: `dir` is a live descriptor, `name` a valid C string.
            if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
            // SAFETY: as above; the result is checked.
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), below_flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened descriptor we own.
            dir = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        Ok(HeldDir(dir))
    }
}

/// Non-Linux fallback: only the path is kept, so a swapped folder is followed.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct HeldDir(PathBuf);

#[cfg(not(target_os = "linux"))]
impl HeldDir {
    fn path(&self) -> PathBuf {
        self.0.clone()
    }

    fn below(&self, parts: &[&OsStr]) -> io::Result<HeldDir> {
        let mut dir = self.0.clone();
        dir.extend(parts);
        create_private_dir_all(&dir)?;
        Ok(HeldDir(dir))
    }
}

/// Opens the directory at `path`. Without `follow_link` a symlink in its last
/// component fails.
#[cfg(target_os = "linux")]
fn open_dir(path: &Path, follow_link: bool) -> io::Result<HeldDir> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut flags = libc::O_DIRECTORY;
    if !follow_link {
        flags |= libc::O_NOFOLLOW;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).custom_flags(flags);
    options.open(path).map(HeldDir)
}

#[cfg(not(target_os = "linux"))]
fn open_dir(path: &Path, follow_link: bool) -> io::Result<HeldDir> {
    if !follow_link && std::fs::symlink_metadata(path)?.is_symlink() {
        return Err(io::Error::other("is a symbolic link"));
    }
    if !std::fs::metadata(path)?.is_dir() {
        return Err(io::Error::other("is not a directory"));
    }
    Ok(HeldDir(path.to_path_buf()))
}

/// Opens the work root again at `resolved` after the held one was moved or
/// removed, making it and any missing parent. Never follows a link to get
/// there: the deepest folder still present must be where its path says, and
/// each part below it is opened without following links.
#[cfg(target_os = "linux")]
fn reopen_root(resolved: &Path) -> io::Result<HeldDir> {
    for ancestor in resolved.ancestors().skip(1) {
        let held = match open_dir(ancestor, true) {
            Ok(held) => held,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if std::fs::read_link(held.path())? != ancestor {
            return Err(io::Error::other(format!(
                "{} is no longer a real folder",
                ancestor.display()
            )));
        }
        let below = resolved.strip_prefix(ancestor).map_err(io::Error::other)?;
        let parts: Vec<&OsStr> = below.components().map(|c| c.as_os_str()).collect();
        return held.below(&parts);
    }
    Err(io::Error::other("it has no parent folder"))
}

/// Runs `op` on a blocking thread with the path of `dir`. The call owns a share
/// of `dir`, so the path keeps naming that folder until `op` returns, even when
/// the caller is dropped while the call is still queued.
async fn in_held<T: Send + 'static>(
    dir: &Arc<HeldDir>,
    op: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let dir = Arc::clone(dir);
    tokio::task::spawn_blocking(move || op(&dir.path()))
        .await
        .map_err(io::Error::other)?
}

/// The work root as first opened.
#[derive(Debug, Clone)]
struct Root {
    /// Where the held directory was when opened, with links resolved.
    resolved: PathBuf,
    dir: Arc<HeldDir>,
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
    /// Held from the first successful open on.
    root: Mutex<Option<Root>>,
    /// Whether a `work_root` that is a symlink may be followed when opened.
    follow_link: bool,
}

impl Stager {
    /// Places per-job working directories under `work_root`. If
    /// `work_root` is empty, falls back to the OS temp directory with a
    /// `helion-jobs` suffix. A given `work_root` may be a symlink; the
    /// default one may not, since jobs can write to the temp directory.
    pub fn new(store: Arc<dyn Store>, work_root: impl Into<PathBuf>, keep_workdir: bool) -> Self {
        let work_root = work_root.into();
        let follow_link = !work_root.as_os_str().is_empty();
        let work_root = if follow_link {
            work_root
        } else {
            std::env::temp_dir().join("helion-jobs")
        };
        Self::with_root(store, work_root, follow_link, keep_workdir)
    }

    /// Opens the root at once, so it is held before any job runs. A failure
    /// is only logged here; each later use tries again and reports it.
    fn with_root(store: Arc<dyn Store>, work_root: PathBuf, follow_link: bool, keep: bool) -> Self {
        let stager = Self {
            store,
            work_root,
            keep,
            root: Mutex::new(None),
            follow_link,
        };
        if let Err(e) = stager.current_root() {
            tracing::warn!(error = %e, "staging: open work root");
        }
        stager
    }

    /// The stored root, or else the result of opening it for the first time.
    fn stored_or_open(&self, slot: &mut Option<Root>) -> io::Result<Root> {
        if let Some(root) = slot {
            return Ok(root.clone());
        }
        let path = &self.work_root;
        let refused_link =
            || !self.follow_link && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink());
        let link_error = || {
            io::Error::other(format!(
                "work root {} is a symbolic link; check who made the link and remove it unless \
                 you made it; set --stage-work-root only for a link you made",
                path.display()
            ))
        };
        let dir = create_private_dir_all(path)
            .map_err(|e| io::Error::new(e.kind(), format!("create work root: {e}")))
            .and_then(|()| open_dir(path, self.follow_link))
            .map_err(|e| if refused_link() { link_error() } else { e })?;
        #[cfg(target_os = "linux")]
        let resolved = std::fs::read_link(dir.path())?;
        #[cfg(not(target_os = "linux"))]
        let resolved = path.clone();
        let root = Root {
            resolved,
            dir: Arc::new(dir),
        };
        *slot = Some(root.clone());
        Ok(root)
    }

    /// The held root, wherever it has been moved to. What the sweep lists.
    fn held_root(&self) -> io::Result<Arc<HeldDir>> {
        let mut slot = self.root.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(self.stored_or_open(&mut slot)?.dir)
    }

    /// The root to make a new workdir in: the held one while it is still at
    /// its resolved path, otherwise a freshly opened one at that path.
    fn current_root(&self) -> io::Result<Root> {
        let mut slot = self.root.lock().unwrap_or_else(PoisonError::into_inner);
        let root = self.stored_or_open(&mut slot)?;
        #[cfg(target_os = "linux")]
        {
            if std::fs::read_link(root.dir.path()).is_ok_and(|now| now == root.resolved) {
                return Ok(root);
            }
            let dir = reopen_root(&root.resolved).map_err(|e| {
                io::Error::other(format!(
                    "work root {} was moved or replaced: {e}",
                    root.resolved.display()
                ))
            })?;
            let root = Root {
                resolved: root.resolved,
                dir: Arc::new(dir),
            };
            *slot = Some(root.clone());
            Ok(root)
        }
        #[cfg(not(target_os = "linux"))]
        {
            create_private_dir_all(&root.resolved)?;
            Ok(root)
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
        let (root, dir, workdir_id, name, workdir) = self.mint_workdir(job_id, working_dir)?;

        let mut prepared = Prepared {
            working_dir: workdir,
            root,
            dir,
            name,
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
            let (parents, last) = split_below(&prepared.working_dir, &dest)
                .ok_or_else(|| other(format!("input {}: local_path names no file", input.name)))?;
            let parent = Arc::new(
                prepared
                    .dir
                    .below(&parents)
                    .map_err(|e| other(format!("input {}: mkdir: {e}", input.name)))?,
            );
            if let Err(e) = self.download(input, &parent, last).await {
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
            if let Some((parents, _)) = split_below(&prepared.working_dir, &dest) {
                prepared
                    .dir
                    .below(&parents)
                    .map_err(|e| other(format!("output {}: mkdir: {e}", output.name)))?;
            }
            prepared.env_additions.insert(
                format!("HELION_OUTPUT_{}", output.name),
                path_to_string(&dest),
            );
        }

        Ok(prepared)
    }

    /// Uploads every declared output and returns the resolved URIs. With
    /// `run_succeeded` false it uploads nothing and returns none: pass true
    /// only for a run with no runtime error, exit code 0 and no kill reason.
    /// A declared output that cannot be uploaded, a missing one included, is
    /// an error. Always consumes `prepared`, removing its working directory
    /// unless the stager keeps workdirs.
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
        // `root` stays alive to the end: the entry paths go through it.
        let root = match self.held_root() {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let entries = match std::fs::read_dir(root.path()) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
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

    /// Makes the job's workdir in the current root. The returned path is the
    /// resolved root joined with the name: the runtime refuses a link in it.
    fn mint_workdir(
        &self,
        job_id: &str,
        suffix: &str,
    ) -> Result<(Arc<HeldDir>, HeldDir, DirId, String, PathBuf)> {
        let root = self.current_root().map_err(|e| other(e.to_string()))?;
        let name = sanitise_job_dir_name(job_id, suffix);
        let base = root.resolved.join(&name);
        match create_workdir(&root.dir, &name) {
            Ok((dir, id)) => Ok((root.dir, dir, id, name, base)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                Err(other(format!("workdir {} already exists", base.display())))
            }
            Err(e) => Err(other(format!("create workdir: {e}"))),
        }
    }

    /// Pulls `binding.uri` into `name` under `dir`. Enforces
    /// [`MAX_INPUT_DOWNLOAD_BYTES`]. When `binding.sha256` is non-empty,
    /// routes through [`helion_artifacts::get_and_verify_to`] so staged
    /// bytes are digest-checked via a tempfile-then-rename before
    /// landing under `name` — a mismatch never leaves partial bytes
    /// visible. Memory use is O(64 KiB) regardless of artifact size.
    async fn download(
        &self,
        binding: &ArtifactBinding,
        dir: &Arc<HeldDir>,
        name: &OsStr,
    ) -> Result<()> {
        let uri = Uri(binding.uri.clone());
        let name = name.to_os_string();

        if !binding.sha256.is_empty() {
            let tmp_name = format!(".helion-stage-{}.tmp", uuid_like());
            let created = tmp_name.clone();
            let tmp = in_held(dir, move |d| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(d.join(created))
            })
            .await?;
            let mut tmp = File::from_std(tmp);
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
                let _ = in_held(dir, move |d| std::fs::remove_file(d.join(tmp_name))).await;
                return Err(e.into());
            }
            tmp.sync_all().await?;
            tmp.shutdown().await?;
            drop(tmp);
            in_held(dir, move |d| {
                std::fs::rename(d.join(tmp_name), d.join(name))
            })
            .await?;
            return Ok(());
        }

        // Unverified path: no digest committed, stream straight to the file.
        let mut src = self.store.get(&uri).await?;
        let out = in_held(dir, move |d| {
            let dest = d.join(name);
            // An earlier input with the same path is replaced; unlinking follows
            // no link, and `create_new` refuses one planted afterwards.
            match std::fs::remove_file(&dest) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest)
        })
        .await?;
        let mut out = File::from_std(out);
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
        let joined = tokio::task::spawn_blocking(move || open_nofollow(&wd, workdir_id, &parts));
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
    /// The work root the workdir was made in.
    root: Arc<HeldDir>,
    /// The workdir itself; holding it open keeps its inode from being reused.
    dir: HeldDir,
    name: String,
    workdir_id: DirId,
    job_id: String,
    outputs: Vec<ArtifactBinding>,
    keep: bool,
}

// The removal goes through the held root, so no parent can redirect it, and
// `remove_dir_all` unlinks a symlinked last component without entering it.
impl Drop for Prepared {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(self.root.path().join(&self.name)) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %self.working_dir.display(), error = %e, "staging: remove workdir");
            }
        }
    }
}

/// Creates `<root>/<name>` with mode 0700, and returns it held open with its
/// identity. Both steps go through one handle on `root`, so swapping the work
/// root between them does not change which directory is identified.
#[cfg(unix)]
fn create_workdir(root: &HeldDir, name: &str) -> io::Result<(HeldDir, DirId)> {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    let root_file = std::fs::File::open(root.path())?;
    let c_name = CString::new(name).map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
    // SAFETY: `root_file` is a live descriptor, `c_name` a valid C string.
    if unsafe { libc::mkdirat(root_file.as_raw_fd(), c_name.as_ptr(), 0o700) } < 0 {
        return Err(Error::last_os_error());
    }
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: as above; the result is checked.
    let fd = unsafe { libc::openat(root_file.as_raw_fd(), c_name.as_ptr(), flags) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a freshly opened descriptor we own.
    let dir = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let metadata = dir.metadata()?;
    let id = (metadata.dev(), metadata.ino());
    #[cfg(target_os = "linux")]
    let child = HeldDir(dir);
    #[cfg(not(target_os = "linux"))]
    let child = HeldDir(root.path().join(name));
    Ok((child, id))
}

/// Non-Unix fallback: no identity is recorded.
#[cfg(not(unix))]
fn create_workdir(root: &HeldDir, name: &str) -> io::Result<(HeldDir, DirId)> {
    let child = root.path().join(name);
    std::fs::create_dir(&child)?;
    Ok((HeldDir(child), (0, 0)))
}

/// Maps an error from [`open_nofollow`] to a staging error.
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

/// Splits `dest`, a path below `working_dir`, into the folders between them
/// and the last name. `None` if `dest` names nothing below `working_dir`.
fn split_below<'a>(working_dir: &Path, dest: &'a Path) -> Option<(Vec<&'a OsStr>, &'a OsStr)> {
    let below = dest.strip_prefix(working_dir).ok()?;
    let mut parts: Vec<&OsStr> = below.components().map(|c| c.as_os_str()).collect();
    let last = parts.pop()?;
    Some((parts, last))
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

        let stager = Stager::new(Arc::new(NoopStore), work_dir.path().to_path_buf(), false);
        let removed = stager
            .sweep_stale_workdirs(Duration::from_secs(3600))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(!stale.exists());
        assert!(fresh.exists());
    }

    #[test]
    fn sweep_is_noop_on_missing_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let stager = Stager::new(Arc::new(NoopStore), root.clone(), false);
        std::fs::remove_dir(&root).unwrap();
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

    // --- a queued file call keeps its folder held (#246) -------------------

    /// A store whose object is ready at once, so the only blocking calls
    /// `prepare` makes are the node's own file calls.
    #[cfg(target_os = "linux")]
    struct ReadyStore;

    #[cfg(target_os = "linux")]
    #[async_trait::async_trait]
    impl Store for ReadyStore {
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
            Ok(Box::pin(Cursor::new(b"data".to_vec())))
        }
        async fn stat(&self, _uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            unimplemented!()
        }
        async fn delete(&self, _uri: &Uri) -> helion_artifacts::Result<()> {
            unimplemented!()
        }
    }

    /// Handles this process has open on `dir`, removed or not.
    #[cfg(target_os = "linux")]
    fn handles_on(dir: &Path) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|e| std::fs::read_link(e.unwrap().path()).ok())
            .filter(|t| t.to_string_lossy().trim_end_matches(" (deleted)") == dir.to_string_lossy())
            .count()
    }

    #[cfg(target_os = "linux")]
    fn assert_queued_call_holds_its_folder(sha256: &str) {
        use std::future::Future;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (_tmp, tmp) = resolved_tempdir();
        let stager = Stager::new(Arc::new(ReadyStore), tmp.join("root"), false);
        let folder = tmp.join("root/job-cut/in");
        runtime.block_on(async {
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());
            {
                let inputs = [binding("A", "mem://a", "in/x", sha256)];
                let mut prepare = std::pin::pin!(stager.prepare("job-cut", "", &inputs, &[]));
                std::future::poll_fn(|cx| {
                    assert!(prepare.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
            } // the caller is gone; its file call is still queued
            assert_eq!(handles_on(&folder), 1);
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            // The queue is first in, first out: this returns after the file call.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(handles_on(&folder), 0);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_unverified_input_call_keeps_its_folder_held() {
        assert_queued_call_holds_its_folder("");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_verified_input_call_keeps_its_folder_held() {
        assert_queued_call_holds_its_folder("00");
    }

    // --- work folders stay put when swapped for links (#242) ---------------

    /// Renames `from` to `aside` and links its old path to `target`.
    #[cfg(target_os = "linux")]
    fn swap(from: &Path, aside: &Path, target: &Path) {
        std::fs::rename(from, aside).unwrap();
        std::os::unix::fs::symlink(target, from).unwrap();
    }

    /// Runs `on_first_get` once, on the first `get`, then delegates.
    #[cfg(target_os = "linux")]
    struct SwappingStore {
        inner: LocalStore,
        on_first_get: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    #[cfg(target_os = "linux")]
    #[async_trait::async_trait]
    impl Store for SwappingStore {
        async fn put(
            &self,
            key: &str,
            reader: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            size: Option<u64>,
        ) -> helion_artifacts::Result<Uri> {
            self.inner.put(key, reader, size).await
        }
        async fn get(
            &self,
            uri: &Uri,
        ) -> helion_artifacts::Result<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>> {
            let action = self.on_first_get.lock().unwrap().take();
            if let Some(action) = action {
                action();
            }
            self.inner.get(uri).await
        }
        async fn stat(&self, uri: &Uri) -> helion_artifacts::Result<helion_artifacts::Metadata> {
            self.inner.stat(uri).await
        }
        async fn delete(&self, uri: &Uri) -> helion_artifacts::Result<()> {
            self.inner.delete(uri).await
        }
    }

    /// A temp directory by its resolved path, so paths below it compare.
    #[cfg(target_os = "linux")]
    fn resolved_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    #[cfg(target_os = "linux")]
    fn make_stale(path: &Path) {
        std::fs::create_dir(path).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(7200);
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(old)).unwrap();
    }

    /// A store holding one object, which runs `action` on the first `get`.
    #[cfg(target_os = "linux")]
    async fn swapping_store(
        artifacts_dir: &Path,
        action: impl FnOnce() + Send + 'static,
    ) -> (Arc<SwappingStore>, Uri, String) {
        let inner = LocalStore::new(artifacts_dir.to_str().unwrap())
            .await
            .unwrap();
        let mut payload = Cursor::new(b"data".to_vec());
        let uri = inner.put("seed/data", &mut payload, Some(4)).await.unwrap();
        let sha256 = inner.stat(&uri).await.unwrap().sha256;
        let store = SwappingStore {
            inner,
            on_first_get: Mutex::new(Some(Box::new(action))),
        };
        (Arc::new(store), uri, sha256)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sweep_after_root_swap_keeps_outside_folders() {
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let root = tmp.join("root");
        let stager = Stager::new(Arc::new(NoopStore), root.clone(), false);
        make_stale(&root.join("stale-job"));
        make_stale(&outside.join("stale-other"));
        swap(&root, &tmp.join("moved"), &outside);

        stager
            .sweep_stale_workdirs(Duration::from_secs(3600))
            .unwrap();
        assert!(outside.join("stale-other").is_dir());
        assert!(!tmp.join("moved/stale-job").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn drop_after_root_swap_keeps_outside_folders() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let root = tmp.join("root");
        let stager = Stager::new(fixture_stager.store.clone(), root.clone(), false);
        let prepared = stager.prepare("job-drop", "", &[], &[]).await.unwrap();
        swap(&root, &tmp.join("moved"), &outside);
        let keep = outside.join("job-drop").join("keep");
        put_file(&keep, b"keep");

        drop(prepared);
        assert!(keep.is_file());
        assert!(!tmp.join("moved/job-drop").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn inputs_staged_during_root_swap_stay_in_held_folder() {
        let artifacts_dir = tempfile::tempdir().unwrap();
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let root = tmp.join("root");
        let decoy = outside.join("job-in");
        std::fs::create_dir(&decoy).unwrap();
        let (from, aside, target) = (root.clone(), tmp.join("moved"), outside.clone());
        let (store, uri, sha256) =
            swapping_store(artifacts_dir.path(), move || swap(&from, &aside, &target)).await;
        let stager = Stager::new(store, root.clone(), false);

        let inputs = vec![
            binding("A", &uri.0, "a/x", ""),
            binding("B", &uri.0, "b/y", &sha256),
        ];
        let outputs = vec![binding("M", "", "out/z/m", "")];
        let prepared = stager.prepare("job-in", "", &inputs, &outputs).await;
        let prepared = prepared.unwrap();

        assert!(std::fs::read_dir(&decoy).unwrap().next().is_none());
        let job = tmp.join("moved/job-in");
        assert_eq!(std::fs::read(job.join("a/x")).unwrap(), b"data");
        assert_eq!(std::fs::read(job.join("b/y")).unwrap(), b"data");
        assert!(job.join("out/z").is_dir());
        drop(prepared);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linked_input_folder_is_refused() {
        let artifacts_dir = tempfile::tempdir().unwrap();
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let root = tmp.join("root");
        let folder = root.join("job-link").join("in");
        let (aside, target) = (tmp.join("moved-in"), outside.clone());
        let (store, uri, _sha256) =
            swapping_store(artifacts_dir.path(), move || swap(&folder, &aside, &target)).await;
        let stager = Stager::new(store, root.clone(), false);

        let inputs = vec![
            binding("X", &uri.0, "in/x", ""),
            binding("Y", &uri.0, "in/y", ""),
        ];
        let result = stager.prepare("job-link", "", &inputs, &[]).await;
        assert!(result.is_err());
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn prepare_after_root_swap_is_refused() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let root = tmp.join("root");
        let stager = Stager::new(fixture_stager.store.clone(), root.clone(), false);
        swap(&root, &tmp.join("moved"), &outside);

        let err = stager.prepare("job-s", "", &[], &[]).await.unwrap_err();
        assert!(err.to_string().contains("moved or replaced"), "{err}");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn prepare_after_parent_of_root_swap_is_refused() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let parent = tmp.join("p");
        let stager = Stager::new(fixture_stager.store.clone(), parent.join("root"), false);
        swap(&parent, &tmp.join("moved"), &outside);

        let err = stager.prepare("job-p", "", &[], &[]).await.unwrap_err();
        assert!(err.to_string().contains("moved or replaced"), "{err}");
        assert!(!outside.join("root").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn removed_work_root_is_made_again() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let root = tmp.join("root");
        let stager = Stager::new(fixture_stager.store.clone(), root.clone(), false);
        std::fs::remove_dir(&root).unwrap();

        let prepared = stager.prepare("job-r", "", &[], &[]).await.unwrap();
        assert!(prepared.working_dir.is_dir());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linked_work_root_works() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let real = tmp.join("real");
        let link = tmp.join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let stager = Stager::new(fixture_stager.store.clone(), link, false);
        let mut payload = Cursor::new(b"data".to_vec());
        let uri = stager
            .store
            .put("seed/data", &mut payload, Some(4))
            .await
            .unwrap();

        let inputs = vec![binding("A", &uri.0, "in/a", "")];
        let outputs = vec![binding("MODEL", "", MODEL, "")];
        let prepared = stager
            .prepare("job-l", "", &inputs, &outputs)
            .await
            .unwrap();
        std::fs::write(prepared.working_dir.join(MODEL), b"weights").unwrap();
        assert_eq!(
            prepared.working_dir.canonicalize().unwrap(),
            prepared.working_dir
        );
        stager.finalize(prepared, true).await.unwrap();

        make_stale(&real.join("stale-job"));
        stager
            .sweep_stale_workdirs(Duration::from_secs(3600))
            .unwrap();
        assert!(!real.join("stale-job").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linked_default_root_is_refused() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let real = tmp.join("real");
        let link = tmp.join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let stager = Stager::with_root(fixture_stager.store.clone(), link, false, false);

        let err = stager.prepare("job-d", "", &[], &[]).await.unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert!(std::fs::read_dir(&real).unwrap().next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn removed_parent_of_work_root_is_made_again() {
        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let (_tmp, tmp) = resolved_tempdir();
        let parent = tmp.join("p");
        let stager = Stager::new(fixture_stager.store.clone(), parent.join("root"), false);
        std::fs::remove_dir_all(&parent).unwrap();

        let prepared = stager.prepare("job-rp", "", &[], &[]).await.unwrap();
        assert!(prepared.working_dir.is_dir());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn planted_link_at_input_name_is_not_followed() {
        let artifacts_dir = tempfile::tempdir().unwrap();
        let (_tmp, tmp) = resolved_tempdir();
        let (_outside, outside) = resolved_tempdir();
        let root = tmp.join("root");
        let target = outside.join("target");
        std::fs::write(&target, b"untouched").unwrap();
        let (link, linked_to) = (root.join("job-plant/in/x"), target.clone());
        let (store, uri, _sha256) = swapping_store(artifacts_dir.path(), move || {
            std::os::unix::fs::symlink(linked_to, link).unwrap()
        })
        .await;
        let stager = Stager::new(store, root.clone(), false);

        let inputs = vec![binding("X", &uri.0, "in/x", "")];
        let prepared = stager.prepare("job-plant", "", &inputs, &[]).await;
        let prepared = prepared.unwrap();

        let staged = prepared.working_dir.join("in/x");
        assert!(std::fs::symlink_metadata(&staged).unwrap().is_file());
        assert_eq!(std::fs::read(&staged).unwrap(), b"data");
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn second_input_with_the_same_path_replaces_the_first() {
        let (_artifacts_dir, _work_dir, stager) = fixture().await;
        let mut uris = Vec::new();
        for (key, body) in [("seed/one", b"one"), ("seed/two", b"two")] {
            let mut payload = Cursor::new(body.to_vec());
            uris.push(stager.store.put(key, &mut payload, Some(3)).await.unwrap());
        }

        let inputs = vec![
            binding("ONE", &uris[0].0, "in/x", ""),
            binding("TWO", &uris[1].0, "in/x", ""),
        ];
        let prepared = stager.prepare("job-same", "", &inputs, &[]).await.unwrap();
        let staged = prepared.working_dir.join("in/x");
        assert_eq!(std::fs::read(staged).unwrap(), b"two");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_default_root_refuses_a_link() {
        let default = std::env::temp_dir().join("helion-jobs");
        let existed = std::fs::symlink_metadata(&default).is_ok();
        let follows_default = Stager::new(Arc::new(NoopStore), "", false).follow_link;
        if !existed {
            // Only removes the folder `new` just made, and only while empty.
            let _ = std::fs::remove_dir(&default);
        }
        let tmp = tempfile::tempdir().unwrap();
        let given = Stager::new(Arc::new(NoopStore), tmp.path(), false);

        assert!(!follows_default);
        assert!(given.follow_link);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn work_root_and_job_folder_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let (_artifacts_dir, _work_dir, fixture_stager) = fixture().await;
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("parent");
        let root = parent.join("root");
        let stager = Stager::new(fixture_stager.store.clone(), root.clone(), false);

        let prepared = stager.prepare("job-mode", "", &[], &[]).await.unwrap();

        for dir in [&parent, &root, &prepared.working_dir] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    /// Needs `MINIO_TEST_ENDPOINT`, `_BUCKET`, `_ACCESS`, `_SECRET` and
    /// `_SSL`; `scripts/run-e2e.sh` sets them.
    #[tokio::test]
    #[ignore = "needs a live MinIO"]
    async fn live_s3_stager_uploads_output_on_finalize() {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        let endpoint = var("MINIO_TEST_ENDPOINT");
        assert!(!endpoint.is_empty(), "MINIO_TEST_ENDPOINT is not set");
        let bucket = var("MINIO_TEST_BUCKET");
        let config = helion_artifacts::Config {
            backend: "s3".into(),
            local_path: String::new(),
            s3_endpoint: endpoint,
            s3_bucket: bucket.clone(),
            s3_region: String::new(),
            s3_access_key: var("MINIO_TEST_ACCESS"),
            s3_secret_key: var("MINIO_TEST_SECRET"),
            s3_use_ssl: var("MINIO_TEST_SSL") == "1",
        };
        let store: Arc<dyn Store> = Arc::from(helion_artifacts::open(&config).await.unwrap());
        let work_dir = tempfile::tempdir().unwrap();
        let stager = Stager::new(Arc::clone(&store), work_dir.path().to_path_buf(), false);

        // Unique per run, so reruns do not see each other's objects.
        let job_id = format!("stager-it-{}-{}", std::process::id(), uuid_like());
        let failed_id = format!("{job_id}-fail");
        let outputs = vec![binding("MODEL", "", "out/model.bin", "")];
        let payload: &[u8] = b"live-stager-s3-artifact-bytes";

        let prepared = stager.prepare(&job_id, "", &[], &outputs).await.unwrap();
        put_file(&prepared.working_dir.join("out/model.bin"), payload);
        let resolved = stager.finalize(prepared, true).await;

        let failed = stager.prepare(&failed_id, "", &[], &outputs).await.unwrap();
        put_file(&failed.working_dir.join("out/model.bin"), payload);
        let skipped = stager.finalize(failed, false).await;

        // Read and delete everything before asserting, so a failure leaves
        // no object behind.
        let uri = Uri(format!("s3://{bucket}/jobs/{job_id}/out/model.bin"));
        let failed_uri = Uri(format!("s3://{bucket}/jobs/{failed_id}/out/model.bin"));
        let mut got = Vec::new();
        let read = match store.get(&uri).await {
            Ok(mut src) => tokio::io::AsyncReadExt::read_to_end(&mut src, &mut got)
                .await
                .map_err(ArtifactError::from),
            Err(e) => Err(e),
        };
        let failed_stat = store.stat(&failed_uri).await;
        let _ = store.delete(&uri).await;
        let _ = store.delete(&failed_uri).await;

        let resolved = resolved.unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].uri, uri);
        read.unwrap();
        assert_eq!(got, payload);
        assert_eq!(resolved[0].size, payload.len() as u64);
        assert_eq!(
            resolved[0].sha256,
            "12c8ca4b14a5f410a674894e1401d8cbc996834b6732989765d53821fac58bde",
        );

        assert!(skipped.unwrap().is_empty(), "a failed run reported outputs");
        assert!(
            matches!(failed_stat, Err(ArtifactError::NotFound)),
            "a failed run uploaded to {}",
            failed_uri.0
        );
    }
}
