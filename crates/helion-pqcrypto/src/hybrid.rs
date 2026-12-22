//! ML-KEM-768 (Kyber, NIST FIPS 203) out-of-band key encapsulation.
//!
//! The Go original's `ApplyHybridKEM` was TLS-provider configuration. On this
//! build the process-default provider is rustls's `aws_lc_rs` provider with an
//! explicit group list offering `X25519MLKEM768` first (installed by
//! `ca::ensure_crypto_provider`), because the ring provider has no ML-KEM
//! group and aws-lc-rs's default list puts the hybrid last. The negotiated
//! group is asserted by `crates/helion-pqcrypto/tests/tls_kx_group.rs`.
//!
//! What *is* ported is the out-of-band ML-KEM encapsulate/decapsulate
//! pair, used the same way the Go code's `GenerateKEMKeyPair`/`Encapsulate`/
//! `Decapsulate` are: independent of the TLS handshake, for any future
//! out-of-band PQC key agreement need. The level (768 or 1024) follows
//! [`PqcKem`](crate::paramset::PqcKem); the TLS key-exchange group is chosen
//! separately (see `paramset::PqcParams::tls_provider`).

use ml_kem::kem::{Decapsulate, Encapsulate, Kem};
use ml_kem::{
    Ciphertext, DecapsulationKey1024, DecapsulationKey768, EncapsulationKey1024,
    EncapsulationKey768, MlKem1024, MlKem768, SharedKey,
};

use crate::error::{Error, Result};
use crate::paramset::PqcKem;

pub enum KemPublicKey {
    K768(EncapsulationKey768),
    K1024(EncapsulationKey1024),
}

pub enum KemPrivateKey {
    K768(DecapsulationKey768),
    K1024(DecapsulationKey1024),
}

/// An ML-KEM ciphertext at either level.
pub enum KemCiphertext {
    K768(Ciphertext<MlKem768>),
    K1024(Ciphertext<MlKem1024>),
}

/// Generates a fresh ML-KEM-768 key pair.
pub fn generate_keypair() -> (KemPublicKey, KemPrivateKey) {
    generate_keypair_for(PqcKem::MlKem768)
}

/// Generates a fresh key pair at the given ML-KEM level.
pub fn generate_keypair_for(kem: PqcKem) -> (KemPublicKey, KemPrivateKey) {
    match kem {
        PqcKem::MlKem768 => {
            let (dk, ek) = MlKem768::generate_keypair();
            (KemPublicKey::K768(ek), KemPrivateKey::K768(dk))
        }
        PqcKem::MlKem1024 => {
            let (dk, ek) = MlKem1024::generate_keypair();
            (KemPublicKey::K1024(ek), KemPrivateKey::K1024(dk))
        }
    }
}

impl KemPublicKey {
    /// Encapsulates against this public key, returning the ciphertext to
    /// send to the peer and the shared secret to derive keys from.
    pub fn encapsulate(&self) -> (KemCiphertext, SharedKey) {
        match self {
            KemPublicKey::K768(ek) => {
                let (ct, ss) = ek.encapsulate();
                (KemCiphertext::K768(ct), ss)
            }
            KemPublicKey::K1024(ek) => {
                let (ct, ss) = ek.encapsulate();
                (KemCiphertext::K1024(ct), ss)
            }
        }
    }
}

impl KemPrivateKey {
    /// Decapsulates a ciphertext from the peer, recovering the shared secret.
    /// A ciphertext of the other level is `Error::InvalidInput`.
    pub fn decapsulate(&self, ciphertext: &KemCiphertext) -> Result<SharedKey> {
        match (self, ciphertext) {
            (KemPrivateKey::K768(dk), KemCiphertext::K768(ct)) => Ok(dk.decapsulate(ct)),
            (KemPrivateKey::K1024(dk), KemCiphertext::K1024(ct)) => Ok(dk.decapsulate(ct)),
            _ => Err(Error::InvalidInput("ML-KEM level mismatch".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encapsulate_decapsulate_agree() {
        let (pub_key, priv_key) = generate_keypair();
        let (ct, shared_send) = pub_key.encapsulate();
        let shared_recv = priv_key.decapsulate(&ct).unwrap();
        assert_eq!(shared_send, shared_recv);
    }

    #[test]
    fn different_keypairs_produce_different_shared_secrets() {
        let (pub_a, _priv_a) = generate_keypair();
        let (_pub_b, priv_b) = generate_keypair();
        let (ct, shared_a) = pub_a.encapsulate();
        let shared_b = priv_b.decapsulate(&ct).unwrap();
        assert_ne!(shared_a, shared_b);
    }
}
