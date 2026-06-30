//! Env-var-driven `Store` factory. Ported from `config.go`. Matches the
//! project convention of configuring subsystems via `HELION_*` environment
//! variables rather than YAML.
//!
//! The S3 backend (`s3.go`) is not yet ported — see the rust-rewrite
//! follow-up issue tracked alongside this crate. [`open`] returns
//! [`ArtifactError::Other`] for `backend = "s3"` rather than silently
//! falling back to local, matching the Go behaviour of failing loud on an
//! unknown/unsupported backend.

use std::io::Cursor;
use std::time::SystemTime;

use crate::local::LocalStore;
use crate::store::{ArtifactError, Result, Store};

/// Coordinator-startup artifact-store settings. Fields map 1:1 to env vars
/// so operators can diff their deployment against docs without a
/// cross-reference table.
#[derive(Debug, Clone)]
pub struct Config {
    pub backend: String,
    pub local_path: String,
}

impl Config {
    /// Populates a `Config` from the process environment. Unset fields
    /// receive their documented defaults.
    pub fn from_env() -> Self {
        Self {
            backend: std::env::var("HELION_ARTIFACTS_BACKEND")
                .unwrap_or_else(|_| "local".to_string()),
            local_path: std::env::var("HELION_ARTIFACTS_PATH")
                .unwrap_or_else(|_| "./artifacts".to_string()),
        }
    }
}

/// Constructs a `Store` from the given `Config`. Unknown backends return
/// an error rather than silently falling back to "local" — a typo in
/// `HELION_ARTIFACTS_BACKEND` should be loud.
pub async fn open(c: &Config) -> Result<Box<dyn Store>> {
    match c.backend.as_str() {
        "" | "local" => Ok(Box::new(LocalStore::new(&c.local_path).await?)),
        "s3" => Err(ArtifactError::Other(
            "s3 backend not yet ported to Rust (see rust-rewrite follow-up issue)".into(),
        )),
        other => Err(ArtifactError::Other(format!("unknown backend {other:?}"))),
    }
}

/// Runs an end-to-end Put→Get→Delete against the backend to prove that
/// credentials are valid, the bucket/root exists, and the round-trip is
/// healthy. Intended for the node agent's startup path: a misconfigured
/// deployment fails loud here rather than silently at the first job
/// dispatch.
///
/// The sentinel key lives under `helion-probe/<unix-nanos>` so it cannot
/// collide with real artifacts and is deleted immediately on success.
pub async fn verify_store(store: &dyn Store) -> Result<()> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let key = format!("helion-probe/{nanos}");
    let payload = b"helion-probe".to_vec();

    let mut reader = Cursor::new(payload.clone());
    let uri = store
        .put(&key, &mut reader, Some(payload.len() as u64))
        .await?;

    let result = async {
        let mut rc = store.get(&uri).await?;
        let mut got = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut rc, &mut got).await?;
        if got != payload {
            return Err(ArtifactError::Other(format!(
                "probe round-trip mismatch ({} bytes)",
                got.len()
            )));
        }
        Ok(())
    }
    .await;

    // Best-effort cleanup even on downstream failure.
    let _ = store.delete(&uri).await;
    result
}
