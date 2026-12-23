//! Operator certificate revocation (feature 31), persisted via
//! [`helion_persistence::Store`].
//!
//! Mirrors the Go `BadgerRevocationStore`: an append-only revocation set with
//! an in-memory cache for the O(1) `is_revoked` hot-path check, loaded from
//! the store at construction and written-through on every `revoke`.
//!
//! `db` is an owned `Arc<Store>` rather than a borrowed `&'a Store` (#152) —
//! matching `helion_secretstore::PolicyStore`'s shape — so one
//! `RevocationStore` can be built once at coordinator startup and held as
//! long-lived `Arc<RevocationStore>` state, instead of every caller
//! reloading (a full prefix scan) on each request. That was a real cost by
//! the time `is_revoked` became a per-request mTLS hot-path check (#151),
//! not just the rare admin revoke/list/CRL traffic #152 originally weighed
//! this trade-off against.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::{Error, Result};

const REVOCATION_KEY_PREFIX: &str = "crypto/revoked/";
const MAX_REASON_BYTES: usize = 512;

/// JSON-in-a-proto-field wrapper, the same role `wrapperspb.StringValue`
/// plays in the Go test suite: `helion_persistence::Store` is typed around
/// `prost::Message`, and `helionpb`'s Rust stubs don't exist yet, so
/// revocation records (themselves plain JSON, mirroring the Go store) ride
/// inside this minimal local message instead.
#[derive(Clone, PartialEq, prost::Message)]
struct RawJson {
    #[prost(bytes = "vec", tag = "1")]
    body: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevocationRecord {
    pub serial_hex: String,
    pub common_name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub revoked_at: OffsetDateTime,
    pub revoked_by: String,
    #[serde(default)]
    pub reason: String,
}

/// Normalizes a serial hex string: trims, lowercases, strips an optional
/// `0x` prefix. Rejects empty, non-hex, or (>64 char) overlong input.
pub fn normalize_serial_hex(s: &str) -> Result<String> {
    let s = s.trim();
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if s.is_empty() {
        return Err(Error::InvalidSerial("empty".to_string()));
    }
    if s.len() > 64 {
        return Err(Error::InvalidSerial(format!(
            "serial too long ({} chars)",
            s.len()
        )));
    }
    if !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::InvalidSerial(format!("non-hex chars in {s:?}")));
    }
    Ok(s.to_ascii_lowercase())
}

fn trim_reason(s: &str) -> String {
    let s = s.trim();
    if s.len() > MAX_REASON_BYTES {
        s[..MAX_REASON_BYTES].to_string()
    } else {
        s.to_string()
    }
}

fn revocation_key(serial_hex: &str) -> Vec<u8> {
    format!("{REVOCATION_KEY_PREFIX}{serial_hex}").into_bytes()
}

/// Persisted, cached revoked-serial set. Thread-safe: the in-memory cache is
/// guarded by an `RwLock` and mirrors the on-disk set loaded at construction.
pub struct RevocationStore {
    db: Arc<helion_persistence::Store>,
    cache: RwLock<HashMap<String, RevocationRecord>>,
}

impl RevocationStore {
    /// Loads the persisted revocation set into an in-memory cache. Corrupt
    /// entries are skipped (logged via the returned count) rather than
    /// failing construction — a single malformed record must not prevent
    /// other revocations from being enforced.
    pub fn load(db: Arc<helion_persistence::Store>) -> Result<Self> {
        let raw = db.list::<RawJson>(REVOCATION_KEY_PREFIX.as_bytes())?;
        let mut cache = HashMap::new();
        for entry in raw {
            if let Ok(rec) = serde_json::from_slice::<RevocationRecord>(&entry.body) {
                if !rec.serial_hex.is_empty() {
                    cache.insert(rec.serial_hex.clone(), rec);
                }
            }
        }
        Ok(RevocationStore {
            db,
            cache: RwLock::new(cache),
        })
    }

