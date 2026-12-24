//! `WebhookStore` — persistence-backed webhook registration store, ported
//! from `internal/webhooks/badger.go`. Follows the same shape as
//! `helion_groups::GroupStore` (one `redb`-backed record per key, no
//! second index — see that crate's module doc comment for why a reverse
//! index isn't worth replicating at this cardinality).

use std::path::Path;

use helion_persistence::Store as PersistenceStore;

use crate::record::{now_nanos, WebhookRecord};
use crate::validate::{
    validate_secret, validate_topics, validate_url, ValidationError, MIN_SECRET_BYTES,
};

/// Threshold at which a webhook is auto-disabled. Matches the spec in
/// issue #9 ("auto-disable after 50 consecutive failures").
pub const MAX_CONSECUTIVE_FAILURES: i32 = 50;

/// Number of delivery attempts (including the first) before an event is
/// given up on for a given webhook.
pub const MAX_DELIVERY_ATTEMPTS: u32 = 5;

#[derive(Debug, thiserror::Error)]
pub enum WebhookError {
    #[error("webhooks: not found")]
    NotFound,
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),
}

pub type Result<T> = std::result::Result<T, WebhookError>;

/// A webhook as returned to callers — [`WebhookRecord`] with nanosecond
/// timestamps decoded to [`std::time::SystemTime`].
#[derive(Debug, Clone)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    pub topics: Vec<String>,
    pub secret: String,
    pub enabled: bool,
    pub consecutive_failures: i32,
    pub last_delivery_at: Option<std::time::SystemTime>,
    pub last_error: String,
    pub created_at: std::time::SystemTime,
    pub created_by: String,
    pub updated_at: std::time::SystemTime,
}

/// The outcome of a single delivery attempt (all retries exhausted, or a
/// success), recorded via [`WebhookStore::record_delivery`].
pub struct DeliveryOutcome {
    pub success: bool,
    pub error: Option<String>,
    pub at: std::time::SystemTime,
}

fn nanos_to_time(nanos: i64) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos.max(0) as u64)
}

fn time_to_nanos(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn record_to_webhook(r: WebhookRecord) -> Webhook {
    Webhook {
        id: r.id,
        url: r.url,
        topics: r.topics,
        secret: r.secret,
        enabled: r.enabled,
        consecutive_failures: r.consecutive_failures,
        last_delivery_at: if r.last_delivery_at_nanos == 0 {
            None
        } else {
            Some(nanos_to_time(r.last_delivery_at_nanos))
        },
        last_error: r.last_error,
        created_at: nanos_to_time(r.created_at_nanos),
        created_by: r.created_by,
        updated_at: nanos_to_time(r.updated_at_nanos),
    }
}

pub struct WebhookStore {
    persistence: PersistenceStore,
}

impl WebhookStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let store = Self {
            persistence: PersistenceStore::open(path)?,
        };
        store.warn_weak_secrets();
        Ok(store)
    }

    pub fn with_persistence(persistence: PersistenceStore) -> Self {
        let store = Self { persistence };
        store.warn_weak_secrets();
        store
    }

    /// Ids of stored webhooks whose secret is shorter than
    /// [`MIN_SECRET_BYTES`]. These keep signing unchanged; they are only
    /// reported so an operator can re-register them.
    pub fn weak_secret_ids(&self) -> Result<Vec<String>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|w| w.secret.len() < MIN_SECRET_BYTES)
            .map(|w| w.id)
            .collect())
    }

    /// Best effort: a list error is ignored, never fails open.
    fn warn_weak_secrets(&self) {
        if let Ok(ids) = self.weak_secret_ids() {
            if !ids.is_empty() {
                tracing::warn!(
                    count = ids.len(),
                    ids = ?ids,
                    "webhooks: stored secrets shorter than 32 bytes keep working but weaken HMAC-SHA256 against Grover; re-register these webhooks"
                );
            }
        }
    }

    fn load(&self, id: &str) -> Result<WebhookRecord> {
        self.persistence
            .get::<WebhookRecord>(&helion_persistence::webhook_key(id))
            .map_err(|err| match err {
                helion_persistence::Error::NotFound => WebhookError::NotFound,
                other => WebhookError::Persistence(other),
            })
    }

    /// Mirrors `handleCreateWebhook`: validates the URL/topics/secret,
    /// assigns a fresh ID, and persists an enabled webhook.
    pub fn create(
        &self,
        url: &str,
        topics: &[String],
        secret: &str,
        created_by: &str,
    ) -> Result<Webhook> {
        validate_url(url)?;
        validate_topics(topics)?;
        validate_secret(secret)?;
        let now = now_nanos();
        let record = WebhookRecord {
            id: uuid::Uuid::new_v4().to_string(),
            url: url.to_string(),
            topics: topics.to_vec(),
            secret: secret.to_string(),
            enabled: true,
            consecutive_failures: 0,
            last_delivery_at_nanos: 0,
            last_error: String::new(),
            created_at_nanos: now,
            created_by: created_by.to_string(),
            updated_at_nanos: now,
        };
        self.persistence
            .put(&helion_persistence::webhook_key(&record.id), &record)?;
        Ok(record_to_webhook(record))
    }

    /// Mirrors `Get`.
    pub fn get(&self, id: &str) -> Result<Webhook> {
        Ok(record_to_webhook(self.load(id)?))
    }

    /// Mirrors `List`: every webhook, newest first.
    pub fn list(&self) -> Result<Vec<Webhook>> {
        let mut records = self
            .persistence
            .list::<WebhookRecord>(helion_persistence::PREFIX_WEBHOOKS.as_bytes())?;
        records.sort_by_key(|r| std::cmp::Reverse(r.created_at_nanos));
        Ok(records.into_iter().map(record_to_webhook).collect())
    }

    /// Mirrors `Delete`.
    pub fn delete(&self, id: &str) -> Result<()> {
        self.load(id)?; // NotFound on a missing webhook, matching the Go original.
        self.persistence
            .delete(&helion_persistence::webhook_key(id))?;
        Ok(())
    }

    /// Mirrors `RecordDelivery`: resets the failure count on success, or
    /// increments it and auto-disables once `MAX_CONSECUTIVE_FAILURES` is
    /// reached. Returns `NotFound` if the webhook was deleted mid-flight —
    /// the dispatcher should just drop the event in that case.
    pub fn record_delivery(&self, id: &str, outcome: DeliveryOutcome) -> Result<()> {
        let mut record = self.load(id)?;
        record.last_delivery_at_nanos = time_to_nanos(outcome.at);
        if outcome.success {
            record.consecutive_failures = 0;
            record.last_error.clear();
        } else {
            record.consecutive_failures += 1;
            if let Some(err) = outcome.error {
                record.last_error = err;
            }
            if record.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                record.enabled = false;
            }
        }
        record.updated_at_nanos = time_to_nanos(outcome.at);
        self.persistence
            .put(&helion_persistence::webhook_key(id), &record)?;
        Ok(())
    }
}

