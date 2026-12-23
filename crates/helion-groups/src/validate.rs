//! Name/principal-ID validation. Mirrors `internal/groups/groups.go`'s
//! `ValidateName`/`ValidatePrincipalID`.

#[derive(Debug, Clone, thiserror::Error)]
pub enum ValidationError {
    #[error("groups: invalid group name: {0}")]
    InvalidName(String),
    #[error("groups: invalid principal id: {0}")]
    InvalidPrincipal(String),
}

/// A group name is 1-64 chars of `[a-zA-Z0-9._-]`, not starting with `.`
/// (defence in depth against key-layout confusion, even though the key
/// itself is a plain string join with no path semantics here).
pub fn validate_name(name: &str) -> Result<(), ValidationError> {
    if name.is_empty() {
        return Err(ValidationError::InvalidName("empty".into()));
    }
    if name.len() > 64 {
        return Err(ValidationError::InvalidName("over 64 chars".into()));
    }
    if !name
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    {
        return Err(ValidationError::InvalidName(format!(
            "{name:?} contains a disallowed char"
        )));
    }
    if name.starts_with('.') {
        return Err(ValidationError::InvalidName(
            "must not start with '.'".into(),
        ));
    }
    Ok(())
}

/// A principal ID is the literal `"anonymous"` or a `<kind>:<subject>` pair
/// with a non-empty subject and `kind != "group"` (nested groups aren't
/// supported — see the crate doc comment).
pub fn validate_principal_id(id: &str) -> Result<(), ValidationError> {
    if id.is_empty() {
        return Err(ValidationError::InvalidPrincipal("empty".into()));
    }
    if id == "anonymous" {
        return Ok(());
    }
    let Some(colon) = id.find(':') else {
        return Err(ValidationError::InvalidPrincipal(format!(
            "{id:?} missing kind prefix (expected 'kind:subject')"
        )));
    };
    if colon == id.len() - 1 {
        return Err(ValidationError::InvalidPrincipal(format!(
            "{id:?} has empty subject"
        )));
    }
    if &id[..colon] == "group" {
        return Err(ValidationError::InvalidPrincipal(format!(
            "{id:?} nested groups are not supported"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_well_formed_names() {
        assert!(validate_name("ml-team").is_ok());
        assert!(validate_name("Ops_1.5").is_ok());
    }

    #[test]
    fn rejects_empty_too_long_bad_char_and_leading_dot() {
        assert!(validate_name("").is_err());
        assert!(validate_name(&"a".repeat(65)).is_err());
        assert!(validate_name("bad/name").is_err());
        assert!(validate_name(".hidden").is_err());
    }

    #[test]
    fn accepts_anonymous_and_prefixed_principals() {
        assert!(validate_principal_id("anonymous").is_ok());
        assert!(validate_principal_id("user:bob").is_ok());
        assert!(validate_principal_id("operator:alice@ops").is_ok());
    }

    #[test]
    fn rejects_empty_no_prefix_empty_subject_and_group_prefix() {
        assert!(validate_principal_id("").is_err());
        assert!(validate_principal_id("bob").is_err());
        assert!(validate_principal_id("user:").is_err());
        assert!(validate_principal_id("group:ml-team").is_err());
    }
}
