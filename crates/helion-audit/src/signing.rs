//! Hybrid (Ed25519 + ML-DSA) signatures over the audit daily Merkle root.
//!
//! Custody: one dedicated audit signing identity, a 32-byte Ed25519 seed and
//! a 32-byte ML-DSA seed, is sealed as ONE blob under the secretstore KEK and
//! stored in the auth store (where the sealed CA key lives), never in the
//! audit store whose writer is the threat. No plaintext copy is written. With
//! no keyring no key is minted and roots stay unsigned; a sealed record with
//! no keyring fails closed ([`Error::AuditKeyLocked`]).
//!
//! Publication: the public keys are the JSON [`AuditPublicKeys`], stored raw
//! in the auth store (written after the sealed seeds) and exposed by
//! [`AuditSigner::public_keys`]. A verifier is handed the keys as a trust
//! anchor and never reads them from the audit store.
//!
//! Both algorithms sign the same bytes, see [`root_signing_bytes`]; ML-DSA
//! uses its empty context.

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use helion_persistence::{audit_sign_pub_key, audit_sign_seed_enc_key, Store};
use helion_pqcrypto::mldsa::{MlDsaKeyPair, MlDsaPublicKey};
use helion_pqcrypto::paramset::PqcDsa;
use helion_secretstore::{EncryptedEnvValue, KeyRing};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::daily_root::DailyRoot;
use crate::error::{Error, Result};
use crate::merkle::sha256;

/// Domain-separation prefix of the signed bytes.
pub const ROOT_SIGN_DOMAIN: &[u8] = b"helion-audit-daily-root-v1\0";

const SEALED_FORMAT: u8 = 1;
const SEALED_LEN: usize = 67;
const KEY_ID_DOMAIN: &[u8] = b"helion-audit-key-v1\0";

fn compute_key_id(ed_pk: &[u8], level: u16, mldsa_pk: &[u8]) -> String {
    let mut buf = Vec::new();
    buf.extend_from_slice(KEY_ID_DOMAIN);
    buf.extend_from_slice(ed_pk);
    buf.extend_from_slice(&level.to_be_bytes());
    buf.extend_from_slice(mldsa_pk);
    hex::encode(sha256(&buf))
}

fn dsa_from_level(level: u16) -> Option<PqcDsa> {
    match level {
        65 => Some(PqcDsa::MlDsa65),
        87 => Some(PqcDsa::MlDsa87),
        _ => None,
    }
}

/// The published public half of the audit signing identity (hex fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditPublicKeys {
    pub key_id: String,
    pub ed25519: String,
    pub mldsa_level: u16,
    pub mldsa: String,
}

impl AuditPublicKeys {
    pub fn new(ed_pk: &[u8], dsa: PqcDsa, mldsa_pk: &[u8]) -> Self {
        let level = dsa.level();
        AuditPublicKeys {
            key_id: compute_key_id(ed_pk, level, mldsa_pk),
            ed25519: hex::encode(ed_pk),
            mldsa_level: level,
            mldsa: hex::encode(mldsa_pk),
        }
    }
}

/// The hybrid signature carried by a signed [`DailyRoot`] (hex fields).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSignature {
    pub key_id: String,
    pub ed25519: String,
    pub mldsa: String,
}

/// Holds the audit signing keys.
pub struct AuditSigner {
    ed25519: Ed25519KeyPair,
    mldsa: MlDsaKeyPair,
    keys: AuditPublicKeys,
}

impl AuditSigner {
    pub fn generate(dsa: PqcDsa) -> Result<Self> {
        Ok(Self::generate_parts(dsa)?.0)
    }

