//! At-rest encryption for the JWT signing secret and the root token.
//!
//! Both values are read directly from the store by anyone with filesystem
//! access — no token needs to be "stolen" first. When a
//! [`helion_secretstore::KeyRing`] is configured (the same KEK the
//! coordinator uses for job-secret envelopes), both are wrapped in an
//! [`helion_secretstore::EncryptedEnvValue`] under a distinct `...:enc`
//! key. The legacy plaintext key is consulted as a fallback so a
//! coordinator that already has a plaintext secret on disk keeps working;
//! the first read with a keyring configured re-encrypts it under the enc
//! key and deletes the plaintext copy (one-time migration, not a flag
//! day).
//!
//! Without a keyring, behaviour is unchanged: plaintext at the legacy key.
//! If an enc-key record exists but no keyring is configured, this fails
//! closed rather than silently leaving auth broken.

use helion_persistence::{Error as StoreError, Store};
use helion_secretstore::{EncryptedEnvValue, KeyRing};

use crate::error::{Error, Result};

/// The result of reading a sealed secret: the plaintext, and whether it
/// was found in legacy plaintext form while a keyring is configured (in
/// which case the caller must re-persist it via [`put_sealed_secret`] to
/// complete the one-time migration).
pub(crate) struct SealedSecret {
    pub(crate) plaintext: Vec<u8>,
    pub(crate) needs_migration: bool,
}

pub(crate) fn get_sealed_secret(
    store: &Store,
    ring: Option<&KeyRing>,
    plain_key: &[u8],
    enc_key: &[u8],
) -> Result<SealedSecret> {
    match store.get::<EncryptedEnvValue>(enc_key) {
        Ok(env) => {
            let Some(ring) = ring else {
                return Err(Error::SecretLocked);
            };
            let plaintext = ring.decrypt(&env)?;
            return Ok(SealedSecret {
                plaintext,
                needs_migration: false,
            });
        }
        Err(_) => {
            // Any error reading the enc key (not found, decode failure,
            // ...) falls through to the legacy plaintext path, mirroring
            // the Go original's "encErr == nil && len(encData) > 0" gate.
        }
    }

    match store.get_raw(plain_key) {
        Ok(plain) => Ok(SealedSecret {
            plaintext: plain,
            needs_migration: ring.is_some(),
        }),
        Err(StoreError::NotFound) => Err(Error::Persistence(StoreError::NotFound)),
        Err(e) => Err(e.into()),
    }
}

/// Persists `value` under `enc_key` (wrapped) when `ring` is `Some`, or
/// under `plain_key` (raw) otherwise. When wrapping, any stale plaintext
/// copy at `plain_key` is removed so the secret doesn't linger in both
/// forms.
pub(crate) fn put_sealed_secret(
    store: &Store,
    ring: Option<&KeyRing>,
    plain_key: &[u8],
    enc_key: &[u8],
    value: &[u8],
) -> Result<()> {
    match ring {
        None => Ok(store.put_raw(plain_key, value)?),
        Some(ring) => {
            let env = ring.encrypt(value)?;
            store.put(enc_key, &env)?;
            let _ = store.delete(plain_key);
            Ok(())
        }
    }
}

/// Store keys of every sealed record the auth store holds, each an
/// [`EncryptedEnvValue`]. A new sealed auth record must be added here, or a
/// KEK rotation leaves it under the old KEK.
fn sealed_auth_keys() -> [Vec<u8>; 5] {
    [
        helion_persistence::ca_key_enc_key(),
        helion_persistence::ca_mldsa_seed_enc_key(),
        helion_persistence::jwt_secret_enc_key(),
        helion_persistence::root_token_enc_key(),
        helion_persistence::audit_sign_seed_enc_key(),
    ]
}

