//! Shared test helpers used across this crate's test modules — mirrors
//! `webauthn_test.go`'s package-level `forEachStore`/`makeRecord`
//! helpers, so the store contract is exercised identically against
//! every backend.

use time::OffsetDateTime;

use crate::credential::{user_handle_for, Credential, CredentialRecord};
use crate::redb_store::RedbStore;
use crate::store::{CredentialStore, MemStore};

/// A minimal but valid `CredentialRecord` — enough to exercise the
/// store contract; the cryptographic content is the ceremony crate's
/// concern, not this one's.
pub(crate) fn make_record(id: &[u8], subject: &str, sign_count: u32) -> CredentialRecord {
    CredentialRecord {
        credential: Credential {
            id: id.to_vec(),
            public_key: b"fake-pubkey-bytes".to_vec(),
            sign_count,
        },
        user_handle: user_handle_for(subject),
        operator_cn: subject.to_string(),
        label: "test-key".to_string(),
        bound_cert_cn: String::new(),
        registered_at: OffsetDateTime::now_utc(),
        registered_by: format!("user:{subject}"),
        last_used_at: None,
    }
}

/// Runs `f` against both backends — `MemStore` and a fresh, temp-dir
/// backed `RedbStore` — so a single test body covers the store
/// contract for each.
pub(crate) fn for_each_store(f: impl Fn(&dyn CredentialStore)) {
    let mem = MemStore::new();
    f(&mem);

    let dir = tempfile::tempdir().expect("tempdir");
    let db = helion_persistence::Store::open(dir.path().join("webauthn.redb")).expect("open store");
    let redb = RedbStore::new(&db);
    f(&redb);
}
