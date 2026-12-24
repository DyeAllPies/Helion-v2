//! The hybrid signature over the audit daily root, and the custody of the key
//! that makes it. Every rejection asserts its error variant, so a check that
//! stops working cannot hide behind another kind of failure.

use std::sync::Arc;

use helion_audit::{AuditPublicKeys, AuditSigner, DailyRoot, Error, Logger};
use helion_persistence::{audit_sign_pub_key, audit_sign_seed_enc_key, Store};
use helion_pqcrypto::paramset::PqcDsa;
use helion_secretstore::{EncryptedEnvValue, KeyRing};
use tempfile::TempDir;
use time::macros::date;
use time::OffsetDateTime;

fn open_store() -> (TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
    (dir, store)
}

fn day1() -> OffsetDateTime {
    date!(2026 - 1 - 5).midnight().assume_utc()
}

fn day2() -> OffsetDateTime {
    date!(2026 - 1 - 6).midnight().assume_utc()
}

fn signing_logger(store: &Arc<Store>, signer: AuditSigner) -> (Logger, AuditPublicKeys) {
    let keys = signer.public_keys().clone();
    let logger = Logger::new(store.clone(), None).with_signer(Some(Arc::new(signer)));
    (logger, keys)
}

/// A store holding one signed root, for 2026-01-05.
fn one_signed_day() -> (TempDir, Arc<Store>, Logger, AuditPublicKeys) {
    let (dir, store) = open_store();
    let signer = AuditSigner::generate(PqcDsa::MlDsa65).unwrap();
    let (logger, keys) = signing_logger(&store, signer);
    logger.compute_daily_root(day1()).unwrap();
    (dir, store, logger, keys)
}

/// A store whose first root is unsigned and whose second is signed.
fn unsigned_then_signed() -> (TempDir, Logger, AuditPublicKeys) {
    let (dir, store) = open_store();
    Logger::new(store.clone(), None)
        .compute_daily_root(day1())
        .unwrap();
    let signer = AuditSigner::generate(PqcDsa::MlDsa65).unwrap();
    let (logger, keys) = signing_logger(&store, signer);
    logger.compute_daily_root(day2()).unwrap();
    (dir, logger, keys)
}

/// Rewrites the stored root of `date` the way a writer of the audit store could.
fn tamper(store: &Store, logger: &Logger, date: &str, edit: impl FnOnce(&mut DailyRoot)) {
    let mut dr = logger
        .all_daily_roots()
        .unwrap()
        .into_iter()
        .find(|dr| dr.date == date)
        .unwrap();
    edit(&mut dr);
    store
        .put_raw(
            format!("audit_root:{date}").as_bytes(),
            &serde_json::to_vec(&dr).unwrap(),
        )
        .unwrap();
}

/// Changes the first hex digit, so the string still decodes.
fn flip_first_digit(hex: &mut String) {
    let other = if hex.starts_with('0') { "1" } else { "0" };
    hex.replace_range(..1, other);
}

fn rejection(logger: &Logger, keys: &AuditPublicKeys, require_signed: bool) -> String {
    let res = logger.verify_signed_roots(keys, require_signed).unwrap();
    assert!(!res.valid, "verified: {res:?}");
    res.reason.unwrap()
}

#[test]
fn signed_root_verifies_with_both_signatures() {
    let (_dir, _store, logger, keys) = one_signed_day();
    let roots = logger.all_daily_roots().unwrap();
    let sig = roots[0].signature.as_ref().expect("root is signed");
    assert_eq!(keys.ed25519.len(), 64);
    assert_eq!(sig.ed25519.len(), 128);

    let res = logger.verify_signed_roots(&keys, true).unwrap();
    assert!(res.valid, "{res:?}");
    assert_eq!(res.days_checked, 1);
    assert_eq!(res.unsigned_days, 0);
}

#[test]
fn tampered_ed25519_signature_is_rejected() {
    let (_dir, store, logger, keys) = one_signed_day();
    tamper(&store, &logger, "2026-01-05", |dr| {
        flip_first_digit(&mut dr.signature.as_mut().unwrap().ed25519)
    });
    let reason = rejection(&logger, &keys, true);
    assert!(reason.contains("Ed25519 signature failed"), "{reason}");
}

#[test]
fn tampered_mldsa_signature_is_rejected() {
    let (_dir, store, logger, keys) = one_signed_day();
    tamper(&store, &logger, "2026-01-05", |dr| {
        flip_first_digit(&mut dr.signature.as_mut().unwrap().mldsa)
    });
    let reason = rejection(&logger, &keys, true);
    assert!(reason.contains("ML-DSA signature failed"), "{reason}");
}