/// Re-wraps every sealed record of the auth store under `ring`'s active KEK.
///
/// Returns `(rewrapped, scanned)`: records re-written, and records present.
/// An absent record is skipped. Any other read error (a decode failure
/// included) and any KEK that is not loaded is an error naming the record's
/// store key. When this returns `Ok`, no sealed auth record is left under an
/// older KEK version, so that version may be dropped. It is idempotent and
/// safe to retry after an error.
pub fn rewrap_auth_secrets(store: &Store, ring: &KeyRing) -> Result<(usize, usize)> {
    let (mut rewrapped, mut scanned) = (0, 0);
    for key in sealed_auth_keys() {
        let name = String::from_utf8_lossy(&key).into_owned();
        let env = match store.get::<EncryptedEnvValue>(&key) {
            Ok(env) => env,
            Err(StoreError::NotFound) => continue,
            Err(e) => return Err(Error::Rewrap(name, e.to_string())),
        };
        scanned += 1;
        let new = ring
            .rewrap(&env)
            .map_err(|e| Error::Rewrap(name.clone(), e.to_string()))?;
        if new.kek_version == env.kek_version {
            continue;
        }
        store
            .put(&key, &new)
            .map_err(|e| Error::Rewrap(name, e.to_string()))?;
        rewrapped += 1;
    }
    Ok((rewrapped, scanned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;
    use tempfile::{tempdir, TempDir};

    fn v(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    /// Listed literally, not taken from [`sealed_auth_keys`]: a record dropped
    /// from that list must still be seeded here, so the sweep test sees it.
    fn records() -> [(Vec<u8>, &'static [u8]); 5] {
        [
            (helion_persistence::ca_key_enc_key(), b"ca-key"),
            (helion_persistence::ca_mldsa_seed_enc_key(), b"ca-seed"),
            (helion_persistence::jwt_secret_enc_key(), b"jwt-secret"),
            (helion_persistence::root_token_enc_key(), b"root-token"),
            (helion_persistence::audit_sign_seed_enc_key(), b"audit-seed"),
        ]
    }

    /// A store holding all five records sealed under v1, and the v1 ring.
    fn sealed_under_v1() -> (TempDir, Store, KeyRing) {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let ring = KeyRing::new(v(1), &[7u8; 32]).unwrap();
        for (key, plain) in records() {
            store.put(&key, &ring.encrypt(plain).unwrap()).unwrap();
        }
        (dir, store, ring)
    }

    fn activate_v2(ring: &KeyRing) {
        ring.add_kek(v(2), &[9u8; 32]).unwrap();
        ring.set_active(v(2)).unwrap();
    }

    fn env_at(store: &Store, key: &[u8]) -> EncryptedEnvValue {
        store.get(key).unwrap()
    }

    fn assert_all_decrypt(store: &Store, ring: &KeyRing) {
        for (key, plain) in records() {
            assert_eq!(ring.decrypt(&env_at(store, &key)).unwrap(), plain);
        }
    }

    #[test]
    fn sweep_moves_every_sealed_record_to_the_active_kek_and_is_idempotent() {
        let (_dir, store, ring) = sealed_under_v1();
        activate_v2(&ring);

        assert_eq!(rewrap_auth_secrets(&store, &ring).unwrap(), (5, 5));
        assert_eq!(rewrap_auth_secrets(&store, &ring).unwrap(), (0, 5));

        // The point of a rotation: the old KEK can now be dropped.
        ring.remove_kek(v(1)).unwrap();
        assert_all_decrypt(&store, &ring);
    }

    #[test]
    fn interrupted_sweep_leaves_every_record_readable_and_resumes() {
        let (_dir, store, ring) = sealed_under_v1();
        activate_v2(&ring);
        let root_key = helion_persistence::root_token_enc_key();
        let saved = store.get_raw(&root_key).unwrap();
        store.put_raw(&root_key, &[0xff, 0xff, 0xff]).unwrap();

        let err = rewrap_auth_secrets(&store, &ring).unwrap_err().to_string();
        assert!(err.contains("root_token:enc"), "{err}");
        // Records before the failure are on v2, the one after it is still on
        // v1, and every one of them still opens.
        let [ca, seed, jwt, _, audit] = records();
        for ((key, plain), version) in [(ca, 2), (seed, 2), (jwt, 2), (audit, 1)] {
            let env = env_at(&store, &key);
            assert_eq!(env.kek_version, version);
            assert_eq!(ring.decrypt(&env).unwrap(), plain);
        }

        store.put_raw(&root_key, &saved).unwrap();
        assert_eq!(rewrap_auth_secrets(&store, &ring).unwrap(), (2, 5));
        ring.remove_kek(v(1)).unwrap();
        assert_all_decrypt(&store, &ring);
    }

    #[test]
    fn sweep_fails_on_a_record_under_an_unloaded_kek() {
        let (_dir, store, ring) = sealed_under_v1();
        activate_v2(&ring);
        let jwt_key = helion_persistence::jwt_secret_enc_key();
        let other = KeyRing::new(v(3), &[11u8; 32]).unwrap();
        store
            .put(&jwt_key, &other.encrypt(b"jwt-secret").unwrap())
            .unwrap();

        let err = rewrap_auth_secrets(&store, &ring).unwrap_err().to_string();
        assert!(err.contains("jwt_secret:enc"), "{err}");
        assert_eq!(env_at(&store, &jwt_key).kek_version, 3);
    }
}
