//! The 1024 level fails closed when the 768 default is already installed.
//!
//! Its own test binary: the process default is global, so no other test may
//! install a provider first.

use helion_pqcrypto::ca::ensure_crypto_provider;
use helion_pqcrypto::paramset::{PqcDsa, PqcKem, PqcParams};

#[test]
fn install_1024_is_refused_when_the_768_default_is_installed_first() {
    ensure_crypto_provider();
    let err = PqcParams {
        kem: PqcKem::MlKem1024,
        dsa: PqcDsa::MlDsa65,
    }
    .install_default()
    .unwrap_err()
    .to_string();
    assert!(err.contains("already installed"), "{err}");
    assert!(err.contains("X25519MLKEM768"), "{err}");
}