#[test]
fn edited_event_count_is_rejected() {
    let (_dir, store, logger, keys) = one_signed_day();
    // The chain check never reads the count: only the signatures cover it.
    tamper(&store, &logger, "2026-01-05", |dr| dr.event_count += 1);
    let reason = rejection(&logger, &keys, true);
    assert!(
        reason.contains("Ed25519 and ML-DSA signatures both failed"),
        "{reason}"
    );
}

#[test]
fn stripped_signature_after_a_signed_root_is_rejected() {
    let (_dir, store, logger, keys) = one_signed_day();
    logger.compute_daily_root(day2()).unwrap();
    tamper(&store, &logger, "2026-01-06", |dr| dr.signature = None);

    let res = logger.verify_signed_roots(&keys, false).unwrap();
    assert!(!res.valid, "{res:?}");
    assert_eq!(
        res.reason.as_deref(),
        Some("unsigned root after signing began")
    );
    assert_eq!(res.broken_at.as_deref(), Some("2026-01-06"));
}

#[test]
fn leading_unsigned_root_is_accepted_and_counted() {
    let (_dir, logger, keys) = unsigned_then_signed();
    let res = logger.verify_signed_roots(&keys, false).unwrap();
    assert!(res.valid, "{res:?}");
    assert_eq!(res.unsigned_days, 1);
    assert_eq!(res.days_checked, 2);
}

#[test]
fn require_signed_rejects_a_leading_unsigned_root() {
    let (_dir, logger, keys) = unsigned_then_signed();
    assert_eq!(
        rejection(&logger, &keys, true),
        "unsigned root, signatures required"
    );
}

#[test]
fn level_87_signs_and_verifies() {
    let (_dir, store) = open_store();
    let signer = AuditSigner::generate(PqcDsa::MlDsa87).unwrap();
    let (logger, keys) = signing_logger(&store, signer);
    assert_eq!(keys.mldsa_level, 87);
    logger.compute_daily_root(day1()).unwrap();
    let res = logger.verify_signed_roots(&keys, true).unwrap();
    assert!(res.valid, "{res:?}");
}

fn ring() -> KeyRing {
    KeyRing::new(1.try_into().unwrap(), &[7u8; 32]).unwrap()
}

fn load(store: &Store, ring: Option<&KeyRing>) -> helion_audit::Result<Option<AuditSigner>> {
    AuditSigner::load_or_create(store, ring, PqcDsa::MlDsa65)
}

fn create(store: &Store) -> AuditSigner {
    load(store, Some(&ring()))
        .unwrap()
        .expect("a keyring gives a signer")
}

#[test]
fn reopened_sealed_seeds_give_the_same_key() {
    let (_dir, store) = open_store();
    let (logger, keys) = signing_logger(&store, create(&store));
    logger.compute_daily_root(day1()).unwrap();
    drop(logger);

    let reopened = create(&store);
    assert_eq!(reopened.public_keys(), &keys);
    let (logger, _) = signing_logger(&store, reopened);
    let res = logger.verify_signed_roots(&keys, true).unwrap();
    assert!(res.valid, "{res:?}");

    let env: EncryptedEnvValue = store.get(&audit_sign_seed_enc_key()).unwrap();
    assert_eq!(ring().decrypt(&env).unwrap().len(), 67);
}

#[test]
fn sealed_seeds_without_a_keyring_fail_closed() {
    let (_dir, store) = open_store();
    create(&store);
    assert!(matches!(load(&store, None), Err(Error::AuditKeyLocked)));
}

#[test]
fn no_keyring_and_no_record_mints_no_key() {
    let (_dir, store) = open_store();
    assert!(matches!(load(&store, None), Ok(None)));
    for key in [audit_sign_seed_enc_key(), audit_sign_pub_key()] {
        assert!(matches!(
            store.get_raw(&key),
            Err(helion_persistence::Error::NotFound)
        ));
    }
}

#[test]
fn published_keys_that_differ_from_the_seeds_are_refused() {
    let (_dir, store) = open_store();
    create(&store);
    let other = AuditSigner::generate(PqcDsa::MlDsa65).unwrap();
    store
        .put_raw(
            &audit_sign_pub_key(),
            &serde_json::to_vec(other.public_keys()).unwrap(),
        )
        .unwrap();
    assert!(matches!(
        load(&store, Some(&ring())),
        Err(Error::AuditKeyInconsistent(_))
    ));
}

#[test]
fn published_keys_without_sealed_seeds_are_refused() {
    let (_dir, store) = open_store();
    create(&store);
    store.delete(&audit_sign_seed_enc_key()).unwrap();
    assert!(matches!(
        load(&store, Some(&ring())),
        Err(Error::AuditKeyInconsistent(_))
    ));
    assert!(matches!(
        store.get_raw(&audit_sign_seed_enc_key()),
        Err(helion_persistence::Error::NotFound)
    ));
}
