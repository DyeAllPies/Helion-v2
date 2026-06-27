//! ML-DSA-65 (Dilithium-3, NIST FIPS 204) certificate signing.
//!
//! Mirrors the Go package's out-of-band approach (`IssueNodeCertWithMLDSA`/
//! `VerifyNodeCertMLDSA`): rather than embedding the PQC signature in an X.509
//! extension (a path the Go code defines but never actually wires up), the
//! signature is computed over the finished cert's DER and kept in an
//! in-memory map keyed by serial number. The coordinator verifies it
//! out-of-band at Register-RPC time.

use std::collections::HashMap;
use std::sync::RwLock;

use ml_dsa::{Generate, KeyExport, Keypair, MlDsa65, Signer, SigningKey, Verifier, VerifyingKey};

use crate::error::{Error, Result};

/// An ML-DSA-65 public key, distributed to nodes so they can verify the
/// coordinator's out-of-band signatures.
#[derive(Clone)]
pub struct MlDsaPublicKey(VerifyingKey<MlDsa65>);

impl MlDsaPublicKey {
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.to_bytes().to_vec()
    }

    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<()> {
        let sig = ml_dsa::Signature::<MlDsa65>::decode(
            &signature
                .try_into()
                .map_err(|_| Error::MlDsaVerify)?,
        )
        .ok_or(Error::MlDsaVerify)?;
        self.0.verify(message, &sig).map_err(|_| Error::MlDsaVerify)
    }
}

/// An ML-DSA-65 keypair plus the out-of-band signature map, owned by the CA.
pub struct MlDsaKeyPair {
    signing_key: SigningKey<MlDsa65>,
    /// Pre-computed signatures, keyed by certificate serial number — the
    /// same "two-pass" workaround the Go `CA.mldsaSigs` map uses, since the
    /// signature can only be computed after the cert DER exists.
    sigs: RwLock<HashMap<u64, Vec<u8>>>,
}

impl MlDsaKeyPair {
    pub fn generate() -> Self {
        MlDsaKeyPair {
            signing_key: SigningKey::<MlDsa65>::generate(),
            sigs: RwLock::new(HashMap::new()),
        }
    }

    pub fn public_key(&self) -> MlDsaPublicKey {
        MlDsaPublicKey(self.signing_key.verifying_key().clone())
    }

    /// Signs `cert_der` and stores the signature under `serial`, called right
    /// after a node cert is issued.
    pub fn store_signature(&self, serial: u64, cert_der: &[u8]) {
        let sig = self.signing_key.sign(cert_der);
        self.sigs
            .write()
            .expect("mldsa sigs lock")
            .insert(serial, sig.encode().to_vec());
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
