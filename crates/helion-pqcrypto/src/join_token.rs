//! The join token a new node presents on its first `Register` (#218).
//!
//! The token is read from the environment only (never a command-line flag, which
//! would sit in `ps` output), is never printed, and is compared in constant time.

use std::fmt;

use crate::error::{Error, Result};

/// Shortest accepted token, in bytes.
pub const MIN_LEN: usize = 32;

/// gRPC request metadata key that carries the token.
pub const METADATA_KEY: &str = "helion-join-token";

const ENV: &str = "HELION_NODE_JOIN_TOKEN";

/// A join token. `Debug` redacts it and there is no `Display`.
#[derive(Clone)]
pub struct JoinToken(String);

impl fmt::Debug for JoinToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JoinToken(<redacted>)")
    }
}

fn rule_error() -> Error {
    Error::InvalidInput(format!(
        "{ENV} must be at least {MIN_LEN} visible ASCII characters with no spaces inside"
    ))
}

/// Parses a raw token. Surrounding ASCII whitespace is trimmed; an empty result
/// is `Ok(None)` (unset, which never means "no token needed"). Every byte must be
/// visible ASCII and the length at least [`MIN_LEN`]. The error never carries the
/// value or its length.
pub fn parse(raw: &str) -> Result<Option<JoinToken>> {
    let trimmed = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b)) || trimmed.len() < MIN_LEN {
        return Err(rule_error());
    }
    Ok(Some(JoinToken(trimmed.to_string())))
}

/// Reads `HELION_NODE_JOIN_TOKEN` and parses it.
pub fn from_env() -> Result<Option<JoinToken>> {
    match std::env::var(ENV) {
        Ok(raw) => parse(&raw),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(Error::InvalidInput(format!("{ENV} is not valid Unicode")))
        }
    }
}

impl JoinToken {
    /// Constant-time comparison with a presented value: both sides are hashed
    /// to equal-length digests first, so neither the content nor the length leaks.
    pub fn matches(&self, presented: &str) -> bool {
        let a = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, self.0.as_bytes());
        let b = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, presented.as_bytes());
        aws_lc_rs::constant_time::verify_slices_are_equal(a.as_ref(), b.as_ref()).is_ok()
    }

    /// Only for the request header, never log.
    pub fn expose_for_header(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn short_token_is_refused() {
        assert!(parse(&"a".repeat(31)).is_err());
        assert!(parse(&"a".repeat(32)).unwrap().is_some());
    }

    #[test]
    fn non_visible_ascii_is_refused() {
        let half = "a".repeat(MIN_LEN / 2);
        assert!(parse(&format!("{half}é{half}")).is_err());
        assert!(parse(&format!("{half} {half}")).is_err());
    }

    #[test]
    fn empty_is_unset() {
        assert!(parse("").unwrap().is_none());
        assert!(parse("  ").unwrap().is_none());
    }

    #[test]
    fn debug_redacts() {
        let token = parse(TOKEN).unwrap().unwrap();
        assert!(!format!("{token:?}").contains(TOKEN));
    }

    #[test]
    fn one_byte_difference_does_not_match() {
        let token = parse(TOKEN).unwrap().unwrap();
        assert!(token.matches(TOKEN));
        assert!(!token.matches("0123456789abcdef0123456789abcdee"));
    }
}
