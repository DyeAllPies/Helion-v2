//! Envelope-encryption layer for secrets at rest (replaces `internal/secretstore`).
//!
//! See [`keyring`] for the encryption design and security properties.

mod error;
mod keyring;
mod parse;
mod policy;
mod policy_record;

pub use error::{Error, Result};
pub use keyring::{EncryptedEnvValue, KekVersion, KeyRing, KEK_SIZE};
pub use parse::parse_kek;
pub use policy::{
    check as check_policy, match_key, validate_key_pattern, PolicyAction, PolicyError, PolicyRule,
    PolicyStore,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    fn kek(byte: u8) -> Vec<u8> {
        vec![byte; KEK_SIZE]
    }

    #[test]
    fn round_trip() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let env = ring.encrypt(b"super secret").unwrap();
        let pt = ring.decrypt(&env).unwrap();
        assert_eq!(pt, b"super secret");
    }

    #[test]
    fn zero_length_plaintext_round_trips() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let env = ring.encrypt(b"").unwrap();
        assert_eq!(ring.decrypt(&env).unwrap(), b"");
    }

    #[test]
    fn tampered_ciphertext_fails_closed() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let mut env = ring.encrypt(b"super secret").unwrap();
        env.ciphertext[0] ^= 0xFF;
        assert!(matches!(ring.decrypt(&env), Err(Error::EnvelopeCorrupt)));
    }

    #[test]
    fn wrong_kek_fails_closed() {
        let ring_a = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let ring_b = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(2)).unwrap();
        let env = ring_a.encrypt(b"super secret").unwrap();
        assert!(matches!(ring_b.decrypt(&env), Err(Error::EnvelopeCorrupt)));
    }

    #[test]
    fn unknown_kek_version_fails_closed() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let mut env = ring.encrypt(b"super secret").unwrap();
        env.kek_version = 99;
        assert!(matches!(
            ring.decrypt(&env),
            Err(Error::KekVersionUnknown(99))
        ));
    }

    #[test]
    fn rotation_then_rewrap() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let env_v1 = ring.encrypt(b"super secret").unwrap();

        let v2 = NonZeroU32::new(2).unwrap();
        ring.add_kek(v2, &kek(2)).unwrap();
        ring.set_active(v2).unwrap();

        // Old envelope still decrypts under the retired (but still loaded) KEK.
        assert_eq!(ring.decrypt(&env_v1).unwrap(), b"super secret");

        let rewrapped = ring.rewrap(&env_v1).unwrap();
        assert_eq!(rewrapped.kek_version, 2);
        assert_eq!(ring.decrypt(&rewrapped).unwrap(), b"super secret");

        // Once the old version is removed, the un-rewrapped envelope is
        // permanently undecryptable — this is the documented contract, not
        // a bug.
        ring.remove_kek(NonZeroU32::new(1).unwrap()).unwrap();
        assert!(matches!(
            ring.decrypt(&env_v1),
            Err(Error::KekVersionUnknown(1))
        ));
    }

    #[test]
    fn cannot_remove_active_version() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        assert!(ring.remove_kek(NonZeroU32::new(1).unwrap()).is_err());
    }

    #[test]
    fn rejects_wrong_length_or_all_zero_kek() {
        assert!(KeyRing::new(NonZeroU32::new(1).unwrap(), &[1u8; 16]).is_err());
        assert!(KeyRing::new(NonZeroU32::new(1).unwrap(), &[0u8; KEK_SIZE]).is_err());
    }

    #[test]
    fn parse_kek_hex_and_base64() {
        let raw = kek(7);
        let hex_str = hex::encode(&raw);
        assert_eq!(parse_kek(&hex_str).unwrap(), raw);

        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        assert_eq!(parse_kek(&b64).unwrap(), raw);
    }

    #[test]
    fn parse_kek_rejects_garbage() {
        assert!(parse_kek("").is_err());
        assert!(parse_kek("not-a-valid-key").is_err());
    }

    #[test]
    fn aad_binds_the_value_and_survives_a_rewrap() {
        let ring = KeyRing::new(NonZeroU32::new(1).unwrap(), &kek(1)).unwrap();
        let env = ring.encrypt_with_aad(b"super secret", b"record-a").unwrap();
        assert_eq!(
            ring.decrypt_with_aad(&env, b"record-a").unwrap(),
            b"super secret"
        );
        assert!(matches!(
            ring.decrypt_with_aad(&env, b"record-b"),
            Err(Error::EnvelopeCorrupt)
        ));

        let v2 = NonZeroU32::new(2).unwrap();
        ring.add_kek(v2, &kek(2)).unwrap();
        ring.set_active(v2).unwrap();
        let rewrapped = ring.rewrap_with_aad(&env, b"record-a").unwrap();
        assert_eq!(rewrapped.kek_version, 2);
        assert_eq!(
            ring.decrypt_with_aad(&rewrapped, b"record-a").unwrap(),
            b"super secret"
        );
        assert!(matches!(
            ring.decrypt_with_aad(&rewrapped, b"record-b"),
            Err(Error::EnvelopeCorrupt)
        ));
    }
}