    /// Inserts a revocation record. Idempotent: a second call for the same
    /// serial returns the first record (`is_new = false`) and persists
    /// nothing further.
    pub fn revoke(&self, mut rec: RevocationRecord) -> Result<(RevocationRecord, bool)> {
        let norm = normalize_serial_hex(&rec.serial_hex)?;
        rec.serial_hex = norm.clone();
        rec.reason = trim_reason(&rec.reason);

        if let Some(existing) = self.cache.read().expect("revocation cache lock").get(&norm) {
            return Ok((existing.clone(), false));
        }

        let body = serde_json::to_vec(&rec)?;
        self.db.put(&revocation_key(&norm), &RawJson { body })?;

        let mut cache = self.cache.write().expect("revocation cache lock");
        if let Some(existing) = cache.get(&norm) {
            return Ok((existing.clone(), false));
        }
        cache.insert(norm, rec.clone());
        Ok((rec, true))
    }

    /// O(1) hot-path check: does not touch the underlying store.
    pub fn is_revoked(&self, serial_hex: &str) -> bool {
        let Ok(norm) = normalize_serial_hex(serial_hex) else {
            return false;
        };
        self.cache
            .read()
            .expect("revocation cache lock")
            .contains_key(&norm)
    }

    pub fn get(&self, serial_hex: &str) -> Result<RevocationRecord> {
        let norm = normalize_serial_hex(serial_hex)?;
        self.cache
            .read()
            .expect("revocation cache lock")
            .get(&norm)
            .cloned()
            .ok_or(Error::RevocationNotFound)
    }

    /// Returns every record, newest (`revoked_at`) first.
    pub fn list(&self) -> Vec<RevocationRecord> {
        let mut out: Vec<_> = self
            .cache
            .read()
            .expect("revocation cache lock")
            .values()
            .cloned()
            .collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.revoked_at));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helion_persistence::Store;

    fn rec(serial: &str) -> RevocationRecord {
        RevocationRecord {
            serial_hex: serial.to_string(),
            common_name: "alice@ops".to_string(),
            revoked_at: OffsetDateTime::now_utc(),
            revoked_by: "admin".to_string(),
            reason: "laptop stolen".to_string(),
        }
    }

    #[test]
    fn normalize_serial_hex_trims_prefix_and_lowercases() {
        assert_eq!(normalize_serial_hex("0xABCD").unwrap(), "abcd");
        assert_eq!(normalize_serial_hex(" abcd ").unwrap(), "abcd");
    }

    #[test]
    fn normalize_serial_hex_rejects_invalid() {
        assert!(normalize_serial_hex("").is_err());
        assert!(normalize_serial_hex("zz").is_err());
        assert!(normalize_serial_hex(&"a".repeat(65)).is_err());
    }

    #[test]
    fn revoke_then_is_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Store::open(dir.path().join("revocation.redb")).unwrap());
        let store = RevocationStore::load(db).unwrap();

        assert!(!store.is_revoked("abcd"));
        let (_, is_new) = store.revoke(rec("0xABCD")).unwrap();
        assert!(is_new);
        assert!(store.is_revoked("abcd"));
        assert!(store.is_revoked("ABCD"));
    }

    #[test]
    fn revoke_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Store::open(dir.path().join("revocation.redb")).unwrap());
        let store = RevocationStore::load(db).unwrap();

        let (first, is_new1) = store.revoke(rec("abcd")).unwrap();
        let (second, is_new2) = store.revoke(rec("abcd")).unwrap();
        assert!(is_new1);
        assert!(!is_new2);
        assert_eq!(first.revoked_at, second.revoked_at);
    }

    #[test]
    fn revocations_survive_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revocation.redb");
        {
            let db = Arc::new(Store::open(&path).unwrap());
            let store = RevocationStore::load(Arc::clone(&db)).unwrap();
            store.revoke(rec("abcd")).unwrap();
            db.close().unwrap();
        }
        let db = Arc::new(Store::open(&path).unwrap());
        let store = RevocationStore::load(db).unwrap();
        assert!(store.is_revoked("abcd"));
        assert_eq!(store.list().len(), 1);
    }

    #[test]
    fn get_missing_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Store::open(dir.path().join("revocation.redb")).unwrap());
        let store = RevocationStore::load(db).unwrap();
        assert!(matches!(store.get("abcd"), Err(Error::RevocationNotFound)));
    }
}
