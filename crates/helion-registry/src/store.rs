//! `RegistryStore` — the persistence-backed half of the registry.
//!
//! Ported from `internal/registry/badger.go`/`store.go`. Unlike
//! `helion-scheduler::store::JobStore`, this holds no in-memory index —
//! the Go `BadgerStore` it replaces is disk-only too (registry metadata is
//! low-traffic compared to jobs; see `types.go`'s module doc comment), so
//! there is no precedent to deviate from and no caching layer to invent.
//! One struct serves both dataset and model operations (mirroring Go's
//! combined `Store` interface, itself always satisfied by one
//! `BadgerStore`) rather than two traits for one implementation.

use std::path::Path;

use helion_authz::Share;
use helion_persistence::Store as PersistenceStore;

use crate::record::{now_nanos, Dataset, Model};

/// Mirrors the Go sentinel errors in `store.go`.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("registry: not found")]
    NotFound,

    #[error("registry: already exists")]
    AlreadyExists,

    #[error("registry: {0}")]
    Validation(#[from] crate::validate::ValidationError),

    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),
}

pub type Result<T> = std::result::Result<T, RegistryError>;

pub struct RegistryStore {
    persistence: PersistenceStore,
}

impl RegistryStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            persistence: PersistenceStore::open(path)?,
        })
    }

    pub fn with_persistence(persistence: PersistenceStore) -> Self {
        Self { persistence }
    }

    // ── datasets ─────────────────────────────────────────────────────

    /// Mirrors `RegisterDataset`: validates, stamps `created_at`, then
    /// writes — returns [`RegistryError::AlreadyExists`] if `(name,
    /// version)` is already present. Versions are immutable; a
    /// re-register with the same key is a bug, not a mutation.
    pub fn register_dataset(&self, mut d: Dataset) -> Result<Dataset> {
        crate::validate::validate_dataset(&d)?;
        let key = helion_persistence::dataset_key(&d.name, &d.version);
        if self.persistence.get::<Dataset>(&key).is_ok() {
            return Err(RegistryError::AlreadyExists);
        }
        d.created_at_nanos = now_nanos();
        self.persistence.put(&key, &d)?;
        Ok(d)
    }

    /// Mirrors `GetDataset`.
    pub fn get_dataset(&self, name: &str, version: &str) -> Result<Dataset> {
        let key = helion_persistence::dataset_key(name, version);
        let mut d = self
            .persistence
            .get::<Dataset>(&key)
            .map_err(map_not_found)?;
        backfill_owner(&mut d.owner_principal, &d.created_by);
        Ok(d)
    }

    /// Mirrors `ListDatasets`: newest-first, 1-indexed pagination.
    pub fn list_datasets(&self, page: usize, size: usize) -> Result<(Vec<Dataset>, usize)> {
        let mut all = self
            .persistence
            .list::<Dataset>(helion_persistence::PREFIX_DATASETS.as_bytes())?;
        for d in &mut all {
            backfill_owner(&mut d.owner_principal, &d.created_by);
        }
        all.sort_by_key(|b| std::cmp::Reverse(b.created_at_nanos));
        Ok(paginate(all, page, size))
    }

    /// Mirrors `DeleteDataset`.
    pub fn delete_dataset(&self, name: &str, version: &str) -> Result<()> {
        let key = helion_persistence::dataset_key(name, version);
        self.persistence
            .get::<Dataset>(&key)
            .map_err(map_not_found)?;
        self.persistence.delete(&key)?;
        Ok(())
    }

    /// Mirrors `CountDatasets`.
    pub fn count_datasets(&self) -> Result<usize> {
        Ok(self
            .persistence
            .list::<Dataset>(helion_persistence::PREFIX_DATASETS.as_bytes())?
            .len())
    }

    /// Mirrors `UpdateDatasetShares`: read-modify-write, replacing only
    /// `shares` — every other field is untouched.
    pub fn update_dataset_shares(&self, name: &str, version: &str, shares: &[Share]) -> Result<()> {
        let key = helion_persistence::dataset_key(name, version);
        let mut d = self
            .persistence
            .get::<Dataset>(&key)
            .map_err(map_not_found)?;
        d.set_shares(shares);
        self.persistence.put(&key, &d)?;
        Ok(())
    }

    // ── models ───────────────────────────────────────────────────────

    /// Mirrors `RegisterModel`.
    pub fn register_model(&self, mut m: Model) -> Result<Model> {
        crate::validate::validate_model(&m)?;
        let key = helion_persistence::model_key(&m.name, &m.version);
        if self.persistence.get::<Model>(&key).is_ok() {
            return Err(RegistryError::AlreadyExists);
        }
        m.created_at_nanos = now_nanos();
        self.persistence.put(&key, &m)?;
        Ok(m)
    }

    /// Mirrors `GetModel`.
    pub fn get_model(&self, name: &str, version: &str) -> Result<Model> {
        let key = helion_persistence::model_key(name, version);
        let mut m = self.persistence.get::<Model>(&key).map_err(map_not_found)?;
        backfill_owner(&mut m.owner_principal, &m.created_by);
        Ok(m)
    }

    /// Mirrors `LatestModel`: chronologically latest entry for `name` —
    /// "latest" by creation time, not semantic version ordering.
    pub fn latest_model(&self, name: &str) -> Result<Model> {
        let prefix = format!("{}{}/", helion_persistence::PREFIX_MODELS, name);
        let mut all = self.persistence.list::<Model>(prefix.as_bytes())?;
        for m in &mut all {
            backfill_owner(&mut m.owner_principal, &m.created_by);
        }
        all.into_iter()
            .max_by_key(|m| m.created_at_nanos)
            .ok_or(RegistryError::NotFound)
    }

    /// Mirrors `ListModels`: newest-first, 1-indexed pagination.
    pub fn list_models(&self, page: usize, size: usize) -> Result<(Vec<Model>, usize)> {
        let mut all = self
            .persistence
            .list::<Model>(helion_persistence::PREFIX_MODELS.as_bytes())?;
        for m in &mut all {
            backfill_owner(&mut m.owner_principal, &m.created_by);
        }
        all.sort_by_key(|b| std::cmp::Reverse(b.created_at_nanos));
        Ok(paginate(all, page, size))
    }

    /// Mirrors `DeleteModel`.
    pub fn delete_model(&self, name: &str, version: &str) -> Result<()> {
        let key = helion_persistence::model_key(name, version);
        self.persistence.get::<Model>(&key).map_err(map_not_found)?;
        self.persistence.delete(&key)?;
        Ok(())
    }

    /// Mirrors `CountModels`.
    pub fn count_models(&self) -> Result<usize> {
        Ok(self
            .persistence
            .list::<Model>(helion_persistence::PREFIX_MODELS.as_bytes())?
            .len())
    }

    /// Mirrors `UpdateModelShares`.
    pub fn update_model_shares(&self, name: &str, version: &str, shares: &[Share]) -> Result<()> {
        let key = helion_persistence::model_key(name, version);
        let mut m = self.persistence.get::<Model>(&key).map_err(map_not_found)?;
        m.set_shares(shares);
        self.persistence.put(&key, &m)?;
        Ok(())
    }

    /// Mirrors `ListBySourceJob`: every model whose `source_job_id`
    /// matches, empty (not an error) if none. Linear scan — acceptable at
    /// MVP scale per the Go original's doc comment; the same secondary-
    /// index note applies if model counts grow past the low thousands.
    pub fn list_by_source_job(&self, source_job_id: &str) -> Result<Vec<Model>> {
        if source_job_id.is_empty() {
            return Ok(Vec::new());
        }
        let all = self
            .persistence
            .list::<Model>(helion_persistence::PREFIX_MODELS.as_bytes())?;
        Ok(all
            .into_iter()
            .filter(|m| m.source_job_id == source_job_id)
            .collect())
    }
}

