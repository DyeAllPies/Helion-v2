//! The IETF hybrid TLS key-exchange group `SecP384r1MLKEM1024` (P-384 ECDH
//! plus ML-KEM-1024, code point 0x11ED) as a rustls [`SupportedKxGroup`].
//!
//! rustls 0.23.45 ships only the pure ML-KEM-1024 group at the 1024 level, so
//! this module composes rustls's own aws-lc-rs P-384 and ML-KEM-1024 groups
//! the way rustls's private `Hybrid` does for SecP256r1MLKEM768, with the
//! classical element first. Client share: P-384 uncompressed point (97 bytes)
//! then ML-KEM-1024 encapsulation key (1568) = 1665 bytes. Server share:
//! P-384 point (97) then ML-KEM-1024 ciphertext (1568) = 1665 bytes. Shared
//! secret: ECDH secret (48) then ML-KEM secret (32) = 80 bytes.
//!
//! This group completes a mutual-TLS handshake between two Helion ends in
//! memory (tests/tls_kx_group_1024.rs); a second implementation and a live
//! coordinator and node are still owed (#205). The wire layout (ECDH share
//! first; 97 + 1568 byte client share; 97 + 1568 byte server share; ECDH
//! secret then ML-KEM secret; code point 0x11ED) was read from Go 1.27.5
//! crypto/tls (key_schedule.go:185-262, common.go:157) and
//! draft-ietf-tls-ecdhe-mlkem.
//!
//! Error handling: a client or server share that is not exactly 1665 bytes,
//! a bad P-384 point, a bad ML-KEM encapsulation key and a ciphertext of the
//! wrong length all return `PeerMisbehaved(InvalidKeyShare)` (an
//! illegal_parameter alert); nothing panics and no partial secret is
//! returned, since the secret is built only after both halves succeed. A
//! ciphertext of the right length but corrupted does not error: ML-KEM
//! decapsulation uses implicit rejection (FIPS 203), so the two sides hold
//! different secrets and the handshake fails at the Finished check.

use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{NamedGroup, ProtocolVersion};

/// TLS code point of `SecP384r1MLKEM1024`.
pub const SECP384R1MLKEM1024_CODE: u16 = 0x11ED;

/// Length of an uncompressed P-384 point.
const P384_POINT_LEN: usize = 97;
/// Length of the ML-KEM-1024 encapsulation key and of its ciphertext.
const MLKEM1024_SHARE_LEN: usize = 1568;
const INVALID_KEY_SHARE: rustls::Error =
    rustls::Error::PeerMisbehaved(rustls::PeerMisbehaved::InvalidKeyShare);

/// The group's name. Computed at run time so a later rustls that names the
/// code point keeps matching what the wire parse yields.
pub fn named_group() -> NamedGroup {
    NamedGroup::from(SECP384R1MLKEM1024_CODE)
}

/// Operator-readable label of a group name: `SecP384r1MLKEM1024` for this
/// group, the `Debug` form for any other.
pub fn group_label(name: NamedGroup) -> String {
    if name == named_group() {
        "SecP384r1MLKEM1024".to_string()
    } else {
        format!("{name:?}")
    }
}

/// The `SecP384r1MLKEM1024` hybrid group.
pub static SECP384R1MLKEM1024: &dyn SupportedKxGroup = &Secp384r1MlKem1024;

/// The aws-lc-rs provider with `SecP384r1MLKEM1024` offered first, then
/// X25519, P-256 and P-384 (the same classical tail as
/// [`crate::ca::hybrid_provider`]). It does not list X25519MLKEM768 or the
/// pure ML-KEM-1024 group.
pub fn hybrid_provider_1024() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![
            SECP384R1MLKEM1024,
            kx_group::X25519,
            kx_group::SECP256R1,
            kx_group::SECP384R1,
        ],
        ..default_provider()
    }
}

#[derive(Debug)]
struct Secp384r1MlKem1024;

impl SupportedKxGroup for Secp384r1MlKem1024 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let classical = kx_group::SECP384R1.start()?;
        let post_quantum = kx_group::MLKEM1024.start()?;
        let combined_pub_key = [classical.pub_key(), post_quantum.pub_key()].concat();
        Ok(Box::new(ActiveHybrid {
            classical,
            post_quantum,
            combined_pub_key,
        }))
    }

    fn start_and_complete(
        &self,
        client_share: &[u8],
    ) -> Result<CompletedKeyExchange, rustls::Error> {
        if client_share.len() != P384_POINT_LEN + MLKEM1024_SHARE_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (c, p) = client_share.split_at(P384_POINT_LEN);
        let cl = kx_group::SECP384R1.start_and_complete(c)?;
        let pq = kx_group::MLKEM1024.start_and_complete(p)?;
        Ok(CompletedKeyExchange {
            group: named_group(),
            pub_key: [cl.pub_key, pq.pub_key].concat(),
            secret: SharedSecret::from(
                [cl.secret.secret_bytes(), pq.secret.secret_bytes()].concat(),
            ),
        })
    }

    fn name(&self) -> NamedGroup {
        named_group()
    }

    fn fips(&self) -> bool {
        // The classical element comes first, so it controls approval (the
        // rule rustls's own Hybrid applies when post_quantum_first is false).
        kx_group::SECP384R1.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveHybrid {
    classical: Box<dyn ActiveKeyExchange>,
    post_quantum: Box<dyn ActiveKeyExchange>,
    combined_pub_key: Vec<u8>,
}

impl ActiveKeyExchange for ActiveHybrid {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, rustls::Error> {
        if peer_pub_key.len() != P384_POINT_LEN + MLKEM1024_SHARE_LEN {
            return Err(INVALID_KEY_SHARE);
        }
        let (point, ciphertext) = peer_pub_key.split_at(P384_POINT_LEN);
        let cl = self.classical.complete(point)?;
        let pq = self.post_quantum.complete(ciphertext)?;
        Ok(SharedSecret::from(
            [cl.secret_bytes(), pq.secret_bytes()].concat(),
        ))
    }

    /// Allow the classical computation to be offered and selected separately,
    /// as rustls does for its own hybrids.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::secp384r1, self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, rustls::Error> {
        self.classical.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.combined_pub_key
    }

    fn group(&self) -> NamedGroup {
        named_group()
    }
}
