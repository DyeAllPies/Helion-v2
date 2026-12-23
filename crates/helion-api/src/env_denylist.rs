//! Feature 25 — dynamic-loader env-var denylist + per-node exceptions
//! (layers 1 and 2), plus dangerous-path / loader-library artifact
//! checks (layer 3), ported from `internal/api/env_denylist.go`.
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

const ENV_KEY_BLOCKED_EXACT: &[&str] = &[
    "GCONV_PATH",
    "GIO_EXTRA_MODULES",
    "HOSTALIASES",
    "NLSPATH",
    "RES_OPTIONS",
];

/// Reports whether `key` is a known dynamic-loader or glibc module-loading
/// variable. Matches verbatim (uppercase-only is correct — the Linux
/// loader itself only honours uppercase).
fn env_key_blocked(key: &str) -> Option<String> {
    for prefix in ENV_KEY_BLOCKED_PREFIXES {
        if key.starts_with(prefix) {
            return Some(format!(
                "dynamic-loader injection vector ({prefix}* prefix)"
            ));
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
        let (selector, env_csv) = rule.split_once(':').ok_or_else(|| {
            format!("env denylist exception {rule:?}: expected '<selector>:<env_key>[,env_key]*'")
        })?;
        let selector = selector.trim();
        let env_csv = env_csv.trim();

        let (sel_key, sel_val) = selector.split_once('=').ok_or_else(|| {
            format!("env denylist exception {rule:?}: selector must be '<key>=<value>'")
        })?;
        let sel_key = sel_key.trim();
        let sel_val = sel_val.trim();
        if sel_key.is_empty() || sel_val.is_empty() {
            return Err(format!(
                "env denylist exception {rule:?}: selector key and value must both be non-empty"
            ));
        }
        if sel_key.contains('\0') || sel_val.contains('\0') {
            return Err(format!(
                "env denylist exception {rule:?}: NUL byte in selector"
            ));
        }

        if env_csv.is_empty() {
            return Err(format!(
                "env denylist exception {rule:?}: at least one env key must follow ':'"
            ));
        }

        let mut allowed = HashSet::new();
        for raw_key in env_csv.split(',') {
            let k = raw_key.trim();
            if k.is_empty() {
                return Err(format!(
                    "env denylist exception {rule:?}: empty env key in list"
                ));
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
        selector
            .get(&ex.selector_key)
            .is_some_and(|v| v == &ex.selector_value)
            && ex.allowed_keys.contains(key)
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
        let Some(reason) = env_key_blocked(k) else {
            continue;
        };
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

// ── Dangerous-path / dangerous-library artifact checks ─────────────────────

/// Absolute path prefixes (trailing slash) the coordinator refuses to
/// reference as a `file://` artifact URI: dynamic loader, shared
/// libraries, kernel-exported filesystems, credential material. Trailing
/// slash so `/lib64-foo` isn't spuriously caught.
const DANGEROUS_SYSTEM_PATH_PREFIXES: &[&str] = &[
    "/lib/",
    "/lib64/",
    "/libexec/",
    "/usr/lib/",
    "/usr/lib64/",
    "/usr/libexec/",
    "/usr/local/lib/",
    "/usr/local/lib64/",
    "/proc/",
    "/sys/",
    "/dev/",
    "/boot/",
    "/etc/",
    "/root/",
    "/var/run/secrets/",
    "/run/secrets/",
    "/run/credentials/",
];

/// Collapses repeated slashes and resolves `.`/`..` segments in an
/// absolute POSIX-style path, mirroring Go's `path.Clean` for the rooted
/// case this function is always called with (a leading ".." can never
/// climb above "/"). Not a filesystem call — this operates on the
/// string form of a `file://` URI's path portion.
fn clean_absolute_posix_path(p: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                stack.pop();
            }
            _ => stack.push(seg),
        }
    }
    format!("/{}", stack.join("/"))
}

/// Reports whether `abs_path` lies under one of the sensitive system
/// directories. `abs_path` must be absolute — a relative path is never a
/// system-library path (`validate_local_path` already rejects absolute
/// `local_path`s, so callers only route `file://` URI paths here).
/// Returns the matched prefix (no trailing slash) for the error/audit
/// message.
fn is_dangerous_system_path(abs_path: &str) -> Option<&'static str> {
    if abs_path.is_empty() || !abs_path.starts_with('/') {
        return None;
    }
    let clean = clean_absolute_posix_path(abs_path);
    let cmp = if clean.ends_with('/') {
        clean.clone()
    } else {
        format!("{clean}/")
    };
    DANGEROUS_SYSTEM_PATH_PREFIXES
        .iter()
        .find(|p| cmp.starts_with(*p))
        .map(|p| p.trim_end_matches('/'))
}

const DANGEROUS_LIBRARY_EXACT_BASENAMES: &[&str] = &[
    "libc.so",
    "libpthread.so",
    "libdl.so",
    "libm.so",
    "librt.so",
    "libnsl.so",
    "libutil.so",
    "libresolv.so",
    "libcrypt.so",
    "ld.so",
];

const DANGEROUS_LIBRARY_PREFIXES: &[&str] = &[
    "libc.so.",
    "libpthread.so.",
    "libdl.so.",
    "libm.so.",
    "librt.so.",
    "libnsl.so.",
    "libutil.so.",
    "libresolv.so.",
    "libcrypt.so.",
    "libnss_",
    "ld-linux",
    "ld-musl",
    "ld.so.",
    "ld-2.",
    "libc-",
];

/// Reports whether `basename` (no directory component) is a
/// loader-critical shared library. Compared verbatim — case-sensitive,
/// matching Unix filesystem and loader semantics. Returns a reason
/// suitable for a 400 body / audit detail field.
fn is_dangerous_library_basename(basename: &str) -> Option<String> {
    if basename.is_empty() {
        return None;
    }
    if DANGEROUS_LIBRARY_EXACT_BASENAMES.contains(&basename) {
        return Some("loader-critical shared library".to_string());
    }
    DANGEROUS_LIBRARY_PREFIXES
        .iter()
        .find(|p| basename.starts_with(*p))
        .map(|p| format!("loader-critical shared library ({p}* prefix)"))
}

/// Extracts the filesystem path portion of a `file://` URI for the
/// dangerous-path check. Returns `None` for any other scheme so the
/// caller can skip the check on `s3://` (bucket object names aren't
/// filesystem-meaningful).
///
/// Handles both `file:///abs/path` (triple slash, RFC-compliant) and
/// `file://host/path` (host portion ignored by local stagers).
fn artifact_uri_path(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix("file://")?;
    if let Some(p) = rest.strip_prefix('/') {
        return Some(&rest[..1 + p.len()]);
    }
    if let Some(idx) = rest.find('/') {
        return Some(&rest[idx..]);
    }
    Some("")
}

/// Returns the filename portion of a forward-slash path. Safe to call on
/// an already-validated `local_path` (relative, no `..`/`.` segments,
/// no backslashes — see `validate_local_path` in `job_handlers.rs`).
pub fn last_path_segment(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// Runs the layer-3 dangerous-path / dangerous-library checks on one
/// artifact binding's `uri` and `local_path`. Mirrors the feature-25
/// block in `handlers_jobs.go`'s `validateArtifactBindings`. Returns
/// `Err` with a message suitable for a 400 body on the first violation.
pub fn check_dangerous_artifact_binding(uri: &str, local_path: &str) -> Result<(), String> {
    if !uri.is_empty() {
        if let Some(p) = artifact_uri_path(uri) {
            if let Some(matched) = is_dangerous_system_path(p) {
                return Err(format!(
                    "uri refuses to reference system path {matched}* (feature 25)"
                ));
            }
        }
    }
    let base = last_path_segment(local_path);
    if !base.is_empty() {
        if let Some(reason) = is_dangerous_library_basename(base) {
            return Err(format!(
                "local_path basename \"{base}\" is a {reason} (feature 25)"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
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
        for k in [
            "GCONV_PATH",
            "GIO_EXTRA_MODULES",
            "HOSTALIASES",
            "NLSPATH",
            "RES_OPTIONS",
        ] {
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
        let exceptions = parse_env_denylist_exceptions(
            "role=gpu:LD_LIBRARY_PATH;pool=build:LD_LIBRARY_PATH,GCONV_PATH",
        )
        .unwrap();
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
        assert!(!env_key_allowed_by_exception(
            "PATH",
            &map(&[("role", "gpu")]),
            &exceptions
        ));
    }

    // ── layer 3: dangerous system paths ─────────────────────────────────

    #[test]
    fn dangerous_system_path_rejects_system_dirs() {
        let cases = [
            "/lib/libc.so.6",
            "/lib64/ld-linux-x86-64.so.2",
            "/usr/lib/libm.so.6",
            "/usr/lib64/libpthread.so.0",
            "/usr/local/lib/libfoo.so",
            "/proc/self/environ",
            "/sys/kernel/security",
            "/etc/passwd",
            "/etc/shadow",
            "/boot/vmlinuz",
            "/root/.ssh/id_rsa",
            "/dev/tcp/127.0.0.1/22",
            "/var/run/secrets/kubernetes.io/serviceaccount/token",
            "/run/secrets/docker-token",
            "/libexec/sudo/sudoers.so",
        ];
        for p in cases {
            assert!(
                is_dangerous_system_path(p).is_some(),
                "{p} should be blocked"
            );
        }
    }

    #[test]
    fn dangerous_system_path_allows_safe_dirs() {
        let safe = [
            "/home/user/data.csv",
            "/mnt/models/classifier.onnx",
            "/opt/helion/data/train.parquet",
            "/tmp/job-123/input.txt",
            "/srv/artifacts/model.pt",
            "/workspace/code.py",
            "/library/README.md",
            "/lib64-alt/file",
            "/procedure/doc.md",
            "/systemd/log",
        ];
        for p in safe {
            assert!(
                is_dangerous_system_path(p).is_none(),
                "{p} should be allowed"
            );
        }
    }

    #[test]
    fn dangerous_system_path_normalises_double_slashes() {
        assert!(is_dangerous_system_path("/usr//lib/evil.so").is_some());
    }

    #[test]
    fn dangerous_system_path_ignores_relative_and_empty() {
        for p in ["", "lib/libc.so", "./proc/self"] {
            assert!(
                is_dangerous_system_path(p).is_none(),
                "{p} should be allowed"
            );
        }
    }

    // ── layer 3: dangerous library basenames ────────────────────────────

    #[test]
    fn dangerous_library_basename_exact_matches() {
        for b in ["libc.so", "libpthread.so", "libdl.so", "ld.so"] {
            assert!(
                is_dangerous_library_basename(b).is_some(),
                "{b} should be blocked"
            );
        }
    }

    #[test]
    fn dangerous_library_basename_prefix_matches() {
        let cases = [
            "libc.so.6",
            "libc.so.6.0.0",
            "libpthread.so.0",
            "ld-linux-x86-64.so.2",
            "ld-linux.so.2",
            "ld-musl-x86_64.so.1",
            "libnss_files.so.2",
            "libnss_dns.so.2",
            "ld-2.31.so",
            "libc-2.31.so",
        ];
        for b in cases {
            assert!(
                is_dangerous_library_basename(b).is_some(),
                "{b} should be blocked"
            );
        }
    }

    #[test]
    fn dangerous_library_basename_allowed() {
        let safe = [
            "",
            "model.onnx",
            "train.parquet",
            "data.csv",
            "libcudart.so.11.0",
            "libtorch.so",
            "liblibc_foo.so",
            "libcore.so",
            "libjson.so",
            "my_ld_script.py",
            "README_ld_linux.md",
        ];
        for b in safe {
            assert!(
                is_dangerous_library_basename(b).is_none(),
                "{b} should be allowed"
            );
        }
    }

    // ── layer 3: artifact_uri_path ───────────────────────────────────────

    #[test]
    fn artifact_uri_path_file_triple_slash() {
        assert_eq!(
            artifact_uri_path("file:///lib/libc.so.6"),
            Some("/lib/libc.so.6")
        );
    }

    #[test]
    fn artifact_uri_path_file_with_host() {
        assert_eq!(
            artifact_uri_path("file://host.example.com/etc/passwd"),
            Some("/etc/passwd")
        );
    }

    #[test]
    fn artifact_uri_path_non_file_returns_none() {
        for uri in ["s3://bucket/obj", "http://a/b", ""] {
            assert_eq!(artifact_uri_path(uri), None, "{uri}");
        }
    }

    #[test]
    fn artifact_uri_path_empty_path_portion() {
        assert_eq!(artifact_uri_path("file://justhost"), Some(""));
    }

    // ── layer 3: check_dangerous_artifact_binding ───────────────────────

    #[test]
    fn check_dangerous_artifact_binding_rejects_system_path_uri() {
        let err =
            check_dangerous_artifact_binding("file:///lib/libc.so.6", "libc.so.6").unwrap_err();
        assert!(err.contains("system path /lib*"), "{err}");
    }

    #[test]
    fn check_dangerous_artifact_binding_rejects_library_basename() {
        let err =
            check_dangerous_artifact_binding("s3://bucket/obj", "staged/libc.so.6").unwrap_err();
        assert!(err.contains("loader-critical shared library"), "{err}");
    }

    #[test]
    fn check_dangerous_artifact_binding_allows_safe_binding() {
        assert!(check_dangerous_artifact_binding("s3://bucket/model.onnx", "model.onnx").is_ok());
    }
}
