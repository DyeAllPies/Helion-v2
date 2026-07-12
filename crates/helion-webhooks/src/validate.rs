//! Boundary validation, ported from `internal/webhooks/webhooks.go`'s
//! `ValidateURL`/`ValidateTopics`.

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ValidationError {
    #[error("webhooks: invalid url: {0}")]
    InvalidUrl(String),
    #[error("webhooks: at least one topic is required")]
    NoTopics,
    #[error("webhooks: empty topic")]
    EmptyTopic,
    #[error("webhooks: secret is required")]
    EmptySecret,
}

/// Requires an absolute http or https URL. Rejecting other schemes
/// (`file://`, etc.) at the boundary keeps the delivery dispatcher from
/// being used as an arbitrary-protocol proxy.
pub fn validate_url(raw: &str) -> Result<(), ValidationError> {
    if raw.is_empty() {
        return Err(ValidationError::InvalidUrl("empty".to_string()));
    }
    let parsed = url::Url::parse(raw).map_err(|e| ValidationError::InvalidUrl(e.to_string()))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(ValidationError::InvalidUrl("scheme must be http or https".to_string()));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ValidationError::InvalidUrl("missing host".to_string()));
    }
    Ok(())
}

/// Requires at least one non-empty topic pattern. Patterns follow the same
/// glob rules as `helion_events::EventBus::subscribe` (`"job.*"`, `"*"`, or
/// an exact topic).
pub fn validate_topics(topics: &[String]) -> Result<(), ValidationError> {
    if topics.is_empty() {
        return Err(ValidationError::NoTopics);
    }
    if topics.iter().any(String::is_empty) {
        return Err(ValidationError::EmptyTopic);
    }
    Ok(())
}

pub fn validate_secret(secret: &str) -> Result<(), ValidationError> {
    if secret.is_empty() {
        return Err(ValidationError::EmptySecret);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_https_url() {
        assert!(validate_url("https://example.com/hook").is_ok());
    }

    #[test]
    fn rejects_empty_url() {
        assert_eq!(validate_url(""), Err(ValidationError::InvalidUrl("empty".to_string())));
    }

    #[test]
    fn rejects_non_http_scheme() {
        assert!(validate_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn rejects_no_topics() {
        assert_eq!(validate_topics(&[]), Err(ValidationError::NoTopics));
    }

    #[test]
    fn rejects_empty_topic() {
        assert_eq!(validate_topics(&["".to_string()]), Err(ValidationError::EmptyTopic));
    }

    #[test]
    fn rejects_empty_secret() {
        assert_eq!(validate_secret(""), Err(ValidationError::EmptySecret));
    }
}
