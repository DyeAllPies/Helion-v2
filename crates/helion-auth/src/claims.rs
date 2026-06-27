use std::time::Duration;

use serde::{Deserialize, Serialize};

/// JWT claims for Helion tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: i64,
    pub iat: i64,
    pub jti: String,
    /// `"admin"`, `"user"`, `"node"`, or `"job"`.
    pub role: String,

    /// Binds the token to a specific operator cert CN (per-operator
    /// accountability). Empty = unbound. When non-empty, the caller's
    /// middleware MUST verify the request arrived with a verified client
    /// cert whose CN matches this value — a mismatch or a cert-less
    /// request must be treated as if signature validation had failed.
    ///
    /// Integrity: the JWT signature protects every claim, so a holder of
    /// a token cannot tamper with the binding to point at their own CN
    /// without invalidating the signature.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub required_cn: String,

    /// How the token was minted. `"webauthn"` after a successful FIDO2
    /// assertion; empty (treated as `"bearer"`) for the legacy mint path.
    /// Signature-protected; a holder cannot upgrade their own token from
    /// "bearer" to "webauthn".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_method: String,
}

/// The caller-settable fields on a minted token.
pub struct TokenClaims {
    pub subject: String,
    pub role: String,
    pub required_cn: String,
    pub auth_method: String,
    pub ttl: Duration,
}

impl TokenClaims {
    pub fn new(subject: impl Into<String>, role: impl Into<String>, ttl: Duration) -> Self {
        Self {
            subject: subject.into(),
            role: role.into(),
            required_cn: String::new(),
            auth_method: String::new(),
            ttl,
        }
    }

    pub fn with_required_cn(mut self, cn: impl Into<String>) -> Self {
        self.required_cn = cn.into();
        self
    }

    pub fn with_auth_method(mut self, method: impl Into<String>) -> Self {
        self.auth_method = method.into();
        self
    }
}
