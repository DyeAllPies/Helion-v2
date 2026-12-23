//! ML-DSA (NIST FIPS 204) certificate signing at level 65 (default) or 87.
//!
//! The signature a leaf carries is embedded in the certificate itself, as the
//! co-signature extensions of [`crate::cosign`] (`2.5.29.73` / `.74`), so a
//! verifier needs only the certificate and the CA's public key: nothing is
//! stored out of band. This module holds the keys and the raw sign / verify.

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

/// An ML-DSA keypair, owned by the CA. The key is held as its 32-byte seed.
pub struct MlDsaKeyPair {
    dsa: PqcDsa,
    key: PqdsaKeyPair,
    seed: Zeroizing<[u8; SEED_LEN]>,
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

    /// Signs `message` (empty context) and returns the signature.
    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        let mut sig = vec![0u8; signing_alg(self.dsa).signature_len()];
        let n = self
            .key
            .sign(message, &mut sig)
            .map_err(|_| Error::MlDsa("signing failed".into()))?;
        sig.truncate(n);
        Ok(sig)
    }
}
