//! Defensive field extraction from event payloads, replacing the
//! `extract*` helpers in `internal/analytics/sink.go`.
//!
//! Go decodes every payload through `encoding/json` into
//! `map[string]any`, so a JSON integer always lands as `float64` and a
//! JSON bool can arrive pre-stringified from an upstream round-trip —
//! the original helpers coerce defensively. Event payloads here are
//! already a typed `serde_json::Value` (no `any`-erasure step), so most
//! of that coercion is unreachable in practice; these helpers still
//! tolerate the same shapes (a whole-number stored as `Number::Float`,
//! e.g.) so a payload built by hand or replayed from Postgres JSONB
//! behaves identically to the Go original.

use serde_json::Value;

/// Pulls a string field, defaulting to `""` when absent, non-string, or
/// `data` isn't an object.
pub fn extract_str(data: &Value, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Pulls an `i32`-range integer field, tolerating a whole-number float.
pub fn extract_i32(data: &Value, key: &str) -> i32 {
    extract_i64(data, key) as i32
}

/// Pulls an `i64` field, tolerating a whole-number float (mirrors Go's
/// `float64`-decoded-JSON-number case).
pub fn extract_i64(data: &Value, key: &str) -> i64 {
    let Some(v) = data.get(key) else { return 0 };
    if let Some(n) = v.as_i64() {
        return n;
    }
    v.as_f64().map(|f| f as i64).unwrap_or(0)
}

/// Pulls a bool field. Tolerates the JSON-round-trip forms Go's
/// extractor guarded against: `"true"`/`"false"` strings and 0/1
/// numbers.
pub fn extract_bool(data: &Value, key: &str) -> bool {
    let Some(v) = data.get(key) else { return false };
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s == "true",
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    }
}

/// Caps `s` at `max` bytes, matching Go's byte-slice `truncate`.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    // Byte-slice like the Go original; both operate on UTF-8 stdout/
    // user-agent strings where a mid-codepoint cut is an accepted
    // truncation artifact, not a correctness bug.
    String::from_utf8_lossy(&s.as_bytes()[..max]).into_owned()
}

/// Returns `raw` if it parses as a valid IP (optionally in `host:port`
/// or `[ipv6]:port` form), empty string otherwise. Prevents Postgres's
/// `::inet` cast from failing the whole batch on a malformed
/// `X-Forwarded-For` value.
pub fn sanitise_ip(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let host = if let Some(stripped) = raw.strip_prefix('[') {
        stripped.split(']').next().unwrap_or(raw)
    } else if let Some((host, _port)) = raw.rsplit_once(':') {
        // Only treat as host:port if there's exactly one colon (bare
        // IPv6 addresses contain many and must be tried whole first).
        if raw.matches(':').count() == 1 {
            host
        } else {
            raw
        }
    } else {
        raw
    };
    if host.parse::<std::net::IpAddr>().is_ok() {
        host.to_string()
    } else if raw.parse::<std::net::IpAddr>().is_ok() {
        raw.to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_bool_all_types() {
        assert!(extract_bool(&json!({"k": true}), "k"));
        assert!(!extract_bool(&json!({"k": false}), "k"));
        assert!(extract_bool(&json!({"k": "true"}), "k"));
        assert!(!extract_bool(&json!({"k": "false"}), "k"));
        assert!(!extract_bool(&json!({"k": "yes"}), "k"));
        assert!(extract_bool(&json!({"k": 1}), "k"));
        assert!(!extract_bool(&json!({"k": 0}), "k"));
        assert!(extract_bool(&json!({"k": 1.0}), "k"));
        assert!(!extract_bool(&json!({"k": 0.0}), "k"));
        assert!(!extract_bool(&json!({"k": [1]}), "k"));
    }

    #[test]
    fn extract_bool_nil_or_missing_is_false() {
        assert!(!extract_bool(&Value::Null, "k"));
        assert!(!extract_bool(&json!({"other": true}), "k"));
    }

    #[test]
    fn extract_i64_all_types() {
        assert_eq!(extract_i64(&json!({"k": 42i64}), "k"), 42);
        assert_eq!(extract_i64(&json!({"k": 7}), "k"), 7);
        assert_eq!(extract_i64(&json!({"k": 13.0}), "k"), 13);
        assert_eq!(extract_i64(&json!({"k": "not-a-number"}), "k"), 0);
        assert_eq!(extract_i64(&json!({"k": null}), "k"), 0);
    }

    #[test]
    fn extract_i64_nil_data_and_missing_key_zero() {
        assert_eq!(extract_i64(&Value::Null, "k"), 0);
        assert_eq!(extract_i64(&json!({"other": 1}), "k"), 0);
    }

    #[test]
    fn extract_str_missing_or_wrong_type_is_empty() {
        assert_eq!(extract_str(&json!({"k": 1}), "k"), "");
        assert_eq!(extract_str(&json!({}), "k"), "");
        assert_eq!(extract_str(&json!({"k": "v"}), "k"), "v");
    }

    #[test]
    fn truncate_caps_at_max_bytes() {
        assert_eq!(truncate("hello", 3), "hel");
        assert_eq!(truncate("hi", 10), "hi");
    }

    #[test]
    fn sanitise_ip_accepts_bare_and_host_port() {
        assert_eq!(sanitise_ip("10.0.0.1"), "10.0.0.1");
        assert_eq!(sanitise_ip("10.0.0.1:8080"), "10.0.0.1");
        assert_eq!(sanitise_ip("::1"), "::1");
        assert_eq!(sanitise_ip("[::1]:8080"), "::1");
        assert_eq!(sanitise_ip("not-an-ip"), "");
        assert_eq!(sanitise_ip(""), "");
    }
}
