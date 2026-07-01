//! Feature 25 — dynamic-loader env-var denylist + per-node exceptions,
//! ported from `internal/api/env_denylist.go`'s layers 1 and 2 (the
//! dangerous-path/dangerous-library artifact checks, layer 3, aren't part
//! of #108's scope).
//!
//! `envKeyBlocked` refuses env var keys that feed the dynamic loader or a
//! glibc/glib module system — without this check, any caller with submit
//! permission could stage an `LD_PRELOAD` hijack via the job's env map.
//! Per-node exceptions (`HELION_ENV_DENYLIST_EXCEPTIONS`) let an operator
//! allow a specific key on nodes carrying a specific `node_selector`
//! label, e.g. `LD_LIBRARY_PATH` on a CUDA GPU pool; each override is
//! audited so use of the escape hatch is visible.

use std::collections::{HashMap, HashSet};

const ENV_KEY_BLOCKED_PREFIXES: &[&str] = &["LD_", "DYLD_"];

const ENV_KEY_BLOCKED_EXACT: &[&str] =
    &["GCONV_PATH", "GIO_EXTRA_MODULES", "HOSTALIASES", "NLSPATH", "RES_OPTIONS"];

/// Reports whether `key` is a known dynamic-loader or glibc module-loading
/// variable. Matches verbatim (uppercase-only is correct — the Linux
/// loader itself only honours uppercase).
fn env_key_blocked(key: &str) -> Option<String> {
    for prefix in ENV_KEY_BLOCKED_PREFIXES {
        if key.starts_with(prefix) {
            return Some(format!("dynamic-loader injection vector ({prefix}* prefix)"));
        }
    }
    if ENV_KEY_BLOCKED_EXACT.contains(&key) {
        return Some("known module-loading or resolver env var".to_string());
    }
    None
}

/// One parsed rule from `HELION_ENV_DENYLIST_EXCEPTIONS`, binding a single
/// `node_selector` entry to a set of env-var keys that jobs pinning to
/// that selector may set despite the denylist. A job's `node_selector`
/// may carry additional entries beyond the one matched by the rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvDenylistException {
    pub selector_key: String,
    pub selector_value: String,
    pub allowed_keys: HashSet<String>,
}

/// Parses `HELION_ENV_DENYLIST_EXCEPTIONS`.
///
/// Format: `RULE(;RULE)*` where `RULE = <selector_key>=<selector_value>:<env_key>(,<env_key>)*`.
/// Example: `role=gpu:LD_LIBRARY_PATH;pool=build:LD_LIBRARY_PATH,GCONV_PATH`.
///
/// Validated strictly: bad input is an error so the caller can refuse to
/// start rather than run with a half-parsed exception set. Empty input
/// returns an empty `Vec`. Each allowed key must itself be denylisted —
/// otherwise the rule would have no effect, and silently accepting a typo
/// like `LD_PERLOAD` would give the illusion of a working exception.
pub fn parse_env_denylist_exceptions(raw: &str) -> Result<Vec<EnvDenylistException>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for rule in raw.split(';') {
        let rule = rule.trim();
        if rule.is_empty() {
            continue;
        }
        let (selector, env_csv) = rule
            .split_once(':')
            .ok_or_else(|| format!("env denylist exception {rule:?}: expected '<selector>:<env_key>[,env_key]*'"))?;
        let selector = selector.trim();
        let env_csv = env_csv.trim();

        let (sel_key, sel_val) = selector
            .split_once('=')
            .ok_or_else(|| format!("env denylist exception {rule:?}: selector must be '<key>=<value>'"))?;
        let sel_key = sel_key.trim();
        let sel_val = sel_val.trim();
        if sel_key.is_empty() || sel_val.is_empty() {
            return Err(format!("env denylist exception {rule:?}: selector key and value must both be non-empty"));
        }
        if sel_key.contains('\0') || sel_val.contains('\0') {
            return Err(format!("env denylist exception {rule:?}: NUL byte in selector"));
        }

        if env_csv.is_empty() {
            return Err(format!("env denylist exception {rule:?}: at least one env key must follow ':'"));
        }

        let mut allowed = HashSet::new();
        for raw_key in env_csv.split(',') {
            let k = raw_key.trim();
            if k.is_empty() {
                return Err(format!("env denylist exception {rule:?}: empty env key in list"));
            }
            if env_key_blocked(k).is_none() {
                return Err(format!(
                    "env denylist exception {rule:?}: env key {k:?} is not on the denylist — the rule would have no effect"
                ));
            }
            allowed.insert(k.to_string());
        }

        out.push(EnvDenylistException {
            selector_key: sel_key.to_string(),
            selector_value: sel_val.to_string(),
            allowed_keys: allowed,
        });
    }
    Ok(out)
}

