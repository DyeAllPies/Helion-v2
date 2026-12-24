//! Who may enrol a NEW node id (#218).
//!
//! A join token (`HELION_NODE_JOIN_TOKEN`) admits a new node. Open registration
//! (`HELION_ALLOW_OPEN_REGISTRATION`) is an explicit development setting. With
//! neither set, no new node can register.

use helion_pqcrypto::join_token::{self, JoinToken};

/// Environment variable that turns open registration on.
pub const ALLOW_OPEN_REGISTRATION_ENV: &str = "HELION_ALLOW_OPEN_REGISTRATION";

const TOKEN_ENV: &str = "HELION_NODE_JOIN_TOKEN";

/// The coordinator's rule for admitting a new node id. `Debug` never prints the
/// token (see `JoinToken`'s `Debug`).
#[derive(Clone, Debug)]
pub enum JoinPolicy {
    /// Neither setting is present: no new node is admitted.
    Closed,
    /// Any client that reaches the port may enrol a new node id.
    Open,
    /// A new node must present this token.
    Token(JoinToken),
}

fn parse_open(raw: Option<&str>) -> Result<bool, String> {
    let Some(raw) = raw else {
        return Ok(false);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "off" => Ok(false),
        "1" | "true" | "on" => Ok(true),
        _ => Err(format!(
            "{ALLOW_OPEN_REGISTRATION_ENV} is not a recognised boolean (use 1/true/on or 0/false/off)"
        )),
    }
}

impl JoinPolicy {
    /// Builds the policy from the two raw settings. Both set is an error, and so
    /// is an invalid token or an unrecognised boolean. No error carries a value.
    pub fn from_values(token: Option<&str>, open: Option<&str>) -> Result<JoinPolicy, String> {
        let token = match token {
            Some(raw) => join_token::parse(raw).map_err(|e| e.to_string())?,
            None => None,
        };
        let open = parse_open(open)?;
        match (token, open) {
            (Some(_), true) => Err(format!(
                "{ALLOW_OPEN_REGISTRATION_ENV} and {TOKEN_ENV} are both set: choose one"
            )),
            (Some(t), false) => Ok(JoinPolicy::Token(t)),
            (None, true) => Ok(JoinPolicy::Open),
            (None, false) => Ok(JoinPolicy::Closed),
        }
    }

    /// Whether a request carrying `presented` (the token from the request
    /// metadata, if any) may enrol a new node id.
    pub fn admits(&self, presented: Option<&str>) -> bool {
        match self {
            JoinPolicy::Closed => false,
            JoinPolicy::Open => true,
            JoinPolicy::Token(t) => presented.is_some_and(|p| t.matches(p)),
        }
    }

    /// Reads `HELION_NODE_JOIN_TOKEN` and `HELION_ALLOW_OPEN_REGISTRATION`.
    pub fn from_env() -> Result<JoinPolicy, String> {
        let token = read_env(TOKEN_ENV)?;
        let open = read_env(ALLOW_OPEN_REGISTRATION_ENV)?;
        JoinPolicy::from_values(token.as_deref(), open.as_deref())
    }
}

fn read_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid Unicode")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn both_settings_is_an_error() {
        assert!(JoinPolicy::from_values(Some(TOKEN), Some("1")).is_err());
    }

    #[test]
    fn invalid_token_error_does_not_carry_it() {
        let short = "not-long-enough-secret";
        let err = JoinPolicy::from_values(Some(short), None).unwrap_err();
        assert!(!err.contains(short), "{err}");
    }

    #[test]
    fn closed_admits_nothing() {
        let policy = JoinPolicy::from_values(None, None).unwrap();
        assert!(!policy.admits(None));
        assert!(!policy.admits(Some(TOKEN)));
    }

    #[test]
    fn open_admits() {
        let policy = JoinPolicy::from_values(None, Some("1")).unwrap();
        assert!(policy.admits(None));
    }

    #[test]
    fn token_admits_only_its_token() {
        let policy = JoinPolicy::from_values(Some(TOKEN), None).unwrap();
        assert!(policy.admits(Some(TOKEN)));
        assert!(!policy.admits(Some("fedcba9876543210fedcba9876543210")));
        assert!(!policy.admits(None));
    }
}
