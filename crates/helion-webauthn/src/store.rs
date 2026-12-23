//! `CredentialStore` — the persistence interface the register / login /
//! admin handlers depend on, and an in-memory implementation of it.
//!
//! Kept as a trait (the architecture doc's default is to avoid a trait
//! for a single implementation) because this one has two genuine,
//! independently useful backends: [`MemStore`] for tests and dev-mode
//! coordinator binaries that haven't wired persistence, and
//! [`crate::redb_store::RedbStore`] for production — the same
//! runtime-swappable shape the doc calls out as the actual exception.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::credential::{
    encode_credential_id, sort_by_registered, verify_not_replay, CredentialRecord,
};
use crate::error::{Error, Result};

pub trait CredentialStore {
    /// Inserts a new credential. Errors if the credential ID already
    /// exists — the caller treats that as "this authenticator was
    /// already registered," a harmless no-op from the hardware's
    /// perspective but worth surfacing.
    fn create(&self, rec: CredentialRecord) -> Result<()>;

    /// Returns the credential keyed by `credential_id`, or
    /// [`Error::CredentialNotFound`].
    fn get(&self, credential_id: &[u8]) -> Result<CredentialRecord>;

    /// Every credential owned by the operator whose user handle matches,
    /// newest (`registered_at`) first.
    fn list_by_operator(&self, user_handle: &[u8]) -> Result<Vec<CredentialRecord>>;

    /// Every credential in the store, newest first. Admin-facing.
    fn list(&self) -> Result<Vec<CredentialRecord>>;

    /// Removes a credential. Idempotent: deleting a missing ID is not an
    /// error, so an admin who clicks revoke twice doesn't see one.
    fn delete(&self, credential_id: &[u8]) -> Result<()>;

    /// Persists a new sign count after a successful assertion. Fails on
    /// a non-increasing count — the caller is expected to have already
    /// rejected the assertion itself.
    fn update_sign_count(&self, credential_id: &[u8], sign_count: u32) -> Result<()>;

    /// Overwrites the stored public-key blob and sign count after a
    /// successful assertion. Unlike [`CredentialStore::update_sign_count`]
    /// this performs no replay check — the caller (a ceremony library's
    /// `finish_authentication`) has already verified the assertion, and
    /// the ceremony library's own credential state (serialized into
    /// `public_key`) is the new source of truth, including for
    /// authenticators whose internal bookkeeping doesn't map cleanly onto
    /// a monotonic counter (e.g. backup-eligible passkeys).
    fn update_credential_data(
        &self,
        credential_id: &[u8],
        public_key: Vec<u8>,
        sign_count: u32,
    ) -> Result<()>;

    /// Records a successful use: bumps `last_used_at` to now. Separate
    /// from [`CredentialStore::update_credential_data`] since the latter
    /// only fires when the ceremony library reports a state change.
    fn touch_last_used(&self, credential_id: &[u8]) -> Result<()>;
}