/// Reports whether the job's `node_selector` carries an exception rule
/// that allows the given (otherwise-blocked) env key. `key` is expected to
/// already be denylisted; re-checked here as defence-in-depth so an
/// exception can never promote a non-blocked key.
fn env_key_allowed_by_exception(
    key: &str,
    selector: &HashMap<String, String>,
    exceptions: &[EnvDenylistException],
) -> bool {
    if env_key_blocked(key).is_none() {
        return false;
    }
    if exceptions.is_empty() || selector.is_empty() {
        return false;
    }
    exceptions.iter().any(|ex| {
        selector.get(&ex.selector_key).is_some_and(|v| v == &ex.selector_value) && ex.allowed_keys.contains(key)
    })
}

/// Outcome of [`denylist_check`]. `err` non-empty means reject (400 +
/// `EnvDenylistReject` audit event); `overridden_keys` are denylisted keys
/// let through by a per-node exception, each of which the caller audits
/// individually as `EnvDenylistOverride` regardless of overall outcome.
#[derive(Debug, Default)]
pub struct EnvValidationResult {
    pub err: Option<String>,
    pub blocked_key: Option<String>,
    pub overridden_keys: Vec<String>,
}

/// Runs the denylist-only portion of env validation. Shape/count checks
/// (empty key, NUL bytes, entry cap) already ran in `validate_submit_request`;
/// this only applies the denylist plus per-node exception lookup.
///
/// Mirrors `denylistOnly`: walks every key, accumulating overridden keys
/// as it goes, and returns immediately on the first outright rejection
/// (so a rejection's `overridden_keys` only reflects keys seen before it,
/// same non-deterministic-iteration-order caveat as the Go map range).
pub fn denylist_check(
    env: &HashMap<String, String>,
    selector: &HashMap<String, String>,
    exceptions: &[EnvDenylistException],
) -> EnvValidationResult {
    let mut r = EnvValidationResult::default();
    for k in env.keys() {
        let Some(reason) = env_key_blocked(k) else { continue };
        if env_key_allowed_by_exception(k, selector, exceptions) {
            r.overridden_keys.push(k.clone());
            continue;
        }
        r.err = Some(format!("env key {k:?} rejected: {reason}"));
        r.blocked_key = Some(k.clone());
        return r;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn blocks_ld_prefixed_keys() {
        let env = map(&[("LD_PRELOAD", "/tmp/evil.so")]);
        let r = denylist_check(&env, &HashMap::new(), &[]);
        assert_eq!(r.blocked_key.as_deref(), Some("LD_PRELOAD"));
        assert!(r.err.unwrap().contains("dynamic-loader injection vector"));
    }

    #[test]
    fn blocks_dyld_prefixed_keys() {
        let env = map(&[("DYLD_INSERT_LIBRARIES", "/tmp/evil.dylib")]);
        let r = denylist_check(&env, &HashMap::new(), &[]);
        assert_eq!(r.blocked_key.as_deref(), Some("DYLD_INSERT_LIBRARIES"));
    }

    #[test]
    fn blocks_exact_match_keys() {
        for k in ["GCONV_PATH", "GIO_EXTRA_MODULES", "HOSTALIASES", "NLSPATH", "RES_OPTIONS"] {
            let env = map(&[(k, "x")]);
            let r = denylist_check(&env, &HashMap::new(), &[]);
            assert_eq!(r.blocked_key.as_deref(), Some(k), "expected {k} blocked");
        }
    }

    #[test]
    fn allows_harmless_keys() {
        let env = map(&[("PATH", "/usr/bin"), ("MY_APP_CONFIG", "x")]);
        let r = denylist_check(&env, &HashMap::new(), &[]);
        assert!(r.err.is_none());
        assert!(r.overridden_keys.is_empty());
    }

    #[test]
    fn parses_single_exception_rule() {
        let exceptions = parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH").unwrap();
        assert_eq!(exceptions.len(), 1);
        assert_eq!(exceptions[0].selector_key, "role");
        assert_eq!(exceptions[0].selector_value, "gpu");
        assert!(exceptions[0].allowed_keys.contains("LD_LIBRARY_PATH"));
    }

    #[test]
    fn parses_multiple_rules_and_keys() {
        let exceptions =
            parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH;pool=build:LD_LIBRARY_PATH,GCONV_PATH").unwrap();
        assert_eq!(exceptions.len(), 2);
        assert_eq!(exceptions[1].allowed_keys.len(), 2);
    }

    #[test]
    fn empty_input_returns_no_exceptions() {
        assert!(parse_env_denylist_exceptions("").unwrap().is_empty());
        assert!(parse_env_denylist_exceptions("   ").unwrap().is_empty());
    }

    #[test]
    fn rejects_rule_missing_colon() {
        assert!(parse_env_denylist_exceptions("role=gpu").is_err());
    }

    #[test]
    fn rejects_selector_missing_equals() {
        assert!(parse_env_denylist_exceptions("role:LD_LIBRARY_PATH").is_err());
    }

    #[test]
    fn rejects_non_denylisted_env_key() {
        let err = parse_env_denylist_exceptions("role=gpu:PATH").unwrap_err();
        assert!(err.contains("not on the denylist"), "{err}");
    }

    #[test]
    fn rejects_empty_selector_value() {
        assert!(parse_env_denylist_exceptions("role=:LD_LIBRARY_PATH").is_err());
    }

    #[test]
    fn override_allowed_when_selector_matches() {
        let exceptions = parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH").unwrap();
        let env = map(&[("LD_LIBRARY_PATH", "/opt/cuda/lib")]);
        let selector = map(&[("role", "gpu")]);
        let r = denylist_check(&env, &selector, &exceptions);
        assert!(r.err.is_none());
        assert_eq!(r.overridden_keys, vec!["LD_LIBRARY_PATH".to_string()]);
    }

    #[test]
    fn override_rejected_when_selector_does_not_match() {
        let exceptions = parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH").unwrap();
        let env = map(&[("LD_LIBRARY_PATH", "/opt/cuda/lib")]);
        let selector = map(&[("role", "build")]);
        let r = denylist_check(&env, &selector, &exceptions);
        assert!(r.err.is_some());
        assert_eq!(r.blocked_key.as_deref(), Some("LD_LIBRARY_PATH"));
    }

    #[test]
    fn override_rejected_when_key_not_in_allowed_set() {
        let exceptions = parse_env_denylist_exceptions("role=gpu:LD_LIBRARY_PATH").unwrap();
        let env = map(&[("LD_PRELOAD", "/tmp/evil.so")]);
        let selector = map(&[("role", "gpu")]);
        let r = denylist_check(&env, &selector, &exceptions);
        assert!(r.err.is_some());
        assert_eq!(r.blocked_key.as_deref(), Some("LD_PRELOAD"));
    }

    #[test]
    fn exception_does_not_promote_non_blocked_key() {
        let mut allowed = HashSet::new();
        allowed.insert("PATH".to_string());
        let exceptions = vec![EnvDenylistException {
            selector_key: "role".to_string(),
            selector_value: "gpu".to_string(),
            allowed_keys: allowed,
        }];
        assert!(!env_key_allowed_by_exception("PATH", &map(&[("role", "gpu")]), &exceptions));
    }
}