    fn generate_parts(dsa: PqcDsa) -> Result<(Self, Zeroizing<Vec<u8>>)> {
        let mut ed = Zeroizing::new([0u8; 32]);
        let mut ml = Zeroizing::new([0u8; 32]);
        aws_lc_rs::rand::fill(&mut ed[..])
            .map_err(|_| Error::Signing("random seed generation failed".into()))?;
        aws_lc_rs::rand::fill(&mut ml[..])
            .map_err(|_| Error::Signing("random seed generation failed".into()))?;
        let signer = Self::from_seeds(dsa, &ed[..], &ml[..])?;
        let mut blob = Zeroizing::new(Vec::with_capacity(SEALED_LEN));
        blob.push(SEALED_FORMAT);
        blob.extend_from_slice(&dsa.level().to_be_bytes());
        blob.extend_from_slice(&ed[..]);
        blob.extend_from_slice(&ml[..]);
        Ok((signer, blob))
    }

    pub fn from_seeds(dsa: PqcDsa, ed_seed: &[u8], mldsa_seed: &[u8]) -> Result<Self> {
        if ed_seed.len() != 32 {
            return Err(Error::Signing("Ed25519 seed must be 32 bytes".into()));
        }
        let ed25519 = Ed25519KeyPair::from_seed_unchecked(ed_seed)
            .map_err(|e| Error::Signing(format!("Ed25519 seed rejected: {e}")))?;
        let mldsa = MlDsaKeyPair::from_seed(dsa, mldsa_seed)
            .map_err(|e| Error::Signing(format!("ML-DSA seed rejected: {e}")))?;
        let keys = AuditPublicKeys::new(
            ed25519.public_key().as_ref(),
            dsa,
            &mldsa.public_key().to_bytes(),
        );
        Ok(AuditSigner {
            ed25519,
            mldsa,
            keys,
        })
    }

    pub fn public_keys(&self) -> &AuditPublicKeys {
        &self.keys
    }

    pub fn sign_root(&self, root: &DailyRoot) -> Result<RootSignature> {
        let bytes = root_signing_bytes(root, &self.keys.key_id)?;
        let ed = self.ed25519.sign(&bytes);
        let ml = self.mldsa.sign(&bytes)?;
        Ok(RootSignature {
            key_id: self.keys.key_id.clone(),
            ed25519: hex::encode(ed.as_ref()),
            mldsa: hex::encode(ml),
        })
    }