/// Map-backed `CredentialStore` guarded by an `RwLock`. Safe for
/// concurrent use; loses its contents on restart.
#[derive(Default)]
pub struct MemStore {
    data: RwLock<HashMap<String, CredentialRecord>>,
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CredentialStore for MemStore {
    fn create(&self, rec: CredentialRecord) -> Result<()> {
        if rec.credential.id.is_empty() {
            return Err(Error::InvalidRecord("empty credential ID".to_string()));
        }
        let key = encode_credential_id(&rec.credential.id);
        let mut data = self.data.write().expect("MemStore lock poisoned");
        if data.contains_key(&key) {
            return Err(Error::AlreadyExists(key));
        }
        data.insert(key, rec);
        Ok(())
    }

    fn get(&self, credential_id: &[u8]) -> Result<CredentialRecord> {
        let key = encode_credential_id(credential_id);
        self.data
            .read()
            .expect("MemStore lock poisoned")
            .get(&key)
            .cloned()
            .ok_or(Error::CredentialNotFound)
    }

    fn list_by_operator(&self, user_handle: &[u8]) -> Result<Vec<CredentialRecord>> {
        let mut out: Vec<CredentialRecord> = self
            .data
            .read()
            .expect("MemStore lock poisoned")
            .values()
            .filter(|rec| rec.user_handle == user_handle)
            .cloned()
            .collect();
        sort_by_registered(&mut out);
        Ok(out)
    }

    fn list(&self) -> Result<Vec<CredentialRecord>> {
        let mut out: Vec<CredentialRecord> = self
            .data
            .read()
            .expect("MemStore lock poisoned")
            .values()
            .cloned()
            .collect();
        sort_by_registered(&mut out);
        Ok(out)
    }

    fn delete(&self, credential_id: &[u8]) -> Result<()> {
        let key = encode_credential_id(credential_id);
        self.data
            .write()
            .expect("MemStore lock poisoned")
            .remove(&key);
        Ok(())
    }

    fn update_sign_count(&self, credential_id: &[u8], sign_count: u32) -> Result<()> {
        let key = encode_credential_id(credential_id);
        let mut data = self.data.write().expect("MemStore lock poisoned");
        let rec = data.get_mut(&key).ok_or(Error::CredentialNotFound)?;
        verify_not_replay(rec.credential.sign_count, sign_count)?;
        rec.credential.sign_count = sign_count;
        Ok(())
    }

    fn update_credential_data(
        &self,
        credential_id: &[u8],
        public_key: Vec<u8>,
        sign_count: u32,
    ) -> Result<()> {
        let key = encode_credential_id(credential_id);
        let mut data = self.data.write().expect("MemStore lock poisoned");
        let rec = data.get_mut(&key).ok_or(Error::CredentialNotFound)?;
        rec.credential.public_key = public_key;
        rec.credential.sign_count = sign_count;
        Ok(())
    }

    fn touch_last_used(&self, credential_id: &[u8]) -> Result<()> {
        let key = encode_credential_id(credential_id);
        let mut data = self.data.write().expect("MemStore lock poisoned");
        let rec = data.get_mut(&key).ok_or(Error::CredentialNotFound)?;
        rec.last_used_at = Some(time::OffsetDateTime::now_utc());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{for_each_store, make_record};

    #[test]
    fn create_get_round_trip() {
        for_each_store(|s| {
            let rec = make_record(&[0x01, 0x02, 0x03], "alice", 0);
            s.create(rec.clone()).unwrap();
            let got = s.get(rec.id()).unwrap();
            assert_eq!(got.id(), rec.id());
            assert_eq!(got.operator_cn, "alice");
        });
    }

    #[test]
    fn create_duplicate_credential_id_errors() {
        for_each_store(|s| {
            let rec = make_record(&[0xaa, 0xbb], "alice", 0);
            s.create(rec.clone()).unwrap();
            assert!(s.create(rec).is_err());
        });
    }

    #[test]
    fn get_missing_errors_credential_not_found() {
        for_each_store(|s| {
            let err = s.get(&[0xff, 0xff]).unwrap_err();
            assert!(matches!(err, Error::CredentialNotFound));
        });
    }

    #[test]
    fn list_by_operator_scopes_per_user() {
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 0)).unwrap();
            s.create(make_record(&[0x02], "alice", 0)).unwrap();
            s.create(make_record(&[0x03], "bob", 0)).unwrap();

            let alice = s
                .list_by_operator(&crate::credential::user_handle_for("alice"))
                .unwrap();
            assert_eq!(alice.len(), 2);
            let bob = s
                .list_by_operator(&crate::credential::user_handle_for("bob"))
                .unwrap();
            assert_eq!(bob.len(), 1);
            let carol = s
                .list_by_operator(&crate::credential::user_handle_for("carol"))
                .unwrap();
            assert_eq!(carol.len(), 0);
        });
    }

    #[test]
    fn list_by_operator_ordered_newest_first() {
        for_each_store(|s| {
            let now = time::OffsetDateTime::now_utc();
            let mut a = make_record(&[0x01], "alice", 0);
            a.registered_at = now - time::Duration::hours(2);
            let mut b = make_record(&[0x02], "alice", 0);
            b.registered_at = now - time::Duration::hours(1);
            let mut c = make_record(&[0x03], "alice", 0);
            c.registered_at = now;
            s.create(a).unwrap();
            s.create(b).unwrap();
            s.create(c).unwrap();

            let list = s
                .list_by_operator(&crate::credential::user_handle_for("alice"))
                .unwrap();
            assert_eq!(list.len(), 3);
            assert_eq!(list[0].id(), &[0x03]);
            assert_eq!(list[1].id(), &[0x02]);
            assert_eq!(list[2].id(), &[0x01]);
        });
    }

    #[test]
    fn delete_is_idempotent() {
        for_each_store(|s| {
            assert!(s.delete(&[0xff]).is_ok());
        });
    }

    #[test]
    fn delete_removes_from_operator_listing() {
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 0)).unwrap();
            s.create(make_record(&[0x02], "alice", 0)).unwrap();
            s.delete(&[0x01]).unwrap();

            assert!(matches!(s.get(&[0x01]), Err(Error::CredentialNotFound)));
            let list = s
                .list_by_operator(&crate::credential::user_handle_for("alice"))
                .unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].id(), &[0x02]);
        });
    }

    #[test]
    fn update_sign_count_advances() {
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 5)).unwrap();
            s.update_sign_count(&[0x01], 7).unwrap();
            let got = s.get(&[0x01]).unwrap();
            assert_eq!(got.credential.sign_count, 7);
        });
    }

    #[test]
    fn update_sign_count_refuses_replay() {
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 10)).unwrap();
            assert!(matches!(
                s.update_sign_count(&[0x01], 9),
                Err(Error::Replay {
                    stored: 10,
                    observed: 9
                })
            ));
        });
    }

    #[test]
    fn update_sign_count_allows_zero_stay() {
        // Passkeys and some platform authenticators never advance the
        // counter — it stays at 0. Refusing that would 401 legitimate
        // logins.
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 0)).unwrap();
            assert!(s.update_sign_count(&[0x01], 0).is_ok());
        });
    }

    #[test]
    fn list_newest_first() {
        for_each_store(|s| {
            let mut a = make_record(&[0x01], "alice", 0);
            let mut b = make_record(&[0x02], "bob", 0);
            let mut c = make_record(&[0x03], "alice", 0);
            a.registered_at = time::OffsetDateTime::UNIX_EPOCH;
            b.registered_at = a.registered_at + time::Duration::seconds(1);
            c.registered_at = a.registered_at + time::Duration::seconds(2);
            s.create(a.clone()).unwrap();
            s.create(b).unwrap();
            s.create(c.clone()).unwrap();

            let got = s.list().unwrap();
            assert_eq!(got.len(), 3);
            assert_eq!(got[0].id(), c.id());
            assert_eq!(got[2].id(), a.id());
        });
    }

    #[test]
    fn list_empty_store_is_ok_empty() {
        for_each_store(|s| {
            assert_eq!(s.list().unwrap().len(), 0);
        });
    }

    #[test]
    fn update_credential_data_overwrites_blob_and_count_without_replay_check() {
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 10)).unwrap();
            // No replay check: a lower count than currently stored is
            // accepted, unlike `update_sign_count` — the ceremony library
            // that calls this has already verified the assertion.
            s.update_credential_data(&[0x01], vec![0xAB, 0xCD], 3)
                .unwrap();
            let got = s.get(&[0x01]).unwrap();
            assert_eq!(got.credential.public_key, vec![0xAB, 0xCD]);
            assert_eq!(got.credential.sign_count, 3);
        });
    }

    #[test]
    fn update_credential_data_missing_credential_errors() {
        for_each_store(|s| {
            assert!(matches!(
                s.update_credential_data(&[0xff], vec![], 0),
                Err(Error::CredentialNotFound)
            ));
        });
    }

    #[test]
    fn touch_last_used_sets_timestamp() {
        for_each_store(|s| {
            s.create(make_record(&[0x01], "alice", 0)).unwrap();
            assert!(s.get(&[0x01]).unwrap().last_used_at.is_none());
            s.touch_last_used(&[0x01]).unwrap();
            assert!(s.get(&[0x01]).unwrap().last_used_at.is_some());
        });
    }

    #[test]
    fn touch_last_used_missing_credential_errors() {
        for_each_store(|s| {
            assert!(matches!(
                s.touch_last_used(&[0xff]),
                Err(Error::CredentialNotFound)
            ));
        });
    }
}