/// `helion_persistence::Error::NotFound` is the only variant `get`
/// produces for a missing key; this maps it onto the registry's own
/// sentinel so callers don't need to know about the persistence crate's
/// error type to distinguish "missing" from "I/O failure".
fn map_not_found(e: helion_persistence::Error) -> RegistryError {
    match e {
        helion_persistence::Error::NotFound => RegistryError::NotFound,
        other => RegistryError::Persistence(other),
    }
}

/// Synthesises `owner_principal` for a record loaded from storage that
/// predates feature 36, via [`helion_authz::owner_from_legacy`]. Transient
/// — the on-disk entry isn't rewritten here; a later mutation persists the
/// synthesised value naturally if the record is ever re-saved.
fn backfill_owner(owner_principal: &mut String, created_by: &str) {
    if owner_principal.is_empty() {
        *owner_principal = helion_authz::owner_from_legacy(created_by);
    }
}

/// Converts `(page, size, total)` into a safe slice window. `page` is
/// 1-indexed; `size` of `0` falls back to 50; a page past the end returns
/// an empty window (not an error) — mirrors Go's `pageBounds`.
fn paginate<T>(all: Vec<T>, page: usize, size: usize) -> (Vec<T>, usize) {
    let total = all.len();
    let size = if size == 0 { 50 } else { size };
    let page = page.max(1);
    let start = (page - 1).saturating_mul(size);
    if start >= total {
        return (Vec::new(), total);
    }
    let end = (start + size).min(total);
    (
        all.into_iter().skip(start).take(end - start).collect(),
        total,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_authz::Action;

    fn open_temp() -> (tempfile::TempDir, RegistryStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RegistryStore::open(dir.path().join("db")).expect("open");
        (dir, store)
    }

    fn dataset(name: &str, version: &str) -> Dataset {
        Dataset {
            name: name.into(),
            version: version.into(),
            uri: "s3://bucket/x".into(),
            ..Default::default()
        }
    }

    fn model(name: &str, version: &str) -> Model {
        Model {
            name: name.into(),
            version: version.into(),
            uri: "s3://bucket/x".into(),
            ..Default::default()
        }
    }

    #[test]
    fn register_and_get_dataset() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("imagenet", "v1")).unwrap();
        let got = store.get_dataset("imagenet", "v1").unwrap();
        assert_eq!(got.name, "imagenet");
        assert!(got.created_at_nanos > 0);
    }

    #[test]
    fn register_duplicate_dataset_rejected() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("imagenet", "v1")).unwrap();
        let err = store
            .register_dataset(dataset("imagenet", "v1"))
            .unwrap_err();
        assert!(matches!(err, RegistryError::AlreadyExists));
    }

    #[test]
    fn register_invalid_dataset_rejected() {
        let (_dir, store) = open_temp();
        let mut d = dataset("imagenet", "v1");
        d.uri = "http://bad".into();
        let err = store.register_dataset(d).unwrap_err();
        assert!(matches!(err, RegistryError::Validation(_)));
    }

    #[test]
    fn get_missing_dataset_not_found() {
        let (_dir, store) = open_temp();
        let err = store.get_dataset("nope", "v1").unwrap_err();
        assert!(matches!(err, RegistryError::NotFound));
    }

    #[test]
    fn delete_dataset_then_get_not_found() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("imagenet", "v1")).unwrap();
        store.delete_dataset("imagenet", "v1").unwrap();
        assert!(matches!(
            store.get_dataset("imagenet", "v1").unwrap_err(),
            RegistryError::NotFound
        ));
    }

    #[test]
    fn delete_missing_dataset_not_found() {
        let (_dir, store) = open_temp();
        assert!(matches!(
            store.delete_dataset("nope", "v1").unwrap_err(),
            RegistryError::NotFound
        ));
    }

    #[test]
    fn list_datasets_newest_first_and_paginated() {
        let (_dir, store) = open_temp();
        for v in ["v1", "v2", "v3"] {
            store.register_dataset(dataset("imagenet", v)).unwrap();
        }
        let (page, total) = store.list_datasets(1, 2).unwrap();
        assert_eq!(total, 3);
        assert_eq!(page.len(), 2);
        // newest first: v3 registered last, sorts first.
        assert_eq!(page[0].version, "v3");
    }

    #[test]
    fn list_datasets_page_past_end_is_empty() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("imagenet", "v1")).unwrap();
        let (page, total) = store.list_datasets(5, 10).unwrap();
        assert_eq!(total, 1);
        assert!(page.is_empty());
    }

    #[test]
    fn count_datasets() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("a", "v1")).unwrap();
        store.register_dataset(dataset("b", "v1")).unwrap();
        assert_eq!(store.count_datasets().unwrap(), 2);
    }

    #[test]
    fn update_dataset_shares_replaces_list_only() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("imagenet", "v1")).unwrap();
        let shares = vec![Share {
            grantee: "user:bob".into(),
            actions: vec![Action::Read],
            granted_by: "user:owner".into(),
            granted_at: std::time::SystemTime::now(),
        }];
        store
            .update_dataset_shares("imagenet", "v1", &shares)
            .unwrap();
        let got = store.get_dataset("imagenet", "v1").unwrap();
        assert_eq!(got.shares().len(), 1);
        assert_eq!(got.uri, "s3://bucket/x");
    }

    #[test]
    fn update_shares_unknown_dataset_not_found() {
        let (_dir, store) = open_temp();
        assert!(matches!(
            store.update_dataset_shares("nope", "v1", &[]).unwrap_err(),
            RegistryError::NotFound
        ));
    }

    #[test]
    fn dataset_missing_owner_backfills_legacy() {
        let (_dir, store) = open_temp();
        let mut d = dataset("imagenet", "v1");
        d.created_by = "alice".into();
        store.register_dataset(d).unwrap();
        let got = store.get_dataset("imagenet", "v1").unwrap();
        assert_eq!(got.owner_principal, "user:alice");
    }

    #[test]
    fn dataset_missing_owner_and_created_by_backfills_legacy_sentinel() {
        let (_dir, store) = open_temp();
        store.register_dataset(dataset("imagenet", "v1")).unwrap();
        let got = store.get_dataset("imagenet", "v1").unwrap();
        assert_eq!(got.owner_principal, helion_authz::LEGACY_OWNER_ID);
    }

    #[test]
    fn register_and_get_model() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v1")).unwrap();
        let got = store.get_model("resnet", "v1").unwrap();
        assert_eq!(got.name, "resnet");
    }

    #[test]
    fn register_duplicate_model_rejected() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v1")).unwrap();
        assert!(matches!(
            store.register_model(model("resnet", "v1")).unwrap_err(),
            RegistryError::AlreadyExists
        ));
    }

    #[test]
    fn latest_model_is_chronological_not_semantic() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v2")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        store.register_model(model("resnet", "v1")).unwrap();
        // v1 was registered after v2, so chronologically v1 is "latest".
        let got = store.latest_model("resnet").unwrap();
        assert_eq!(got.version, "v1");
    }

    #[test]
    fn latest_model_missing_name_not_found() {
        let (_dir, store) = open_temp();
        assert!(matches!(
            store.latest_model("nope").unwrap_err(),
            RegistryError::NotFound
        ));
    }

    #[test]
    fn list_models_paginated_newest_first() {
        let (_dir, store) = open_temp();
        for v in ["v1", "v2"] {
            store.register_model(model("resnet", v)).unwrap();
        }
        let (page, total) = store.list_models(1, 50).unwrap();
        assert_eq!(total, 2);
        assert_eq!(page[0].version, "v2");
    }

    #[test]
    fn delete_model_then_get_not_found() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v1")).unwrap();
        store.delete_model("resnet", "v1").unwrap();
        assert!(matches!(
            store.get_model("resnet", "v1").unwrap_err(),
            RegistryError::NotFound
        ));
    }

    #[test]
    fn count_models() {
        let (_dir, store) = open_temp();
        store.register_model(model("a", "v1")).unwrap();
        assert_eq!(store.count_models().unwrap(), 1);
    }

    #[test]
    fn update_model_shares_replaces_list_only() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v1")).unwrap();
        store
            .update_model_shares(
                "resnet",
                "v1",
                &[Share {
                    grantee: "group:ml-team".into(),
                    actions: vec![Action::Read],
                    granted_by: "user:owner".into(),
                    granted_at: std::time::SystemTime::now(),
                }],
            )
            .unwrap();
        let got = store.get_model("resnet", "v1").unwrap();
        assert_eq!(got.shares().len(), 1);
    }

    #[test]
    fn list_by_source_job_filters() {
        let (_dir, store) = open_temp();
        let mut m1 = model("resnet", "v1");
        m1.source_job_id = "job-1".into();
        let mut m2 = model("resnet", "v2");
        m2.source_job_id = "job-2".into();
        store.register_model(m1).unwrap();
        store.register_model(m2).unwrap();

        let got = store.list_by_source_job("job-1").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].version, "v1");
    }

    #[test]
    fn list_by_source_job_empty_id_returns_empty() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v1")).unwrap();
        assert!(store.list_by_source_job("").unwrap().is_empty());
    }

    #[test]
    fn list_by_source_job_no_match_returns_empty_not_error() {
        let (_dir, store) = open_temp();
        store.register_model(model("resnet", "v1")).unwrap();
        assert!(store
            .list_by_source_job("nonexistent-job")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dataset_and_model_share_a_name_without_key_collision() {
        // datasets/x/v1 vs models/x/v1 are disjoint prefixes.
        let (_dir, store) = open_temp();
        store
            .register_dataset(dataset("shared-name", "v1"))
            .unwrap();
        store.register_model(model("shared-name", "v1")).unwrap();
        assert!(store.get_dataset("shared-name", "v1").is_ok());
        assert!(store.get_model("shared-name", "v1").is_ok());
    }
}