    /// Loads the sealed signing identity from the auth `store`, or mints and
    /// persists one. `Ok(None)` when there is no keyring and no record.
    pub fn load_or_create(
        store: &Store,
        ring: Option<&KeyRing>,
        dsa: PqcDsa,
    ) -> Result<Option<Self>> {
        match store.get::<EncryptedEnvValue>(&audit_sign_seed_enc_key()) {
            Ok(env) => {
                let ring = ring.ok_or(Error::AuditKeyLocked)?;
                let blob = Zeroizing::new(ring.decrypt(&env)?);
                if blob.len() != SEALED_LEN || blob[0] != SEALED_FORMAT {
                    return Err(Error::AuditKeyInconsistent(
                        "sealed blob has an unexpected format".into(),
                    ));
                }
                let level = u16::from_be_bytes([blob[1], blob[2]]);
                let stored = dsa_from_level(level).ok_or_else(|| {
                    Error::AuditKeyInconsistent(format!("unknown ML-DSA level {level}"))
                })?;
                if stored != dsa {
                    tracing::warn!(
                        stored = level,
                        requested = dsa.level(),
                        "persisted audit key keeps its ML-DSA level until rotated"
                    );
                }
                let signer = Self::from_seeds(stored, &blob[3..35], &blob[35..67])?;
                let json = serde_json::to_vec(&signer.keys)?;
                match store.get_raw(&audit_sign_pub_key()) {
                    Err(helion_persistence::Error::NotFound) => {
                        store.put_raw(&audit_sign_pub_key(), &json)?;
                    }
                    Ok(bytes) => {
                        let published: AuditPublicKeys =
                            serde_json::from_slice(&bytes).map_err(|e| {
                                Error::AuditKeyInconsistent(format!("published keys: {e}"))
                            })?;
                        if published != signer.keys {
                            return Err(Error::AuditKeyInconsistent(
                                "published keys do not match the sealed seeds".into(),
                            ));
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
                Ok(Some(signer))
            }
            Err(helion_persistence::Error::NotFound) => {
                match store.get_raw(&audit_sign_pub_key()) {
                    Ok(_) => {
                        return Err(Error::AuditKeyInconsistent(
                            "public keys are published but the sealed seeds are missing".into(),
                        ))
                    }
                    Err(helion_persistence::Error::NotFound) => {}
                    Err(e) => return Err(e.into()),
                }
                let Some(ring) = ring else {
                    return Ok(None);
                };
                let (signer, blob) = Self::generate_parts(dsa)?;
                let env = ring.encrypt(&blob)?;
                let json = serde_json::to_vec(&signer.keys)?;
                store.put(&audit_sign_seed_enc_key(), &env)?;
                store.put_raw(&audit_sign_pub_key(), &json)?;
                Ok(Some(signer))
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// The exact bytes both signatures cover.
pub fn root_signing_bytes(root: &DailyRoot, key_id: &str) -> Result<Vec<u8>> {
    fn field(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
    }
    let root_raw = hex::decode(&root.root)?;
    let prev_raw = hex::decode(&root.previous_root_hash)?;
    let mut out = Vec::new();
    out.extend_from_slice(ROOT_SIGN_DOMAIN);
    field(&mut out, root.date.as_bytes());
    field(&mut out, &root_raw);
    field(&mut out, &prev_raw);
    field(&mut out, key_id.as_bytes());
    out.extend_from_slice(&(root.chain_index as u64).to_be_bytes());
    out.extend_from_slice(&(root.event_count as u64).to_be_bytes());
    // Appended only for a late root, so an on-time root signs the same bytes as
    // one stored before the mark existed.
    if let Some(at) = root.late_written_at {
        field(&mut out, b"late");
        out.extend_from_slice(&at.to_be_bytes());
    }
    Ok(out)
}

/// Accepts a root only if both the Ed25519 and the ML-DSA signature verify.
pub fn verify_root_signature(root: &DailyRoot, keys: &AuditPublicKeys) -> Result<()> {
    let sig = root
        .signature
        .as_ref()
        .ok_or_else(|| Error::Signing("root is unsigned".into()))?;
    if sig.key_id != keys.key_id {
        return Err(Error::Signing("signature key id does not match".into()));
    }
    let ed_pk = hex::decode(&keys.ed25519)?;
    let ml_pk = hex::decode(&keys.mldsa)?;
    let dsa = dsa_from_level(keys.mldsa_level)
        .ok_or_else(|| Error::Signing(format!("unknown ML-DSA level {}", keys.mldsa_level)))?;
    if compute_key_id(&ed_pk, keys.mldsa_level, &ml_pk) != keys.key_id {
        return Err(Error::Signing(
            "public keys do not match their key id".into(),
        ));
    }
    let bytes = root_signing_bytes(root, &keys.key_id)?;
    let ed_sig = hex::decode(&sig.ed25519)?;
    let ml_sig = hex::decode(&sig.mldsa)?;
    let ed_ok = UnparsedPublicKey::new(&ED25519, &ed_pk)
        .verify(&bytes, &ed_sig)
        .is_ok();
    let ml_ok = MlDsaPublicKey::from_bytes(dsa, &ml_pk)?
        .verify(&bytes, &ml_sig)
        .is_ok();
    match (ed_ok, ml_ok) {
        (true, true) => Ok(()),
        (false, true) => Err(Error::Signing("Ed25519 signature failed".into())),
        (true, false) => Err(Error::Signing("ML-DSA signature failed".into())),
        (false, false) => Err(Error::Signing(
            "Ed25519 and ML-DSA signatures both failed".into(),
        )),
    }
}
