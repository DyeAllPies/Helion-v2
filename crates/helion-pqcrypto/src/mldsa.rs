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

use ml_dsa::{
    Generate, KeyExport, Keypair, MlDsa65, MlDsa87, Signer, SigningKey, Verifier, VerifyingKey,
};

use crate::error::{Error, Result};
use crate::paramset::PqcDsa;

/// An ML-DSA public key (level 65 or 87), distributed to nodes so they can
/// verify the coordinator's out-of-band signatures.
#[derive(Clone)]
pub enum MlDsaPublicKey {
    V65(VerifyingKey<MlDsa65>),
    V87(VerifyingKey<MlDsa87>),
}

impl MlDsaPublicKey {
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            MlDsaPublicKey::V65(k) => k.to_bytes().to_vec(),
            MlDsaPublicKey::V87(k) => k.to_bytes().to_vec(),
        }
    }

    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<()> {
        match self {
            MlDsaPublicKey::V65(k) => {
                let sig = ml_dsa::Signature::<MlDsa65>::decode(
                    &signature.try_into().map_err(|_| Error::MlDsaVerify)?,
                )
                .ok_or(Error::MlDsaVerify)?;
                k.verify(message, &sig).map_err(|_| Error::MlDsaVerify)
            }
            MlDsaPublicKey::V87(k) => {
                let sig = ml_dsa::Signature::<MlDsa87>::decode(
                    &signature.try_into().map_err(|_| Error::MlDsaVerify)?,
                )
                .ok_or(Error::MlDsaVerify)?;
                k.verify(message, &sig).map_err(|_| Error::MlDsaVerify)
            }
        }
    }
}

enum DsaSigningKey {
    V65(SigningKey<MlDsa65>),
    V87(SigningKey<MlDsa87>),
}

/// An ML-DSA keypair plus the out-of-band signature map, owned by the CA.
pub struct MlDsaKeyPair {
    signing_key: DsaSigningKey,
    /// Pre-computed signatures, keyed by certificate serial number — the
    /// same "two-pass" workaround the Go `CA.mldsaSigs` map uses, since the
    /// signature can only be computed after the cert DER exists.
    sigs: RwLock<HashMap<u64, Vec<u8>>>,
}

impl MlDsaKeyPair {
    pub fn generate() -> Self {
        Self::generate_for(PqcDsa::MlDsa65)
    }

    /// Generates a keypair at the given ML-DSA level.
    pub fn generate_for(dsa: PqcDsa) -> Self {
        let signing_key = match dsa {
            PqcDsa::MlDsa65 => DsaSigningKey::V65(SigningKey::<MlDsa65>::generate()),
            PqcDsa::MlDsa87 => DsaSigningKey::V87(SigningKey::<MlDsa87>::generate()),
        };
        MlDsaKeyPair {
            signing_key,
            sigs: RwLock::new(HashMap::new()),
        }
    }

    pub fn public_key(&self) -> MlDsaPublicKey {
        match &self.signing_key {
            DsaSigningKey::V65(k) => MlDsaPublicKey::V65(k.verifying_key().clone()),
            DsaSigningKey::V87(k) => MlDsaPublicKey::V87(k.verifying_key().clone()),
        }
    }

    /// Signs `cert_der` and stores the signature under `serial`, called right
    /// after a node cert is issued.
    pub fn store_signature(&self, serial: u64, cert_der: &[u8]) {
        let sig_bytes = match &self.signing_key {
            DsaSigningKey::V65(k) => k.sign(cert_der).encode().to_vec(),
            DsaSigningKey::V87(k) => k.sign(cert_der).encode().to_vec(),
        };
        self.sigs
            .write()
            .expect("mldsa sigs lock")
            .insert(serial, sig_bytes);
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
