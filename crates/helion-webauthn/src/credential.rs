//! Credential types, encoding helpers, and the per-credential invariants
//! (user-handle derivation, sign-count replay detection) shared across
//! the store implementations and the session layer.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::error::{Error, Result};

/// The cryptographic core of a registered authenticator credential.
/// Only the fields the store contract and tests actually exercise are
/// modelled here; transport/attestation/clone-warning fields belong to
/// whichever ceremony crate Phase 4 picks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credential {
    pub id: Vec<u8>,
    pub public_key: Vec<u8>,
    pub sign_count: u32,
}

/// A registered FIDO2 credential together with its operator context.
/// Mirrors Go's `CredentialRecord` in `internal/webauthn/webauthn.go`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialRecord {
    pub credential: Credential,
    /// Opaque user handle derived from the operator subject (see
    /// [`user_handle_for`]). Not the subject itself — the spec requires
    /// user handles to be opaque (§5.4.3).
    pub user_handle: Vec<u8>,
    /// The operator's TLS CN, kept separately for display / audit use.
    pub operator_cn: String,
    pub label: String,
    pub bound_cert_cn: String,
    #[serde(with = "time::serde::rfc3339")]
    pub registered_at: OffsetDateTime,
    pub registered_by: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
}

impl CredentialRecord {
    /// Raw credential ID bytes.
    pub fn id(&self) -> &[u8] {
        &self.credential.id
    }

    /// Base64url-encoded credential ID (no padding), used as the store key
    /// and as the wire representation. Named `id_b64` rather than the Go
    /// original's `IDHex` — the Go name was always a misnomer (it encodes
    /// with base64url, never hex; even the Go test file's own comment
    /// acknowledged this).
    pub fn id_b64(&self) -> String {
        encode_credential_id(&self.credential.id)
    }
}

/// Encodes a raw credential ID to base64url without padding — the
/// canonical key form used throughout the store.
pub fn encode_credential_id(id: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(id)
}

/// Decodes a base64url credential ID, tolerating both padded and
/// unpadded input (mirrors Go's `base64.RawURLEncoding.DecodeString`
/// plus a fallback to the padded variant).
pub fn decode_credential_id(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s))
        .map_err(|e| Error::InvalidRecord(format!("bad credential ID encoding: {e}")))
}

/// Derives a stable, opaque user handle from an operator subject string.
/// SHA-256 of a domain-separated prefix + subject — deterministic and
/// collision-resistant without exposing the subject on the wire.
pub fn user_handle_for(subject: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"helion-webauthn-user-handle-v1:");
    h.update(subject.as_bytes());
    h.finalize().to_vec()
}

/// Sorts `recs` in-place newest-first by `registered_at`.
pub fn sort_by_registered(recs: &mut [CredentialRecord]) {
    recs.sort_by_key(|r| std::cmp::Reverse(r.registered_at));
}

/// Returns `Ok(())` if `observed` is a valid successor to `stored`.
/// Allows both staying at zero (authenticators that never advance their
/// counter) and strict advancement otherwise.
pub fn verify_not_replay(stored: u32, observed: u32) -> Result<()> {
    if stored == 0 && observed == 0 {
        return Ok(());
    }
    if observed > stored {
        return Ok(());
    }
    Err(Error::Replay { stored, observed })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_helpers() {
        let rec = CredentialRecord {
            credential: Credential {
                id: vec![0x01, 0x02, 0x03],
                public_key: vec![],
                sign_count: 0,
            },
            user_handle: vec![],
            operator_cn: String::new(),
            label: String::new(),
            bound_cert_cn: String::new(),
            registered_at: OffsetDateTime::UNIX_EPOCH,
            registered_by: String::new(),
            last_used_at: None,
        };
        assert_eq!(rec.id(), &[0x01, 0x02, 0x03]);
        assert_eq!(rec.id_b64(), "AQID");
    }

    #[test]
    fn encode_decode_round_trip() {
        let raw = vec![0xde, 0xad, 0xbe, 0xef];
        let encoded = encode_credential_id(&raw);
        let decoded = decode_credential_id(&encoded).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn decode_accepts_padded() {
        // Padded base64url should also decode successfully.
        let raw = vec![0xde, 0xad, 0xbe, 0xef];
        let padded = base64::engine::general_purpose::URL_SAFE.encode(&raw);
        let decoded = decode_credential_id(&padded).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn user_handle_for_is_deterministic_and_unique_per_subject() {
        let a1 = user_handle_for("alice");
        let a2 = user_handle_for("alice");
        let b = user_handle_for("bob");
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert_eq!(a1.len(), 32); // SHA-256
    }

    #[test]
    fn sort_by_registered_orders_newest_first() {
        let now = OffsetDateTime::now_utc();
        let make = |secs: i64| CredentialRecord {
            credential: Credential {
                id: vec![],
                public_key: vec![],
                sign_count: 0,
            },
            user_handle: vec![],
            operator_cn: String::new(),
            label: String::new(),
            bound_cert_cn: String::new(),
            registered_at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs),
            registered_by: String::new(),
            last_used_at: None,
        };
        let mut recs = vec![make(1), make(3), make(2)];
        sort_by_registered(&mut recs);
        assert_eq!(
            recs[0].registered_at,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(3)
        );
        assert_eq!(
            recs[2].registered_at,
            OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(1)
        );
        let _ = now; // suppress unused warning
    }

    #[test]
    fn verify_not_replay_advances() {
        assert!(verify_not_replay(5, 7).is_ok());
    }

    #[test]
    fn verify_not_replay_allows_zero_stay() {
        assert!(verify_not_replay(0, 0).is_ok());
    }

    #[test]
    fn verify_not_replay_rejects_non_advancing() {
        assert!(matches!(
            verify_not_replay(10, 9),
            Err(Error::Replay {
                stored: 10,
                observed: 9
            })
        ));
        assert!(matches!(
            verify_not_replay(5, 5),
            Err(Error::Replay {
                stored: 5,
                observed: 5
            })
        ));
    }
}
