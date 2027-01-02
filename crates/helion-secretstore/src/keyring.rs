//! Per-value envelope encryption (replaces `internal/secretstore`).
//!
//! ```text
//! plaintext  --AES-256-GCM(DEK, nonce_v)-->  ciphertext
//! DEK        --AES-256-GCM(KEK, nonce_d)-->  wrapped_DEK
//! ```
//!
//! The KEK is a 32-byte secret the coordinator reads from its environment at
//! boot; the DEK is a fresh 32-byte value generated per encrypt. Both use
//! AES-256-GCM with random 12-byte nonces. An envelope carries a
//! [`KekVersion`] so a rotation can keep decrypting old envelopes with a
//! retired KEK while encrypting new ones under the active KEK — see
//! [`KeyRing::rewrap`].
//!
//! Reads without the right KEK are impossible by design: there is no
//! "legacy plaintext fallback" inside this crate (callers needing that
//! migration path implement it themselves, see `helion-auth`'s sealed
//! secret helpers).

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::RwLock;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use prost::Message;

use crate::error::{Error, Result};

/// Byte length of a Key Encryption Key. AES-256 requires 32 bytes.
pub const KEK_SIZE: usize = 32;
/// Byte length of a Data Encryption Key. Same as [`KEK_SIZE`].
const DEK_SIZE: usize = 32;
/// Byte length of an AES-GCM nonce.
const NONCE_SIZE: usize = 12;

/// Which KEK version wrapped an envelope's DEK. Versions are never zero —
/// using `NonZeroU32` instead of a runtime "must be non-zero" check (the
/// Go original's approach) makes the invariant a type-level guarantee.
pub type KekVersion = NonZeroU32;

/// The on-disk form of a single secret value.
#[derive(Clone, PartialEq, Message)]
pub struct EncryptedEnvValue {
    /// AES-256-GCM(DEK, nonce) over the value bytes, GCM tag appended.
    #[prost(bytes = "vec", tag = "1")]
    pub ciphertext: Vec<u8>,
    /// The 12-byte random nonce used for the value encryption.
    #[prost(bytes = "vec", tag = "2")]
    pub nonce: Vec<u8>,
    /// AES-256-GCM(KEK, wrapped_dek_nonce) over the plaintext DEK bytes.
    #[prost(bytes = "vec", tag = "3")]
    pub wrapped_dek: Vec<u8>,
    /// The 12-byte random nonce used for the DEK wrapping.
    #[prost(bytes = "vec", tag = "4")]
    pub wrapped_dek_nonce: Vec<u8>,
    /// Which KEK version wrapped the DEK.
    #[prost(uint32, tag = "5")]
    pub kek_version: u32,
}

/// Holds one or more KEK versions, one of which is active for new encrypts.
/// Safe for concurrent use via an internal `RwLock`.
pub struct KeyRing {
    inner: RwLock<Inner>,
}

struct Inner {
    keks: BTreeMap<KekVersion, Vec<u8>>,
    active: KekVersion,
}

impl KeyRing {
    /// Constructs a `KeyRing` with a single active KEK.
    pub fn new(active: KekVersion, kek: &[u8]) -> Result<Self> {
        validate_kek(kek)?;
        let mut keks = BTreeMap::new();
        keks.insert(active, kek.to_vec());
        Ok(Self {
            inner: RwLock::new(Inner { keks, active }),
        })
    }

    /// Registers an additional KEK version. Rejects a version that's already
    /// registered (replacing live key bytes would make envelopes sealed
    /// under the old bytes undecryptable). Does not change the active
    /// version — call [`KeyRing::set_active`] for that.
    pub fn add_kek(&self, version: KekVersion, kek: &[u8]) -> Result<()> {
        validate_kek(kek)?;
        let mut inner = self.inner.write().expect("keyring lock poisoned");
        if inner.keks.contains_key(&version) {
            return Err(Error::InvalidKek(format!(
                "version {version} already registered"
            )));
        }
        inner.keks.insert(version, kek.to_vec());
        Ok(())
    }

    /// Selects which registered KEK version is used for new [`KeyRing::encrypt`]
    /// calls. Refuses a version that wasn't added via [`KeyRing::add_kek`].
    pub fn set_active(&self, version: KekVersion) -> Result<()> {
        let mut inner = self.inner.write().expect("keyring lock poisoned");
        if !inner.keks.contains_key(&version) {
            return Err(Error::InvalidKek(format!(
                "version {version} not in keyring"
            )));
        }
        inner.active = version;
        Ok(())
    }

    /// Drops an older KEK version. Only safe after a rewrap sweep has
    /// migrated every extant envelope off it. Refuses to remove the active
    /// version.
    pub fn remove_kek(&self, version: KekVersion) -> Result<()> {
        let mut inner = self.inner.write().expect("keyring lock poisoned");
        if version == inner.active {
            return Err(Error::InvalidKek(format!(
                "cannot remove active version {version}"
            )));
        }
        match inner.keks.get_mut(&version) {
            Some(kek) => kek.fill(0),
            None => {
                return Err(Error::InvalidKek(format!(
                    "version {version} not in keyring"
                )))
            }
        }
        inner.keks.remove(&version);
        Ok(())
    }

    /// The version currently used for new encrypts.
    pub fn active_version(&self) -> KekVersion {
        self.inner.read().expect("keyring lock poisoned").active
    }

