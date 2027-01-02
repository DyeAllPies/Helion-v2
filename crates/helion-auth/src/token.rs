//! JWT creation, validation, and revocation (replaces `internal/auth`'s
//! `TokenManager`).
//!
//! Token claims and lifetimes:
//! - Short-lived (caller-supplied TTL, default [`TOKEN_EXPIRY`]) to limit
//!   exposure window.
//! - JTI stored in the persistence layer for revocation checking;
//!   revocation deletes that record.
//! - No refresh tokens — re-authenticate after expiry.
//!
//! Validation checks, in order: signature (fast), expiry, then a
//! persistence lookup for the JTI (not revoked).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use helion_persistence::Store;
use helion_secretstore::KeyRing;
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use rand::RngCore;
use uuid::Uuid;

use crate::claims::{Claims, TokenClaims};
use crate::error::{Error, Result};
use crate::sealed::{get_sealed_secret, put_sealed_secret};

/// Default token lifetime.
pub const TOKEN_EXPIRY: Duration = Duration::from_secs(15 * 60);
/// Root token expiry (10 years) — rotated on every coordinator start
/// instead of relying on this ceiling.
pub const ROOT_TOKEN_EXPIRY: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

pub struct TokenManager {
    secret: Vec<u8>,
    store: Arc<Store>,
    ring: Option<Arc<KeyRing>>,
}

impl TokenManager {
    /// Creates a `TokenManager` backed by `store`. If no signing secret is
    /// found, a fresh random one is generated and persisted for future
    /// starts. `ring` may be `None` — see this module's at-rest-encryption
    /// note; when `Some`, it's the same keyring the coordinator uses for
    /// job-secret envelopes, and the JWT secret is wrapped/unwrapped
    /// under it transparently.
    pub fn new(store: Arc<Store>, ring: Option<Arc<KeyRing>>) -> Result<Self> {
        let plain_key = helion_persistence::jwt_secret_key();
        let enc_key = helion_persistence::jwt_secret_enc_key();

        let (secret, needs_persist) =
            match get_sealed_secret(&store, ring.as_deref(), &plain_key, &enc_key) {
                Ok(sealed) => (sealed.plaintext, sealed.needs_migration),
                Err(Error::SecretLocked) => {
                    // Fail closed: there IS a secret, we just can't open
                    // it. Generating a new one would silently invalidate
                    // every existing token rather than surface the real
                    // config problem.
                    return Err(Error::SecretLocked);
                }
                Err(_) => {
                    // Treat any other error (including "not found") as
                    // "doesn't exist yet" and generate a fresh secret.
                    let mut secret = vec![0u8; 32];
                    rand::thread_rng().fill_bytes(&mut secret);
                    (secret, true)
                }
            };

        if needs_persist {
            put_sealed_secret(&store, ring.as_deref(), &plain_key, &enc_key, &secret)?;
        }

        Ok(Self {
            secret,
            store,
            ring,
        })
    }

    /// Mints a token with no `required_cn` binding (unbound — works
    /// anywhere that validates the signature).
    pub fn generate_token(&self, subject: &str, role: &str, ttl: Duration) -> Result<String> {
        self.generate_token_with_claims(TokenClaims::new(subject, role, ttl))
    }

    /// Mints a token bound to `required_cn`: the auth middleware must
    /// cross-check it against the caller's verified operator cert CN on
    /// every request.
    pub fn generate_token_with_cn(
        &self,
        subject: &str,
        role: &str,
        required_cn: &str,
        ttl: Duration,
    ) -> Result<String> {
        self.generate_token_with_claims(
            TokenClaims::new(subject, role, ttl).with_required_cn(required_cn),
        )
    }

    /// The full-control mint path; the other `generate_*` methods delegate
    /// here.
    pub fn generate_token_with_claims(&self, c: TokenClaims) -> Result<String> {
        let now = now_unix();
        let jti = Uuid::new_v4().to_string();

        let claims = Claims {
            sub: c.subject.clone(),
            exp: now + c.ttl.as_secs() as i64,
            iat: now,
            jti: jti.clone(),
            role: c.role,
            required_cn: c.required_cn,
            auth_method: c.auth_method,
        };

        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(&self.secret),
        )?;

        let jti_key = helion_persistence::token_key(&jti);
        self.store
            .put_raw_with_ttl(&jti_key, c.subject.as_bytes(), c.ttl)?;

