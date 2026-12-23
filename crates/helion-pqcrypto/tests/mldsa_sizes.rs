//! ML-DSA sizes, round trips and refusals at both levels, through the public API.

use helion_pqcrypto::mldsa::{MlDsaKeyPair, MlDsaPublicKey, SEED_LEN};
use helion_pqcrypto::paramset::PqcDsa;
use helion_pqcrypto::Error;

const LEVELS: [PqcDsa; 2] = [PqcDsa::MlDsa65, PqcDsa::MlDsa87];
const MSG: &[u8] = b"helion node certificate";

fn keypair(level: PqcDsa) -> MlDsaKeyPair {
    MlDsaKeyPair::generate_for(level).expect("generate")
}

#[test]
fn round_trip_both_levels() {
    for level in LEVELS {
        let kp = keypair(level);
        assert_eq!(kp.dsa(), level);
        let sig = kp.sign(MSG).expect("sign");
        assert!(kp.public_key().verify(MSG, &sig).is_ok(), "{level:?}");

        let parsed = MlDsaPublicKey::from_bytes(level, &kp.public_key().to_bytes())
            .unwrap_or_else(|e| panic!("{level:?}: {e}"));
        assert_eq!(parsed.dsa(), level);
        assert!(parsed.verify(MSG, &sig).is_ok(), "{level:?}");
    }
}

#[test]
fn sizes_both_levels() {
    // Literal FIPS 204 sizes, so a level mix-up cannot agree with itself.
    let rows = [(PqcDsa::MlDsa65, 1952, 3309), (PqcDsa::MlDsa87, 2592, 4627)];
    assert_eq!(SEED_LEN, 32);
    for (level, public_len, signature_len) in rows {
        let kp = keypair(level);
        assert_eq!(kp.public_key().to_bytes().len(), public_len, "{level:?}");
        assert_eq!(
            kp.sign(MSG).expect("sign").len(),
            signature_len,
            "{level:?}"
        );
        assert_eq!(kp.seed().len(), 32, "{level:?}");
    }
}

#[test]
fn seed_rebuilds_the_same_key() {
    for level in LEVELS {
        let fixed = MlDsaKeyPair::from_seed(level, &[7u8; 32]).expect("from_seed");
        assert_eq!(fixed.seed(), &[7u8; 32], "{level:?}");

        let kp = keypair(level);
        let rebuilt = MlDsaKeyPair::from_seed(level, kp.seed()).expect("from_seed");
        assert_eq!(
            rebuilt.public_key().to_bytes(),
            kp.public_key().to_bytes(),
            "{level:?}"
        );
        let sig = rebuilt.sign(MSG).expect("sign");
        assert!(kp.public_key().verify(MSG, &sig).is_ok(), "{level:?}");
    }
}

#[test]
fn seeds_of_wrong_length_are_invalid_input() {
    for level in LEVELS {
        for len in [0, 31, 33] {
            // The variant matters: the backend rejects these too, as `MlDsa`.
            assert!(
                matches!(
                    MlDsaKeyPair::from_seed(level, &vec![7u8; len]),
                    Err(Error::InvalidInput(_))
                ),
                "{level:?}, seed of {len} bytes"
            );
        }
    }
}

#[test]
fn tampered_input_is_rejected() {
    for level in LEVELS {
        let kp = keypair(level);
        let public = kp.public_key();
        let sig = kp.sign(MSG).expect("sign");
        assert!(public.verify(MSG, &sig).is_ok(), "{level:?}");

        let mut bad_msg = MSG.to_vec();
        bad_msg[0] ^= 1;
        let mut bad_sig = sig.clone();
        bad_sig[0] ^= 1;
        let short = &sig[..sig.len() - 1];
        let mut long = sig.clone();
        long.push(0);
        let other = keypair(level).public_key();

        let cases = [
            ("flipped message byte", &public, &bad_msg[..], &sig[..]),
            ("flipped signature byte", &public, MSG, &bad_sig[..]),
            ("truncated signature", &public, MSG, short),
            ("extended signature", &public, MSG, &long[..]),
            ("another key", &other, MSG, &sig[..]),
        ];
        for (name, key, message, signature) in cases {
            assert!(
                matches!(key.verify(message, signature), Err(Error::MlDsaVerify)),
                "{level:?}, {name}"
            );
        }
    }
}

#[test]
fn wrong_level_is_rejected() {
    for level in LEVELS {
        let other_level = match level {
            PqcDsa::MlDsa65 => PqcDsa::MlDsa87,
            PqcDsa::MlDsa87 => PqcDsa::MlDsa65,
        };
        let sig = keypair(level).sign(MSG).expect("sign");
        assert!(
            matches!(
                keypair(other_level).public_key().verify(MSG, &sig),
                Err(Error::MlDsaVerify)
            ),
            "{level:?} signature under a {other_level:?} key"
        );
    }
}

#[test]
fn public_keys_of_wrong_length_are_refused() {
    for level in LEVELS {
        let other_level = match level {
            PqcDsa::MlDsa65 => PqcDsa::MlDsa87,
            PqcDsa::MlDsa87 => PqcDsa::MlDsa65,
        };
        let good = keypair(level).public_key().to_bytes();
        assert!(
            MlDsaPublicKey::from_bytes(level, &good).is_ok(),
            "{level:?}"
        );

        let short = &good[..good.len() - 1];
        let mut long = good.clone();
        long.push(0);
        let other = keypair(other_level).public_key().to_bytes();

        let cases = [
            ("one byte short", short),
            ("one byte long", &long[..]),
            ("empty", &[][..]),
            ("the other level's key", &other[..]),
        ];
        for (name, bytes) in cases {
            assert!(
                matches!(
                    MlDsaPublicKey::from_bytes(level, bytes),
                    Err(Error::InvalidInput(_))
                ),
                "{level:?}, {name}"
            );
        }
    }
}
