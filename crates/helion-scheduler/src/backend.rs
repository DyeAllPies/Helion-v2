//! Compute-backend seam (#61): a job with a non-empty `JobSpec::backend`
//! is handed to a [`ComputeBackend`] looked up by name in a
//! [`BackendRegistry`] instead of being dispatched to a Helion node.
//!
//! The registry is empty by default and nothing in this crate registers a
//! backend, so a job naming one stays pending until a backend is configured.

use std::collections::HashMap;
use std::sync::Arc;

use crate::record::JobRecord;

/// Longest accepted backend name, in bytes.
pub const MAX_BACKEND_NAME_LEN: usize = 64;

/// State of a job as reported by a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendStatus {
    Pending,
    Running,
    Succeeded,
    Failed(String),
    Cancelled,
}

/// An external place to run a job. `Send + Sync` because
/// `submit` runs on a blocking-pool thread, like
/// [`crate::recovery::NodeDispatcher::dispatch_to_node`].
///
/// The dispatch loop's poll task calls `poll`, and the job and workflow
/// cancel handlers call `cancel`.
pub trait ComputeBackend: Send + Sync {
    /// Submits `job` and returns an opaque handle for `poll`/`cancel`.
    ///
    /// The handle must be non-empty: an empty one is treated as a failed
    /// submit. `poll` and `cancel` are called from blocking threads and may
    /// be called again for the same handle, so both should be idempotent.
    /// `submit` should be idempotent per job id too: if the coordinator
    /// stops between `submit` returning and the handle being stored, the job
    /// is listed as `Lost` after the restart, not resubmitted.
    ///
    /// The record's `spec.env` holds secret values in plain text
    /// (`secret_keys` names them), so an adapter must refuse a job with
    /// `secret_keys` or strip those values before anything leaves the
    /// coordinator.
    fn submit(&self, job: &JobRecord) -> Result<String, String>;

    /// Reads the state of the run named by `handle`.
    fn poll(&self, handle: &str) -> Result<BackendStatus, String>;

    /// Asks the backend to stop the run named by `handle`.
    fn cancel(&self, handle: &str) -> Result<(), String>;
}

/// Named backends. Empty by default.
#[derive(Default, Clone)]
pub struct BackendRegistry {
    backends: HashMap<String, Arc<dyn ComputeBackend>>,
}

impl BackendRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, name: impl Into<String>, b: Arc<dyn ComputeBackend>) {
        self.backends.insert(name.into(), b);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn ComputeBackend>> {
        self.backends.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.backends.contains_key(name)
    }

    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }

    /// Registered names, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.backends.keys().cloned().collect();
        names.sort();
        names
    }
}

/// `""` is valid (a node). Otherwise 1 to [`MAX_BACKEND_NAME_LEN`] bytes of
/// `[a-z0-9_-]`, the first of them `[a-z0-9]`.
pub fn validate_backend_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Ok(());
    }
    let bytes = name.as_bytes();
    let ok = bytes.len() <= MAX_BACKEND_NAME_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-');
    if ok {
        Ok(())
    } else {
        Err(
            "backend name must be 1-64 bytes of [a-z0-9_-] starting with a letter or digit"
                .to_string(),
        )
    }
}