        Ok(token)
    }

    /// Validates a JWT's signature, expiry, and revocation status, and
    /// returns its claims.
    pub fn validate_token(&self, token: &str) -> Result<Claims> {
        let mut validation = Validation::new(jsonwebtoken::Algorithm::HS256);
        validation.validate_exp = true;
        let data = decode::<Claims>(token, &DecodingKey::from_secret(&self.secret), &validation)?;

        if data.claims.exp <= now_unix() {
            return Err(Error::TokenExpired);
        }

        let jti_key = helion_persistence::token_key(&data.claims.jti);
        self.store
            .get_raw(&jti_key)
            .map_err(|_| Error::TokenRevoked)?;

        Ok(data.claims)
    }

    /// Revokes a token by deleting its JTI record. After this call,
    /// [`TokenManager::validate_token`] rejects the token immediately.
    pub fn revoke_token(&self, jti: &str) -> Result<()> {
        let jti_key = helion_persistence::token_key(jti);
        Ok(self.store.delete(&jti_key)?)
    }

    /// Revokes the existing root token (if any) and issues a new one.
    /// Called on every coordinator start so a token leaked from a prior
    /// run is invalidated automatically. Returns the new token string.
    pub fn rotate_root_token(&self) -> Result<String> {
        let plain_key = helion_persistence::root_token_key();
        let enc_key = helion_persistence::root_token_enc_key();

        match get_sealed_secret(&self.store, self.ring.as_deref(), &plain_key, &enc_key) {
            Ok(sealed) if !sealed.plaintext.is_empty() => {
                // Revoke using validated parsing, not an unverified parse:
                // if signature validation fails (e.g. the secret was
                // regenerated), the old token is already invalid under
                // the new secret — skip revocation entirely rather than
                // trust unvalidated data.
                if let Ok(existing) = std::str::from_utf8(&sealed.plaintext) {
                    if let Ok(claims) = self.validate_token(existing) {
                        let _ = self.revoke_token(&claims.jti);
                    }
                }
                let _ = self.store.delete(&plain_key);
                let _ = self.store.delete(&enc_key);
            }
            Err(Error::SecretLocked) => {
                // A root token exists but we can't open it to revoke its
                // JTI. Fail closed rather than silently minting a second
                // live root token alongside one we can no longer track.
                return Err(Error::SecretLocked);
            }
            _ => {}
        }

        let token = self.generate_token("root", "admin", ROOT_TOKEN_EXPIRY)?;
        put_sealed_secret(
            &self.store,
            self.ring.as_deref(),
            &plain_key,
            &enc_key,
            token.as_bytes(),
        )?;
        Ok(token)
    }

    /// Retrieves the current root token.
    pub fn get_root_token(&self) -> Result<String> {
        let plain_key = helion_persistence::root_token_key();
        let enc_key = helion_persistence::root_token_enc_key();

        let sealed = get_sealed_secret(&self.store, self.ring.as_deref(), &plain_key, &enc_key)?;
        if sealed.needs_migration {
            put_sealed_secret(
                &self.store,
                self.ring.as_deref(),
                &plain_key,
                &enc_key,
                &sealed.plaintext,
            )?;
        }
        String::from_utf8(sealed.plaintext).map_err(|e| Error::Other(e.to_string()))
    }

    /// Validates `token` and returns its JTI. Use whenever the token comes
    /// from an external (untrusted) source or a strongly authoritative
    /// JTI is needed — this never trusts an unverified parse.
    pub fn extract_jti_from_validated_token(&self, token: &str) -> Result<String> {
        let claims = self.validate_token(token)?;
        if claims.jti.is_empty() {
            return Err(Error::MissingJti);
        }
        Ok(claims.jti)
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    fn manager() -> (tempfile::TempDir, TokenManager) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        let tm = TokenManager::new(store, None).expect("new token manager");
        (dir, tm)
    }

    #[test]
    fn generate_token_returns_non_empty_string() {
        let (_dir, tm) = manager();
        let tok = tm.generate_token("user-1", "admin", TOKEN_EXPIRY).unwrap();
        assert!(!tok.is_empty());
    }

    #[test]
    fn consecutive_tokens_have_unique_jtis() {
        let (_dir, tm) = manager();
        let tok1 = tm.generate_token("u", "admin", TOKEN_EXPIRY).unwrap();
        let tok2 = tm.generate_token("u", "admin", TOKEN_EXPIRY).unwrap();
        let jti1 = tm.extract_jti_from_validated_token(&tok1).unwrap();
        let jti2 = tm.extract_jti_from_validated_token(&tok2).unwrap();
        assert_ne!(jti1, jti2);
    }

    #[test]
    fn secret_persists_across_token_managers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        let tm1 = TokenManager::new(Arc::clone(&store), None).unwrap();
        let tok = tm1
            .generate_token("subject", "admin", TOKEN_EXPIRY)
            .unwrap();

        let tm2 = TokenManager::new(store, None).unwrap();
        assert!(tm2.validate_token(&tok).is_ok());
    }

    #[test]
    fn validate_token_returns_claims() {
        let (_dir, tm) = manager();
        let tok = tm.generate_token("alice", "admin", TOKEN_EXPIRY).unwrap();
        let claims = tm.validate_token(&tok).unwrap();
        assert_eq!(claims.sub, "alice");
        assert_eq!(claims.role, "admin");
    }

    #[test]
    fn expired_token_is_rejected() {
        let (_dir, tm) = manager();
        let tok = tm.generate_token("user", "node", Duration::ZERO).unwrap();
        sleep(Duration::from_millis(1100));
        assert!(tm.validate_token(&tok).is_err());
    }

    #[test]
    fn tampered_signature_is_rejected() {
        let (_dir, tm) = manager();
        let tok = tm.generate_token("user", "admin", TOKEN_EXPIRY).unwrap();
        let parts: Vec<&str> = tok.split('.').collect();
        assert_eq!(parts.len(), 3);
        let tampered = format!("{}.{}.invalidsignatureXXXXXXXXXXXX", parts[0], parts[1]);
        assert!(tm.validate_token(&tampered).is_err());
    }

    #[test]
    fn garbage_string_is_rejected() {
        let (_dir, tm) = manager();
        assert!(tm.validate_token("not.a.jwt").is_err());
    }

    #[test]
    fn revoked_jti_is_rejected() {
        let (_dir, tm) = manager();
        let tok = tm.generate_token("user", "admin", TOKEN_EXPIRY).unwrap();
        let jti = tm.extract_jti_from_validated_token(&tok).unwrap();
        tm.revoke_token(&jti).unwrap();
        assert!(tm.validate_token(&tok).is_err());
    }

    #[test]
    fn required_cn_and_auth_method_round_trip() {
        let (_dir, tm) = manager();
        let tok = tm
            .generate_token_with_cn("alice", "admin", "alice-ops", TOKEN_EXPIRY)
            .unwrap();
        let claims = tm.validate_token(&tok).unwrap();
        assert_eq!(claims.required_cn, "alice-ops");

        let tok2 = tm
            .generate_token_with_claims(
                TokenClaims::new("alice", "admin", TOKEN_EXPIRY).with_auth_method("webauthn"),
            )
            .unwrap();
        let claims2 = tm.validate_token(&tok2).unwrap();
        assert_eq!(claims2.auth_method, "webauthn");
    }

    #[test]
    fn rotate_root_token_always_generates_a_new_token() {
        let (_dir, tm) = manager();
        let tok1 = tm.rotate_root_token().unwrap();
        let tok2 = tm.rotate_root_token().unwrap();
        assert_ne!(tok1, tok2);
    }

    #[test]
    fn rotate_root_token_revokes_the_old_one() {
        let (_dir, tm) = manager();
        let tok1 = tm.rotate_root_token().unwrap();
        let _ = tm.rotate_root_token().unwrap();
        assert!(tm.validate_token(&tok1).is_err());
    }

    #[test]
    fn rotate_root_token_persists_to_store() {
        let (_dir, tm) = manager();
        let tok = tm.rotate_root_token().unwrap();
        assert_eq!(tm.get_root_token().unwrap(), tok);
    }

    #[test]
    fn sealed_secret_round_trips_through_keyring() {
        use helion_secretstore::KeyRing;
        use std::num::NonZeroU32;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        let ring = Arc::new(KeyRing::new(NonZeroU32::new(1).unwrap(), &[7u8; 32]).unwrap());

        let tm1 = TokenManager::new(Arc::clone(&store), Some(Arc::clone(&ring))).unwrap();
        let tok = tm1.generate_token("alice", "admin", TOKEN_EXPIRY).unwrap();

        // A fresh manager against the same store + ring must read the
        // sealed secret back and validate tokens minted by the first.
        let tm2 = TokenManager::new(store, Some(ring)).unwrap();
        assert!(tm2.validate_token(&tok).is_ok());
    }

    #[test]
    fn sealed_secret_without_keyring_fails_closed() {
        use helion_secretstore::KeyRing;
        use std::num::NonZeroU32;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(Store::open(dir.path().join("db")).expect("open"));
        let ring = Arc::new(KeyRing::new(NonZeroU32::new(1).unwrap(), &[7u8; 32]).unwrap());

        let _tm1 = TokenManager::new(Arc::clone(&store), Some(ring)).unwrap();

        // A second manager against the same store but with no keyring
        // configured must fail closed rather than mint a fresh secret.
        match TokenManager::new(store, None) {
            Err(Error::SecretLocked) => {}
            other => panic!("expected SecretLocked, got {}", other.is_ok()),
        }
    }

    #[test]
    fn root_token_claims_are_root_admin() {
        let (_dir, tm) = manager();
        let tok = tm.rotate_root_token().unwrap();
        let claims = tm.validate_token(&tok).unwrap();
        assert_eq!(claims.sub, "root");
        assert_eq!(claims.role, "admin");
    }

    #[test]
    fn a_token_of_another_manager_is_refused() {
        let (_dir, tm) = manager();
        let (_other_dir, other) = manager();
        let tok = other.generate_token("user", "admin", TOKEN_EXPIRY).unwrap();
        assert!(other.validate_token(&tok).is_ok());
        assert!(tm.validate_token(&tok).is_err());
    }

    #[test]
    fn malformed_tokens_are_refused() {
        let (_dir, tm) = manager();
        for tok in ["", "header.payload", "one.two.three.four", "nodots"] {
            assert!(tm.validate_token(tok).is_err(), "accepted {tok:?}");
        }
    }
}