#[cfg(test)]
impl WebhookStore {
    /// Stands for a record stored before registration checked literal hosts.
    pub(crate) fn set_url_unvalidated(&self, id: &str, url: &str) -> Result<Webhook> {
        let mut record = self.load(id)?;
        record.url = url.to_string();
        self.persistence
            .put(&helion_persistence::webhook_key(id), &record)?;
        Ok(record_to_webhook(record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn open() -> (tempfile::TempDir, WebhookStore) {
        let dir = tempdir().unwrap();
        let store = WebhookStore::open(dir.path().join("webhooks")).unwrap();
        (dir, store)
    }

    fn topics() -> Vec<String> {
        vec!["job.completed".to_string()]
    }

    #[test]
    fn create_then_get_round_trips() {
        let (_dir, store) = open();
        let w = store
            .create(
                "https://example.com/hook",
                &topics(),
                TEST_SECRET,
                "user:admin",
            )
            .unwrap();
        assert!(w.enabled);
        assert_eq!(w.consecutive_failures, 0);
        assert!(w.last_delivery_at.is_none());

        let got = store.get(&w.id).unwrap();
        assert_eq!(got.url, "https://example.com/hook");
        assert_eq!(got.created_by, "user:admin");
    }

    #[test]
    fn create_rejects_invalid_url_topics_secret() {
        let (_dir, store) = open();
        assert!(matches!(
            store.create("", &topics(), TEST_SECRET, "a").unwrap_err(),
            WebhookError::Validation(_)
        ));
        assert!(matches!(
            store
                .create("https://x", &[], TEST_SECRET, "a")
                .unwrap_err(),
            WebhookError::Validation(_)
        ));
        assert!(matches!(
            store.create("https://x", &topics(), "", "a").unwrap_err(),
            WebhookError::Validation(_)
        ));
    }

    #[test]
    fn create_rejects_short_secret() {
        let (_dir, store) = open();
        let err = store
            .create("https://x", &topics(), &"a".repeat(31), "a")
            .unwrap_err();
        assert!(matches!(
            err,
            WebhookError::Validation(ValidationError::SecretTooShort(31))
        ));
        assert!(store
            .create("https://x", &topics(), &"a".repeat(32), "a")
            .is_ok());
    }

    fn put_short_record(store: &WebhookStore, id: &str, secret: &str) {
        let record = WebhookRecord {
            id: id.to_string(),
            url: "https://example.com/hook".to_string(),
            topics: topics(),
            secret: secret.to_string(),
            enabled: true,
            consecutive_failures: 0,
            last_delivery_at_nanos: 0,
            last_error: String::new(),
            created_at_nanos: 1,
            created_by: "legacy".to_string(),
            updated_at_nanos: 1,
        };
        store
            .persistence
            .put(&helion_persistence::webhook_key(id), &record)
            .unwrap();
    }

    #[test]
    fn weak_secret_ids_reports_pre_existing_short_secret() {
        let (_dir, store) = open();
        put_short_record(&store, "legacy-1", "shh");
        let strong = store
            .create("https://example.com/hook", &topics(), TEST_SECRET, "a")
            .unwrap();

        assert_eq!(
            store.weak_secret_ids().unwrap(),
            vec!["legacy-1".to_string()]
        );
        assert!(!store.weak_secret_ids().unwrap().contains(&strong.id));
        // The stored short secret is still readable unchanged.
        assert_eq!(store.get("legacy-1").unwrap().secret, "shh");
    }

    #[test]
    fn open_with_weak_secret_does_not_fail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("webhooks");
        {
            let store = WebhookStore::open(&path).unwrap();
            put_short_record(&store, "legacy-1", "shh");
        }
        // Reopening runs the warn path; it must succeed and keep the record.
        let store = WebhookStore::open(&path).unwrap();
        assert_eq!(store.weak_secret_ids().unwrap().len(), 1);
    }

    #[test]
    fn get_unknown_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.get("nope").unwrap_err(),
            WebhookError::NotFound
        ));
    }

    #[test]
    fn delete_removes_webhook() {
        let (_dir, store) = open();
        let w = store
            .create(
                "https://example.com/hook",
                &topics(),
                TEST_SECRET,
                "user:admin",
            )
            .unwrap();
        store.delete(&w.id).unwrap();
        assert!(matches!(
            store.get(&w.id).unwrap_err(),
            WebhookError::NotFound
        ));
    }

    #[test]
    fn delete_unknown_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store.delete("nope").unwrap_err(),
            WebhookError::NotFound
        ));
    }

    #[test]
    fn list_is_newest_first() {
        let (_dir, store) = open();
        store
            .create(
                "https://a.example.com",
                &topics(),
                TEST_SECRET,
                "user:admin",
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = store
            .create(
                "https://b.example.com",
                &topics(),
                TEST_SECRET,
                "user:admin",
            )
            .unwrap();
        let ids: Vec<_> = store.list().unwrap().into_iter().map(|w| w.id).collect();
        assert_eq!(ids[0], b.id);
    }

    #[test]
    fn record_delivery_success_resets_failures() {
        let (_dir, store) = open();
        let w = store
            .create("https://example.com", &topics(), TEST_SECRET, "user:admin")
            .unwrap();
        for _ in 0..3 {
            store
                .record_delivery(
                    &w.id,
                    DeliveryOutcome {
                        success: false,
                        error: Some("boom".into()),
                        at: std::time::SystemTime::now(),
                    },
                )
                .unwrap();
        }
        assert_eq!(store.get(&w.id).unwrap().consecutive_failures, 3);

        store
            .record_delivery(
                &w.id,
                DeliveryOutcome {
                    success: true,
                    error: None,
                    at: std::time::SystemTime::now(),
                },
            )
            .unwrap();
        let got = store.get(&w.id).unwrap();
        assert_eq!(got.consecutive_failures, 0);
        assert_eq!(got.last_error, "");
        assert!(got.last_delivery_at.is_some());
    }

    #[test]
    fn record_delivery_auto_disables_after_threshold() {
        let (_dir, store) = open();
        let w = store
            .create("https://example.com", &topics(), TEST_SECRET, "user:admin")
            .unwrap();
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            store
                .record_delivery(
                    &w.id,
                    DeliveryOutcome {
                        success: false,
                        error: Some("boom".into()),
                        at: std::time::SystemTime::now(),
                    },
                )
                .unwrap();
        }
        assert!(!store.get(&w.id).unwrap().enabled);
    }

    #[test]
    fn record_delivery_missing_webhook_not_found() {
        let (_dir, store) = open();
        assert!(matches!(
            store
                .record_delivery(
                    "nope",
                    DeliveryOutcome {
                        success: true,
                        error: None,
                        at: std::time::SystemTime::now()
                    }
                )
                .unwrap_err(),
            WebhookError::NotFound
        ));
    }
}
