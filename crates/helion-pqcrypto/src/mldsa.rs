//! ML-DSA (NIST FIPS 204) certificate signing at level 65 (default) or 87.
//!
//! Mirrors the Go package's out-of-band approach (`IssueNodeCertWithMLDSA`/
//! `VerifyNodeCertMLDSA`): rather than embedding the PQC signature in an X.509
//! extension (a path the Go code defines but never actually wires up), the
//! signature is computed over the finished cert's DER and kept in an
//! in-memory map keyed by serial number. The coordinator verifies it
//! out-of-band at Register-RPC time.

use std::collections::HashMap;
use std::sync::RwLock;

use aws_lc_rs::signature::{
    KeyPair, PqdsaKeyPair, PqdsaSigningAlgorithm, PqdsaVerificationAlgorithm, UnparsedPublicKey,
    ML_DSA_65, ML_DSA_65_SIGNING, ML_DSA_87, ML_DSA_87_SIGNING,
};
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::paramset::PqcDsa;

/// Length in bytes of an ML-DSA key seed (FIPS 204 `xi`), at either level.
pub const SEED_LEN: usize = 32;

fn signing_alg(dsa: PqcDsa) -> &'static PqdsaSigningAlgorithm {
    match dsa {
        PqcDsa::MlDsa65 => &ML_DSA_65_SIGNING,
        PqcDsa::MlDsa87 => &ML_DSA_87_SIGNING,
    }
}

fn verify_alg(dsa: PqcDsa) -> &'static PqdsaVerificationAlgorithm {
    match dsa {
        PqcDsa::MlDsa65 => &ML_DSA_65,
        PqcDsa::MlDsa87 => &ML_DSA_87,
    }
}

/// An ML-DSA public key (level 65 or 87), distributed to nodes so they can
/// verify the coordinator's out-of-band signatures.
#[derive(Clone)]
pub struct MlDsaPublicKey {
    dsa: PqcDsa,
    bytes: Vec<u8>,
}

impl MlDsaPublicKey {
    pub fn dsa(&self) -> PqcDsa {
        self.dsa
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    /// Builds a public key from its raw FIPS 204 encoding at the given level.
    pub fn from_bytes(dsa: PqcDsa, bytes: &[u8]) -> Result<Self> {
        let want = signing_alg(dsa).public_key_len();
        if bytes.len() != want {
            return Err(Error::InvalidInput(format!(
                "ML-DSA public key must be {want} bytes, got {}",
                bytes.len()
            )));
        }
        Ok(MlDsaPublicKey {
            dsa,
            bytes: bytes.to_vec(),
        })
    }

    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<()> {
        if signature.len() != signing_alg(self.dsa).signature_len() {
            return Err(Error::MlDsaVerify);
        }
        UnparsedPublicKey::new(verify_alg(self.dsa), &self.bytes)
            .verify(message, signature)
            .map_err(|_| Error::MlDsaVerify)
    }
}

/// An ML-DSA keypair plus the out-of-band signature map, owned by the CA.
/// The key is held as its 32-byte seed.
pub struct MlDsaKeyPair {
    dsa: PqcDsa,
    key: PqdsaKeyPair,
    seed: Zeroizing<[u8; SEED_LEN]>,
    /// Pre-computed signatures, keyed by certificate serial number — the
    /// same "two-pass" workaround the Go `CA.mldsaSigs` map uses, since the
    /// signature can only be computed after the cert DER exists.
    sigs: RwLock<HashMap<u64, Vec<u8>>>,
}

impl MlDsaKeyPair {
    pub fn generate() -> Result<Self> {
        Self::generate_for(PqcDsa::MlDsa65)
    }

    /// Generates a keypair at the given ML-DSA level.
    pub fn generate_for(dsa: PqcDsa) -> Result<Self> {
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        aws_lc_rs::rand::fill(&mut seed[..])
            .map_err(|_| Error::MlDsa("random seed generation failed".into()))?;
        Self::from_seed(dsa, &seed[..])
    }

    /// Rebuilds a keypair from its 32-byte seed.
    pub fn from_seed(dsa: PqcDsa, seed: &[u8]) -> Result<Self> {
        if seed.len() != SEED_LEN {
            return Err(Error::InvalidInput(format!(
                "ML-DSA seed must be {SEED_LEN} bytes, got {}",
                seed.len()
            )));
        }
        let key = PqdsaKeyPair::from_seed(signing_alg(dsa), seed)
            .map_err(|e| Error::MlDsa(format!("seed rejected: {e}")))?;
        let mut held = Zeroizing::new([0u8; SEED_LEN]);
        held.copy_from_slice(seed);
        Ok(MlDsaKeyPair {
            dsa,
            key,
            seed: held,
            sigs: RwLock::new(HashMap::new()),
        })
    }

    /// The 32-byte seed the key is held as.
    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.seed
    }

    pub fn dsa(&self) -> PqcDsa {
        self.dsa
    }

    pub fn public_key(&self) -> MlDsaPublicKey {
        MlDsaPublicKey {
            dsa: self.dsa,
            bytes: self.key.public_key().as_ref().to_vec(),
        }
    }

    /// Signs `cert_der` and stores the signature under `serial`, called right
    /// after a node cert is issued.
    pub fn store_signature(&self, serial: u64, cert_der: &[u8]) -> Result<()> {
        let mut sig = vec![0u8; signing_alg(self.dsa).signature_len()];
        let n = self
            .key
            .sign(cert_der, &mut sig)
            .map_err(|_| Error::MlDsa("signing failed".into()))?;
        sig.truncate(n);
        self.sigs
            .write()
            .expect("mldsa sigs lock")
            .insert(serial, sig);
        Ok(())
    }

    /// Signs `message` (empty context) and returns the signature; stores nothing.
    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        let mut sig = vec![0u8; signing_alg(self.dsa).signature_len()];
        let n = self
            .key
            .sign(message, &mut sig)
            .map_err(|_| Error::MlDsa("signing failed".into()))?;
        sig.truncate(n);
        Ok(sig)
    }

    /// Verifies the stored signature for a node cert presented as DER bytes,
    /// keyed by the serial it was issued under. Returns
    /// [`Error::MlDsaSignatureMissing`] if no signature was recorded for `serial`.
    pub fn verify_stored(&self, serial: u64, cert_der: &[u8]) -> Result<()> {
        let sigs = self.sigs.read().expect("mldsa sigs lock");
        let sig = sigs
            .get(&serial)
            .ok_or_else(|| Error::MlDsaSignatureMissing(serial.to_string()))?;
        self.public_key().verify(cert_der, sig)
    }
}
