//! Env-var-driven `Store` factory. Ported from `config.go`. Matches the
//! project convention of configuring subsystems via `HELION_*` environment
//! variables rather than YAML.

use std::io::Cursor;
use std::time::SystemTime;

use crate::local::LocalStore;
use crate::s3::{S3Config, S3Store};
use crate::store::{ArtifactError, Result, Store};

/// Coordinator-startup artifact-store settings. Fields map 1:1 to env vars
/// so operators can diff their deployment against docs without a
/// cross-reference table.
#[derive(Debug, Clone)]
pub struct Config {
    pub backend: String,
    pub local_path: String,
    pub s3_endpoint: String,
    pub s3_bucket: String,
    pub s3_region: String,
    pub s3_access_key: String,
    pub s3_secret_key: String,
    pub s3_use_ssl: bool,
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
            s3_endpoint: std::env::var("HELION_ARTIFACTS_S3_ENDPOINT").unwrap_or_default(),
            s3_bucket: std::env::var("HELION_ARTIFACTS_S3_BUCKET").unwrap_or_default(),
            s3_region: std::env::var("HELION_ARTIFACTS_S3_REGION").unwrap_or_default(),
            s3_access_key: std::env::var("HELION_ARTIFACTS_S3_ACCESS_KEY").unwrap_or_default(),
            s3_secret_key: std::env::var("HELION_ARTIFACTS_S3_SECRET_KEY").unwrap_or_default(),
            s3_use_ssl: std::env::var("HELION_ARTIFACTS_S3_USE_SSL")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
        }
    }
}

/// Constructs a `Store` from the given `Config`. Unknown backends return
/// an error rather than silently falling back to "local" — a typo in
/// `HELION_ARTIFACTS_BACKEND` should be loud.
pub async fn open(c: &Config) -> Result<Box<dyn Store>> {
    match c.backend.as_str() {
        "" | "local" => Ok(Box::new(LocalStore::new(&c.local_path).await?)),
        "s3" => Ok(Box::new(
            S3Store::new(S3Config {
                endpoint: c.s3_endpoint.clone(),
                bucket: c.s3_bucket.clone(),
                region: c.s3_region.clone(),
                access_key: c.s3_access_key.clone(),
                secret_key: c.s3_secret_key.clone(),
                use_ssl: c.s3_use_ssl,
            })
            .await?,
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
