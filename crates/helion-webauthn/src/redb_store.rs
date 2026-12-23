//! `RedbStore` — a `helion-persistence`-backed `CredentialStore`.
//!
//! ## Key layout
//!
//! Primary key:   `webauthn/credentials/<base64url-id>` → full JSON record
//! Reverse index: `webauthn/by-operator/<base64url-handle>/<base64url-id>` → full JSON record
//!
//! The reverse index stores the **full record** under both keys, diverging
//! from Go's `BadgerStore` which stored an empty marker and did a second
//! targeted `Get` per match (exploiting BadgerDB's keys-only iterator).
//! `helion_persistence::Store::list<T>` always decodes every
//! prefix-matching value — there's no keys-only scan mode — so the Rust
//! port trades ~2x disk writes for one round trip instead of two.
//!
//! `Store` exposes no multi-key transaction, so `create`/`delete`/
//! `update_sign_count` write both keys as sequential calls. This is
//! consistent with every other `Store` consumer in this codebase.

use std::path::Path;

use helion_persistence::Store as PersistenceStore;
use prost::Message;

use crate::credential::{
    encode_credential_id, sort_by_registered, verify_not_replay, CredentialRecord,
};
use crate::error::{Error, Result};
use crate::store::CredentialStore;

const CREDENTIAL_KEY_PREFIX: &str = "webauthn/credentials/";
const BY_OPERATOR_KEY_PREFIX: &str = "webauthn/by-operator/";

/// Carries serde_json payloads through `Store`'s proto-typed API —
/// same pattern as `helion_pqcrypto::revocation::RawJson`.
#[derive(Message)]
struct RawJson {
    #[prost(bytes = "vec", tag = "1")]
    body: Vec<u8>,
}

fn credential_key(id: &[u8]) -> String {
    format!("{}{}", CREDENTIAL_KEY_PREFIX, encode_credential_id(id))
}

fn by_operator_key(user_handle: &[u8], id: &[u8]) -> String {
    format!(
        "{}{}/{}",
        BY_OPERATOR_KEY_PREFIX,
        encode_credential_id(user_handle),
        encode_credential_id(id)
    )
}

fn by_operator_prefix(user_handle: &[u8]) -> String {
    format!(
        "{}{}/",
        BY_OPERATOR_KEY_PREFIX,
        encode_credential_id(user_handle)
    )
}

fn encode_record(rec: &CredentialRecord) -> Result<RawJson> {
    Ok(RawJson {
        body: serde_json::to_vec(rec)?,
    })
}

fn decode_all(raws: Vec<RawJson>) -> Result<Vec<CredentialRecord>> {
    raws.iter()
        .map(|r| serde_json::from_slice(&r.body).map_err(Error::from))
        .collect()
}

/// `redb`-backed `CredentialStore`. Reads through to disk on every call;
/// no in-memory cache — mirrors Go's `BadgerStore`'s own no-cache design,
/// and appropriate since WebAuthn credential lookups are not on any
/// frequent hot path.
///
/// Owns its `Store` rather than borrowing it (unlike an earlier version
/// of this type) — mirrors `helion_registry::RegistryStore`,
/// `helion_scheduler::JobStore`, etc., which all own the `Store` they're
/// backed by. A borrowing `RedbStore<'a>` couldn't be held in a
/// `'static Arc<dyn CredentialStore>` (a coordinator binary's state
/// shape) without a self-owning wrapper.
pub struct RedbStore {
    db: PersistenceStore,
}

impl RedbStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: PersistenceStore::open(path)?,
        })
    }

    pub fn with_persistence(db: PersistenceStore) -> Self {
        Self { db }
    }

    /// Closes the underlying `Store`. Test-only: production callers hold
    /// this for the coordinator's lifetime and never call it.
    #[cfg(test)]
    fn close(&self) -> Result<()> {
        self.db.close().map_err(Error::from)
    }
}

impl CredentialStore for RedbStore {
    fn create(&self, rec: CredentialRecord) -> Result<()> {
        if rec.credential.id.is_empty() {
            return Err(Error::InvalidRecord("empty credential ID".to_string()));
        }
        let ckey = credential_key(&rec.credential.id);
        if self.db.get::<RawJson>(ckey.as_bytes()).is_ok() {
            return Err(Error::AlreadyExists(encode_credential_id(
                &rec.credential.id,
            )));
        }
        let okey = by_operator_key(&rec.user_handle, &rec.credential.id);
        let raw = encode_record(&rec)?;
        self.db.put(ckey.as_bytes(), &raw)?;
        self.db.put(okey.as_bytes(), &raw)?;
        Ok(())
    }