    /// Every registered KEK version, lowest to highest.
    pub fn versions(&self) -> Vec<KekVersion> {
        self.inner
            .read()
            .expect("keyring lock poisoned")
            .keks
            .keys()
            .copied()
            .collect()
    }

    /// Wraps `plaintext` in an envelope under the active KEK.
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<EncryptedEnvValue> {
        self.encrypt_with_aad(plaintext, &[])
    }

    /// [`KeyRing::encrypt`] with the value bound to `aad`, so an envelope
    /// copied to another record does not open there. Only the value layer
    /// carries it; the DEK wrap keeps empty AAD.
    pub fn encrypt_with_aad(&self, plaintext: &[u8], aad: &[u8]) -> Result<EncryptedEnvValue> {
        let (kek, version) = {
            let inner = self.inner.read().expect("keyring lock poisoned");
            let active = inner.active;
            let kek = inner
                .keks
                .get(&active)
                .expect("active version is always registered")
                .clone();
            (kek, active)
        };

        let mut dek = [0u8; DEK_SIZE];
        getrandom(&mut dek)?;

        let (value_nonce, ciphertext) = gcm_seal(&dek, plaintext, aad)?;
        let (dek_nonce, wrapped_dek) = match gcm_seal(&kek, &dek, &[]) {
            Ok(v) => v,
            Err(e) => {
                dek.fill(0);
                return Err(e);
            }
        };
        dek.fill(0);

        Ok(EncryptedEnvValue {
            ciphertext,
            nonce: value_nonce,
            wrapped_dek,
            wrapped_dek_nonce: dek_nonce,
            kek_version: version.get(),
        })
    }

    /// Unwraps an envelope and returns the plaintext. No plaintext bytes are
    /// returned when this errors.
    pub fn decrypt(&self, env: &EncryptedEnvValue) -> Result<Vec<u8>> {
        self.decrypt_with_aad(env, &[])
    }

    /// [`KeyRing::decrypt`] for an envelope sealed with
    /// [`KeyRing::encrypt_with_aad`]; any other `aad` fails authentication.
    pub fn decrypt_with_aad(&self, env: &EncryptedEnvValue, aad: &[u8]) -> Result<Vec<u8>> {
        let version =
            NonZeroU32::new(env.kek_version).ok_or(Error::KekVersionUnknown(env.kek_version))?;
        let kek = {
            let inner = self.inner.read().expect("keyring lock poisoned");
            inner
                .keks
                .get(&version)
                .cloned()
                .ok_or(Error::KekVersionUnknown(env.kek_version))?
        };
        let mut dek = gcm_open(&kek, &env.wrapped_dek_nonce, &env.wrapped_dek, &[])
            .map_err(|_| Error::EnvelopeCorrupt)?;
        let plaintext = gcm_open(&dek, &env.nonce, &env.ciphertext, aad)
            .map_err(|_| Error::EnvelopeCorrupt);
        dek.fill(0);
        plaintext
    }

    /// Decrypts `env` under its recorded version and re-encrypts under the
    /// active KEK. Returns `env` unchanged when it already matches the
    /// active version (used by a rotation sweep).
    pub fn rewrap(&self, env: &EncryptedEnvValue) -> Result<EncryptedEnvValue> {
        self.rewrap_with_aad(env, &[])
    }

    /// [`KeyRing::rewrap`] for an envelope bound to `aad`; the result stays
    /// bound to it.
    pub fn rewrap_with_aad(
        &self,
        env: &EncryptedEnvValue,
        aad: &[u8],
    ) -> Result<EncryptedEnvValue> {
        if NonZeroU32::new(env.kek_version) == Some(self.active_version()) {
            return Ok(env.clone());
        }
        let mut plaintext = self.decrypt_with_aad(env, aad)?;
        let out = self.encrypt_with_aad(&plaintext, aad);
        plaintext.fill(0);
        out
    }
}

fn gcm_seal(key: &[u8], plaintext: &[u8], aad: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let mut nonce_bytes = [0u8; NONCE_SIZE];
    getrandom(&mut nonce_bytes)?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| Error::EnvelopeCorrupt)?;
    Ok((nonce_bytes.to_vec(), ciphertext))
}

fn gcm_open(key: &[u8], nonce: &[u8], ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    if nonce.len() != NONCE_SIZE {
        return Err(Error::EnvelopeCorrupt);
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(nonce);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| Error::EnvelopeCorrupt)
}

fn getrandom(buf: &mut [u8]) -> Result<()> {
    use aes_gcm::aead::rand_core::RngCore;
    aes_gcm::aead::OsRng.fill_bytes(buf);
    Ok(())
}

/// Checks that `kek` is exactly [`KEK_SIZE`] bytes and not all-zero (almost
/// certainly an uninitialised buffer).
fn validate_kek(kek: &[u8]) -> Result<()> {
    if kek.len() != KEK_SIZE {
        return Err(Error::InvalidKek(format!(
            "need {KEK_SIZE} bytes, got {}",
            kek.len()
        )));
    }
    if kek.iter().all(|&b| b == 0) {
        return Err(Error::InvalidKek(
            "all-zero bytes rejected (looks like uninitialised memory)".into(),
        ));
    }
    Ok(())
}
