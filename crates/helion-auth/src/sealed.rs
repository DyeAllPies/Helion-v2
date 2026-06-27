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
