//! ML-KEM-768 (Kyber, NIST FIPS 203) out-of-band key encapsulation.
//!
//! The Go original's `hybrid.go` mostly toggled `tls.Config.CurvePreferences`
//! to prefer the IETF `X25519MLKEM768` hybrid group — that's TLS-provider
//! configuration, not something this crate's manual handshake code can
//! replicate. rustls 0.23's `aws_lc_rs` provider already negotiates
//! `X25519MLKEM768` by default via its `prefer-post-quantum` feature, so the
//! equivalent of `ApplyHybridKEM`/`DefaultHybridConfig` is a provider choice,
//! not code here.
//!
//! What *is* ported is the out-of-band ML-KEM-768 encapsulate/decapsulate
//! pair, used the same way the Go code's `GenerateKEMKeyPair`/`Encapsulate`/
//! `Decapsulate` are: independent of the TLS handshake, for any future
//! out-of-band PQC key agreement need.

use ml_kem::kem::{Decapsulate, Encapsulate, Kem};
use ml_kem::{Ciphertext, DecapsulationKey768, EncapsulationKey768, MlKem768, SharedKey};

pub struct KemPublicKey(EncapsulationKey768);

pub struct KemPrivateKey(DecapsulationKey768);

/// Generates a fresh ML-KEM-768 key pair.
pub fn generate_keypair() -> (KemPublicKey, KemPrivateKey) {
    let (dk, ek) = MlKem768::generate_keypair();
    (KemPublicKey(ek), KemPrivateKey(dk))
}

impl KemPublicKey {
    /// Encapsulates against this public key, returning the ciphertext to
    /// send to the peer and the shared secret to derive keys from.
    pub fn encapsulate(&self) -> (Ciphertext<MlKem768>, SharedKey) {
        self.0.encapsulate()
    }
}

impl KemPrivateKey {
    /// Decapsulates a ciphertext from the peer, recovering the shared secret.
    pub fn decapsulate(&self, ciphertext: &Ciphertext<MlKem768>) -> SharedKey {
        self.0.decapsulate(ciphertext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encapsulate_decapsulate_agree() {
        let (pub_key, priv_key) = generate_keypair();
        let (ct, shared_send) = pub_key.encapsulate();
        let shared_recv = priv_key.decapsulate(&ct);
        assert_eq!(shared_send, shared_recv);
    }

    #[test]
    fn different_keypairs_produce_different_shared_secrets() {
        let (pub_a, _priv_a) = generate_keypair();
        let (_pub_b, priv_b) = generate_keypair();
        let (ct, shared_a) = pub_a.encapsulate();
        let shared_b = priv_b.decapsulate(&ct);
        assert_ne!(shared_a, shared_b);
    }
}