    fn get(&self, credential_id: &[u8]) -> Result<CredentialRecord> {
        let key = credential_key(credential_id);
        let raw = self
            .db
            .get::<RawJson>(key.as_bytes())
            .map_err(|e| match e {
                helion_persistence::Error::NotFound => Error::CredentialNotFound,
                other => Error::Persistence(other),
            })?;
        Ok(serde_json::from_slice(&raw.body)?)
    }

    fn list_by_operator(&self, user_handle: &[u8]) -> Result<Vec<CredentialRecord>> {
        let prefix = by_operator_prefix(user_handle);
        let raws = self.db.list::<RawJson>(prefix.as_bytes())?;
        let mut out = decode_all(raws)?;
        sort_by_registered(&mut out);
        Ok(out)
    }

    fn list(&self) -> Result<Vec<CredentialRecord>> {
        let raws = self.db.list::<RawJson>(CREDENTIAL_KEY_PREFIX.as_bytes())?;
        let mut out = decode_all(raws)?;
        sort_by_registered(&mut out);
        Ok(out)
    }

    fn delete(&self, credential_id: &[u8]) -> Result<()> {
        // Need the user_handle to delete the reverse-index key.
        // If the primary key is missing, treat as idempotent success.
        let ckey = credential_key(credential_id);
        let rec: CredentialRecord = match self.db.get::<RawJson>(ckey.as_bytes()) {
            Ok(raw) => serde_json::from_slice(&raw.body)?,
            Err(helion_persistence::Error::NotFound) => return Ok(()),
            Err(e) => return Err(Error::Persistence(e)),
        };
        let okey = by_operator_key(&rec.user_handle, credential_id);
        self.db.delete(ckey.as_bytes())?;
        self.db.delete(okey.as_bytes())?;
        Ok(())
    }

    fn update_sign_count(&self, credential_id: &[u8], sign_count: u32) -> Result<()> {
        let ckey = credential_key(credential_id);
        let raw = self
            .db
            .get::<RawJson>(ckey.as_bytes())
            .map_err(|e| match e {
                helion_persistence::Error::NotFound => Error::CredentialNotFound,
                other => Error::Persistence(other),
            })?;
        let mut rec: CredentialRecord = serde_json::from_slice(&raw.body)?;
        verify_not_replay(rec.credential.sign_count, sign_count)?;
        rec.credential.sign_count = sign_count;
        let updated = encode_record(&rec)?;
        let okey = by_operator_key(&rec.user_handle, credential_id);
        self.db.put(ckey.as_bytes(), &updated)?;
        self.db.put(okey.as_bytes(), &updated)?;
        Ok(())
    }

    fn update_credential_data(
        &self,
        credential_id: &[u8],
        public_key: Vec<u8>,
        sign_count: u32,
    ) -> Result<()> {
        let ckey = credential_key(credential_id);
        let raw = self
            .db
            .get::<RawJson>(ckey.as_bytes())
            .map_err(|e| match e {
                helion_persistence::Error::NotFound => Error::CredentialNotFound,
                other => Error::Persistence(other),
            })?;
        let mut rec: CredentialRecord = serde_json::from_slice(&raw.body)?;
        rec.credential.public_key = public_key;
        rec.credential.sign_count = sign_count;
        let updated = encode_record(&rec)?;
        let okey = by_operator_key(&rec.user_handle, credential_id);
        self.db.put(ckey.as_bytes(), &updated)?;
        self.db.put(okey.as_bytes(), &updated)?;
        Ok(())
    }

    fn touch_last_used(&self, credential_id: &[u8]) -> Result<()> {
        let ckey = credential_key(credential_id);
        let raw = self
            .db
            .get::<RawJson>(ckey.as_bytes())
            .map_err(|e| match e {
                helion_persistence::Error::NotFound => Error::CredentialNotFound,
                other => Error::Persistence(other),
            })?;
        let mut rec: CredentialRecord = serde_json::from_slice(&raw.body)?;
        rec.last_used_at = Some(time::OffsetDateTime::now_utc());
        let updated = encode_record(&rec)?;
        let okey = by_operator_key(&rec.user_handle, credential_id);
        self.db.put(ckey.as_bytes(), &updated)?;
        self.db.put(okey.as_bytes(), &updated)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_record;

    #[test]
    fn credentials_survive_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("webauthn.redb");

        {
            let store = RedbStore::open(path.clone()).expect("open");
            store.create(make_record(&[0x01], "alice", 0)).unwrap();
            store.create(make_record(&[0x02], "bob", 0)).unwrap();
        }

        {
            let store = RedbStore::open(path).expect("reopen");
            let list = store.list().unwrap();
            assert_eq!(list.len(), 2);
        }
    }

    #[test]
    fn list_read_error_branch_after_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = RedbStore::open(dir.path().join("webauthn.redb")).expect("open");
        store.create(make_record(&[0x01], "alice", 0)).unwrap();
        store.close().unwrap();
        assert!(store.list().is_err());
    }
}
