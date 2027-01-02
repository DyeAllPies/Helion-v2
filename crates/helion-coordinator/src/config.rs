//! Environment-variable configuration surface. Mirrors the env-var table
//! documented at the top of `cmd/helion-coordinator/main.go` on the frozen
//! `v2` Go reference — same names, same defaults, same "unset means
//! disabled" semantics for the optional analytics pipeline.

use std::env;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use helion_secretstore::KeyRing;

/// How long an audit event lives when `HELION_AUDIT_TTL` is unset.
const DEFAULT_AUDIT_TTL: Duration = Duration::from_secs(90 * 86_400);
/// Upper bound for the audit TTL and the analytics retention, in days. The
/// expiry stamp is i64 nanoseconds, so an unbounded value would wrap.
const MAX_RETENTION_DAYS: u64 = 36_500;
/// Upper bound for `HELION_NODE_CERT_TTL_HOURS` (ten years).
const MAX_NODE_CERT_TTL_HOURS: u64 = 87_600;
/// Upper bound for `HELION_OPERATOR_CERT_TTL_DAYS`, the most a request may ask
/// for too.
const MAX_OPERATOR_CERT_TTL_DAYS: i64 = 3650;

/// Coordinator startup configuration, read once from the process
/// environment. Fields not yet wired by this binary (groups, secret
/// policy, webhooks, operator-cert revocation — none of these have a Rust
/// port yet) are intentionally absent here rather than stubbed; see this
/// crate's `main.rs` module doc comment for the full deferred list.
pub struct Config {
    pub db_path: String,
    pub grpc_addr: String,
    pub http_addr: String,
    pub heartbeat_interval: Duration,
    pub rotate_token: bool,
    pub token_file: String,
    pub node_pins: Vec<(String, String)>,
    pub analytics: Option<AnalyticsConfig>,
    /// Path to export the coordinator's CA cert PEM to, so out-of-cluster
    /// node agents can trust it (mirrors Go's `HELION_CA_FILE`). Empty
    /// (the default) skips the export.
    pub ca_file: String,
    /// `HELION_COORDINATOR_IDENTITY` (#162) — this coordinator's mTLS cert
    /// CN/SAN. Defaults to [`helion_auth::DEFAULT_COORDINATOR_IDENTITY`],
    /// matching the node side's default expectation
    /// (`helion-node`'s `--coordinator-identity` /
    /// `HELION_COORDINATOR_IDENTITY`) — only needs setting when more than
    /// one coordinator identity exists under the same CA and nodes must be
    /// told apart which one they're dialing.
    pub coordinator_identity: String,
    /// WebAuthn ceremony config, gated on `HELION_WEBAUTHN_RP_ORIGIN` —
    /// `None` skips mounting the `/admin/webauthn/*` routes entirely,
    /// same "unset means disabled" shape as `analytics`.
    pub webauthn: Option<WebauthnConfig>,
    /// `HELION_AUTH_WEBAUTHN_REQUIRED` (feature 34) — enforcement posture
    /// for the WebAuthn-tier gate in `webauthn_handlers::webauthn_tier_check`.
    /// Independent of `webauthn` above: an operator can set the tier to
    /// `on`/`warn` before ever configuring `HELION_WEBAUTHN_RP_ORIGIN`,
    /// same as Go — the gate then always rejects/audits since no route
    /// can ever present `auth_method == "webauthn"`. Defaults to
    /// `Tier::Off`, matching Go's zero value.
    pub webauthn_tier: helion_webauthn::Tier,
    /// `HELION_REST_CLIENT_CERT_REQUIRED` (feature 27, #154) — REST-listener
    /// client-cert enforcement tier. Defaults to `Off`, matching Go's zero
    /// value and this crate's pre-#154 plaintext-only behaviour. Malformed
    /// values are fatal (same "never silently weaken security" rule as
    /// `ParseClientCertTierFromEnv` on the Go side).
    pub client_cert_tier: helion_api::ClientCertTier,
    /// Artifact-store backend config (`helion_artifacts::Config`, #126).
    /// Unlike `webauthn`/`analytics`, this is never `None` — mirrors Go's
    /// `SetArtifactStore` always being called at startup with whatever
    /// `HELION_ARTIFACTS_BACKEND` resolves to (defaulting to `local`),
    /// not an opt-in env var. The dataset-upload routes are always
    /// mounted; what varies is which backend answers them.
    pub artifacts: helion_artifacts::Config,
    /// Raw `HELION_SCHEDULER` value, validated at startup and re-parsed via
    /// `helion_scheduler::scheduler::policy_from_env_value` at each policy
    /// construction site (`main.rs`'s crash-recovery and dispatch-loop
    /// scheduler setup) since `Policy` trait objects aren't cloneable
    /// (#160). `None` means unset — round-robin.
    pub scheduler_policy: Option<String>,
    /// `HELION_RATE_LIMIT_GLOBAL_RPS` — refill rate (req/s) of the whole-router
    /// per-client-IP limiter. Defaults to `helion_api::GLOBAL_RATE`, matching
    /// Go's `globalRate`. The knob exists so a single-IP test harness (the E2E
    /// compose overlay) can raise the bucket. Must be > 0; there is no off
    /// value, and a bad value is fatal.
    pub global_rate_limit_rps: f64,
    /// `HELION_RATE_LIMIT_GLOBAL_BURST` — burst size of the same limiter.
    /// Defaults to `helion_api::GLOBAL_BURST`, matching Go's `globalBurst`.
    /// Same purpose as `global_rate_limit_rps`. Must be >= 1 (a burst below 1
    /// would reject every request); there is no off value.
    pub global_rate_limit_burst: f64,
    /// Who may enrol a NEW node id (#218): `HELION_NODE_JOIN_TOKEN` (a token),
    /// `HELION_ALLOW_OPEN_REGISTRATION` (open, development only) or neither
    /// (closed). Both set, or an invalid token, is fatal. Not `Debug` on purpose.
    pub join_policy: helion_scheduler::join_policy::JoinPolicy,
    /// `HELION_AUDIT_TTL`: lifetime of each audit event written from now on.
    /// `None` means events never expire.
    pub audit_ttl: Option<Duration>,
    /// `HELION_ENV_DENYLIST_EXCEPTIONS`: per-node overrides of the
    /// dangerous-env denylist. Empty means no override.
    pub env_denylist_exceptions: Vec<helion_api::EnvDenylistException>,
    /// `HELION_NODE_CERT_TTL_HOURS`: lifetime of the certificates the CA
    /// issues after startup.
    pub node_cert_ttl: Duration,
    /// `HELION_OPERATOR_CERT_TTL_DAYS`: lifetime of an operator certificate
    /// whose request names none.
    pub operator_cert_ttl_days: i64,
}

pub struct WebauthnConfig {
    pub rp_id: String,
    pub rp_origin: String,
    pub rp_name: String,
}

pub struct AnalyticsConfig {
    pub dsn: String,
    pub batch_size: usize,
    pub flush_interval: Duration,
    pub buffer_limit: usize,
    pub pii: helion_analytics::PiiConfig,
    /// `0` runs no retention cron.
    pub retention_days: i64,
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

pub(crate) fn env_int(key: &str, default: i64) -> i64 {
    match env::var(key) {
        Ok(v) if !v.is_empty() => match v.parse() {
            Ok(n) => n,
            Err(_) => {
                tracing::warn!(key, value = %v, default, "invalid integer env var, using default");
                default
            }
        },
        _ => default,
    }
}

fn env_bool(key: &str, default: bool) -> anyhow::Result<bool> {
    match env::var(key) {
        Ok(v) if !v.is_empty() => match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" => Ok(true),
            "0" | "false" | "f" | "no" => Ok(false),
            other => anyhow::bail!("invalid boolean value for {key}: {other:?}"),
        },
        _ => Ok(default),
    }
}

/// Reads a positive finite `f64` env var. Unset or empty returns `default`;
/// anything else is trimmed and parsed, and a parse error, a non-finite value
/// or a value below `min` is fatal. Fatal on purpose (unlike `env_int`'s
/// warn-and-default): a mistyped limiter knob must refuse startup rather than
/// silently change or disable the limiter.
fn env_positive_f64(key: &str, default: f64, min: f64) -> anyhow::Result<f64> {
    match env::var(key) {
        Ok(v) if !v.is_empty() => match v.trim().parse::<f64>() {
            Ok(n) if n.is_finite() && n >= min => Ok(n),
            _ => anyhow::bail!("invalid value for {key}: {v:?} (must be a finite number >= {min})"),
        },
        _ => Ok(default),
    }
}

/// Reads a variable whose bad values must stop startup: unset or empty is
/// `None`, and a non-UTF-8 value is an error rather than read as unset.
fn env_value(key: &str) -> anyhow::Result<Option<String>> {
    match env::var(key) {
        Ok(v) if !v.is_empty() => Ok(Some(v)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => anyhow::bail!("invalid value for {key}: not UTF-8"),
    }
}

/// Reads `HELION_ANALYTICS_PII_MODE` and `HELION_ANALYTICS_PII_SALT`. Any mode
/// other than `hash_actor` or `off` is refused: the sink would store names in
/// plaintext while the operator believes they are hashed.
pub(crate) fn analytics_pii_from_env() -> anyhow::Result<helion_analytics::PiiConfig> {
    const KEY: &str = "HELION_ANALYTICS_PII_MODE";
    let mode = match env_value(KEY)? {
        None => String::new(),
        Some(v) if v == "off" => String::new(),
        Some(v) if v == helion_analytics::PII_MODE_HASH_ACTOR => v,
        Some(v) => anyhow::bail!(
            "invalid value for {KEY}: {v:?} (accepted: {:?} or \"off\")",
            helion_analytics::PII_MODE_HASH_ACTOR
        ),
    };
    let salt = env_value("HELION_ANALYTICS_PII_SALT")?.unwrap_or_default();
    if mode == helion_analytics::PII_MODE_HASH_ACTOR && salt.is_empty() {
        tracing::warn!(
            "HELION_ANALYTICS_PII_SALT is empty: unsalted actor hashes can be brute-forced"
        );
    }
    Ok(helion_analytics::PiiConfig { mode, salt })
}

/// Reads `HELION_AUDIT_TTL`: `<n>` seconds or `<n>d` days, `0` for no expiry.
fn audit_ttl_from_env() -> anyhow::Result<Option<Duration>> {
    const KEY: &str = "HELION_AUDIT_TTL";
    let Some(raw) = env_value(KEY)? else {
        return Ok(Some(DEFAULT_AUDIT_TTL));
    };
    let secs = match raw.strip_suffix('d') {
        Some(days) => days.parse::<u64>().ok().and_then(|d| d.checked_mul(86_400)),
        None => raw.parse::<u64>().ok(),
    };
    match secs {
        Some(0) => Ok(None),
        Some(n) if n <= MAX_RETENTION_DAYS * 86_400 => Ok(Some(Duration::from_secs(n))),
        _ => anyhow::bail!(
            "invalid value for {KEY}: {raw:?} (seconds or <n>d, at most {MAX_RETENTION_DAYS} days; 0 never expires)"
        ),
    }
}

/// Reads `HELION_ANALYTICS_RETENTION_DAYS`; `0` or negative disables it.
fn retention_days_from_env() -> anyhow::Result<i64> {
    const KEY: &str = "HELION_ANALYTICS_RETENTION_DAYS";
    let Some(raw) = env_value(KEY)? else {
        return Ok(0);
    };
    match raw.parse::<i64>() {
        Ok(n) if n <= MAX_RETENTION_DAYS as i64 => Ok(n.max(0)),
        _ => anyhow::bail!(
            "invalid value for {KEY}: {raw:?} (an integer of days, at most {MAX_RETENTION_DAYS})"
        ),
    }
}

/// Reads `HELION_NODE_CERT_TTL_HOURS`.
fn node_cert_ttl_from_env() -> anyhow::Result<Duration> {
    const KEY: &str = "HELION_NODE_CERT_TTL_HOURS";
    let hours = match env_value(KEY)? {
        None => helion_pqcrypto::ca::DEFAULT_NODE_TTL_HOURS as u64,
        Some(raw) => match raw.parse::<u64>() {
            Ok(n) if (1..=MAX_NODE_CERT_TTL_HOURS).contains(&n) => n,
            _ => anyhow::bail!(
                "invalid value for {KEY}: {raw:?} (an integer of hours from 1 to {MAX_NODE_CERT_TTL_HOURS})"
            ),
        },
    };
    Ok(Duration::from_secs(hours * 3600))
}

/// Parses `HELION_OPERATOR_CERT_TTL_DAYS`. A bad value stops startup: falling
/// back to the default could issue longer-lived certificates than asked for.
fn parse_operator_cert_ttl_days(raw: Option<String>) -> anyhow::Result<i64> {
    const KEY: &str = "HELION_OPERATOR_CERT_TTL_DAYS";
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return Ok(helion_pqcrypto::ca::DEFAULT_OPERATOR_TTL_DAYS);
    };
    match raw.parse::<i64>() {
        Ok(n) if (1..=MAX_OPERATOR_CERT_TTL_DAYS).contains(&n) => Ok(n),
        _ => anyhow::bail!(
            "invalid value for {KEY}: {raw:?} (an integer of days from 1 to {MAX_OPERATOR_CERT_TTL_DAYS})"
        ),
    }
}

/// Parses `HELION_NODE_PINS`: `nodeID1:sha256hex,nodeID2:sha256hex,...`.
/// Whitespace around entries/components is trimmed; empty entries are
/// skipped. Each fingerprint must be exactly 64 lowercase-hex characters.
/// An empty/unset value returns an empty vec (no pre-configured pins,
/// falls back to first-seen).
fn parse_node_pins(raw: &str) -> anyhow::Result<Vec<(String, String)>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut pins = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (node_id, fp) = entry.split_once(':').ok_or_else(|| {
            anyhow::anyhow!("HELION_NODE_PINS: entry {entry:?} missing ':' separator")
        })?;
        let node_id = node_id.trim();
        let fp = fp.trim();
        if node_id.is_empty() {
            anyhow::bail!("HELION_NODE_PINS: entry {entry:?} has empty node ID");
        }
        if fp.len() != 64
            || !fp
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            anyhow::bail!(
                "HELION_NODE_PINS: entry {entry:?}: fingerprint must be 64 lowercase hex chars"
            );
        }
        pins.push((node_id.to_string(), fp.to_string()));
    }
    Ok(pins)
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let db_path = env_or("HELION_DB_PATH", "/var/lib/helion/db");
        let grpc_addr = env_or("HELION_GRPC_ADDR", "0.0.0.0:9090");
        let http_addr = env_or("HELION_HTTP_ADDR", "0.0.0.0:8080");
        let heartbeat_sec = env_int("HELION_HEARTBEAT_SEC", 10).max(1) as u64;
        let rotate_token = env_bool("HELION_ROTATE_TOKEN", true)?;
        let token_file = env_or("HELION_TOKEN_FILE", "/var/lib/helion/root-token");
        let node_pins = parse_node_pins(&env::var("HELION_NODE_PINS").unwrap_or_default())?;
        let ca_file = env_or("HELION_CA_FILE", "");
        let coordinator_identity = env_or(
            "HELION_COORDINATOR_IDENTITY",
            helion_auth::DEFAULT_COORDINATOR_IDENTITY,
        );

        // #157: Go's coordinator cert carries a fixed CN ("helion-coordinator")
        // but nodes dial with a *different* hardcoded server-name expectation
        // ("coordinator"), so HELION_EXTRA_SANS exists there to reconcile the
        // two literals via the cert's SAN list. This crate's node/coordinator
        // TLS check both use the same literal ("helion-coordinator" — see
        // `helion_auth::Bundle::new_coordinator_bundle` and
        // `helion-node/src/main.rs`'s `mtls_channel`), so there's no mismatch
        // to reconcile and nothing reads this var. Setting it is a no-op that
        // looks like it's doing something, so fail loud rather than silently
        // ignoring it — an operator carrying this env var over from a Go
        // deployment needs to know it does nothing here, not have config that
        // silently strays from the SAN docs.
        if env::var("HELION_EXTRA_SANS").is_ok_and(|v| !v.is_empty()) {
            anyhow::bail!(
                "HELION_EXTRA_SANS is set but not used by this coordinator: the Rust build pins \
                 the coordinator's TLS identity to a fixed CN rather than deriving SANs from this \
                 var (see #157). Unset it — it does nothing here."
            );
        }

        // The CA lifetime is not configurable here. Only the default is
        // accepted, so nobody believes they shortened or lengthened it.
        let ca_ttl_days = helion_pqcrypto::ca::DEFAULT_CA_TTL_DAYS.to_string();
        if env_value("HELION_CA_CERT_TTL_DAYS")?.is_some_and(|v| v != ca_ttl_days) {
            anyhow::bail!(
                "HELION_CA_CERT_TTL_DAYS is set, but this coordinator fixes the CA lifetime at \
                 {ca_ttl_days} days. Unset it."
            );
        }

        // Read even with analytics off, so a bad value never passes silently.
        let pii = analytics_pii_from_env()?;
        let retention_days = retention_days_from_env()?;

        let analytics = match env::var("HELION_ANALYTICS_DSN") {
            Ok(dsn) if !dsn.is_empty() => Some(AnalyticsConfig {
                dsn,
                batch_size: env_int("HELION_ANALYTICS_BATCH", 100).max(1) as usize,
                flush_interval: Duration::from_millis(
                    env_int("HELION_ANALYTICS_FLUSH_MS", 500).max(1) as u64,
                ),
                buffer_limit: env_int("HELION_ANALYTICS_BUFFER", 10_000).max(1) as usize,
                pii,
                retention_days,
            }),
            _ => None,
        };

        let webauthn = match env::var("HELION_WEBAUTHN_RP_ORIGIN") {
            Ok(rp_origin) if !rp_origin.is_empty() => Some(WebauthnConfig {
                rp_id: env_or("HELION_WEBAUTHN_RP_ID", "localhost"),
                rp_origin,
                rp_name: env_or("HELION_WEBAUTHN_RP_NAME", "Helion"),
            }),
            _ => None,
        };

        let webauthn_tier: helion_webauthn::Tier = env::var("HELION_AUTH_WEBAUTHN_REQUIRED")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| v.parse())
            .transpose()
            .map_err(|err| anyhow::anyhow!("HELION_AUTH_WEBAUTHN_REQUIRED: {err}"))?
            .unwrap_or_default();

        let artifacts = helion_artifacts::Config::from_env();

        let scheduler_policy = env::var("HELION_SCHEDULER").ok().filter(|v| !v.is_empty());
        helion_scheduler::scheduler::policy_from_env_value(scheduler_policy.as_deref())?;

        let client_cert_tier: helion_api::ClientCertTier =
            env::var("HELION_REST_CLIENT_CERT_REQUIRED")
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| v.parse())
                .transpose()
                .map_err(|err| anyhow::anyhow!("HELION_REST_CLIENT_CERT_REQUIRED: {err}"))?
                .unwrap_or_default();

        let global_rate_limit_rps = env_positive_f64(
            "HELION_RATE_LIMIT_GLOBAL_RPS",
            helion_api::GLOBAL_RATE,
            f64::MIN_POSITIVE,
        )?;
        let global_rate_limit_burst = env_positive_f64(
            "HELION_RATE_LIMIT_GLOBAL_BURST",
            helion_api::GLOBAL_BURST,
            1.0,
        )?;

        let join_policy =
            helion_scheduler::join_policy::JoinPolicy::from_env().map_err(anyhow::Error::msg)?;

        let audit_ttl = audit_ttl_from_env()?;
        let node_cert_ttl = node_cert_ttl_from_env()?;
        let operator_cert_ttl_days =
            parse_operator_cert_ttl_days(env_value("HELION_OPERATOR_CERT_TTL_DAYS")?)?;
        let env_denylist_exceptions = match env_value("HELION_ENV_DENYLIST_EXCEPTIONS")? {
            Some(raw) => helion_api::parse_env_denylist_exceptions(&raw)
                .map_err(|err| anyhow::anyhow!("HELION_ENV_DENYLIST_EXCEPTIONS: {err}"))?,
            None => Vec::new(),
        };
        if !env_denylist_exceptions.is_empty() {
            tracing::warn!(
                rules = env_denylist_exceptions.len(),
                "env denylist exceptions configured"
            );
        }

        Ok(Config {
            db_path,
            grpc_addr,
            http_addr,
            heartbeat_interval: Duration::from_secs(heartbeat_sec),
            rotate_token,
            token_file,
            node_pins,
            analytics,
            ca_file,
            coordinator_identity,
            webauthn_tier,
            webauthn,
            artifacts,
            client_cert_tier,
            scheduler_policy,
            global_rate_limit_rps,
            global_rate_limit_burst,
            join_policy,
            audit_ttl,
            env_denylist_exceptions,
            node_cert_ttl,
            operator_cert_ttl_days,
        })
    }
}

/// Builds the envelope-encryption `KeyRing` from `HELION_SECRETSTORE_KEK`
/// (feature 30), mirroring `cmd/helion-coordinator/main.go`'s inline setup.
///
/// `HELION_SECRETSTORE_KEK` is the root KEK, hex (64 chars) or base64.
/// Unset returns `Ok(None)` — legacy plaintext behaviour; callers should log
/// a security-relevant warning, same as Go. `HELION_SECRETSTORE_KEK_VERSION`
/// (default `1`) names the active version; up to 16 additional versions can
/// be loaded via `HELION_SECRETSTORE_KEK_V<N>` for rotation windows, kept
/// decryptable until a rewrap sweep retires them.
///
/// Parsed KEK bytes are wiped from their intermediate `Vec` once the
/// `KeyRing` holds its own copy, same defence-in-depth as the Go original.
pub fn secretstore_keyring_from_env() -> anyhow::Result<Option<Arc<KeyRing>>> {
    let kek_str = match env::var("HELION_SECRETSTORE_KEK") {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(None),
    };

    let mut kek = helion_secretstore::parse_kek(&kek_str)
        .map_err(|err| anyhow::anyhow!("HELION_SECRETSTORE_KEK parse failed: {err}"))?;
    let version = env_int("HELION_SECRETSTORE_KEK_VERSION", 1);
    let version = NonZeroU32::new(version.max(0) as u32)
        .ok_or_else(|| anyhow::anyhow!("HELION_SECRETSTORE_KEK_VERSION must be non-zero"))?;

    let ring = KeyRing::new(version, &kek)
        .map_err(|err| anyhow::anyhow!("create secretstore keyring: {err}"))?;
    kek.fill(0);

    for v in 1..=16u32 {
        if v == version.get() {
            continue;
        }
        let raw = match env::var(format!("HELION_SECRETSTORE_KEK_V{v}")) {
            Ok(v) if !v.is_empty() => v,
            _ => continue,
        };
        let mut extra = helion_secretstore::parse_kek(&raw)
            .map_err(|err| anyhow::anyhow!("HELION_SECRETSTORE_KEK_V{v} parse failed: {err}"))?;
        let extra_version = NonZeroU32::new(v).expect("loop range excludes zero");
        ring.add_kek(extra_version, &extra)
            .map_err(|err| anyhow::anyhow!("add KEK version {v} to ring: {err}"))?;
        extra.fill(0);
    }

    Ok(Some(Arc::new(ring)))
}

/// With `HELION_PQC_REQUIRED` set, a plaintext REST listener is refused: it has
/// no key exchange, so strict mode could not hold on it. The listener is TLS
/// only when the client-certificate tier is not `off`.
pub fn require_rest_tls(
    pqc_required: bool,
    tier: helion_api::ClientCertTier,
) -> anyhow::Result<()> {
    if pqc_required && tier == helion_api::ClientCertTier::Off {
        anyhow::bail!(
            "HELION_PQC_REQUIRED=1 but the REST listener would serve plain HTTP \
             (HELION_REST_CLIENT_CERT_REQUIRED is unset or off), which has no key exchange \
             to enforce. Set HELION_REST_CLIENT_CERT_REQUIRED=warn (TLS; callers without a \
             client certificate are still served) or on, and point clients at https://; \
             or unset HELION_PQC_REQUIRED."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes every test that sets or removes a `HELION_*` variable or
    /// calls `Config::from_env()` / `secretstore_keyring_from_env()`: the
    /// environment is process-global and `Config::from_env()` reads every
    /// `HELION_*` variable, so a per-variable lock still lets one test's
    /// variable break another's `from_env()` (e.g. `HELION_EXTRA_SANS` is
    /// startup-fatal).
    static CONFIG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Takes `CONFIG_ENV_LOCK`, recovering from poisoning so one failing
    /// env test does not cascade into every other one.
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        CONFIG_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn operator_cert_ttl_days_parses_and_refuses() {
        let parse = |v: Option<&str>| parse_operator_cert_ttl_days(v.map(str::to_string));
        for (raw, want) in [
            (None, 90),
            (Some(""), 90),
            (Some("1"), 1),
            (Some("3650"), 3650),
        ] {
            assert_eq!(parse(raw).unwrap(), want, "{raw:?}");
        }
        for raw in ["0", "3651", "x", "-1"] {
            let err = parse(Some(raw)).unwrap_err().to_string();
            assert!(err.contains("HELION_OPERATOR_CERT_TTL_DAYS"), "{err}");
        }
    }

    #[test]
    fn parse_node_pins_empty_is_empty() {
        assert!(parse_node_pins("").unwrap().is_empty());
        assert!(parse_node_pins("   ").unwrap().is_empty());
    }

    #[test]
    fn parse_node_pins_valid_entries() {
        let fp = "a".repeat(64);
        let raw = format!("node-1:{fp}, node-2:{fp}");
        let pins = parse_node_pins(&raw).unwrap();
        assert_eq!(
            pins,
            vec![
                ("node-1".to_string(), fp.clone()),
                ("node-2".to_string(), fp)
            ]
        );
    }

    #[test]
    fn parse_node_pins_rejects_missing_separator() {
        assert!(parse_node_pins("node-1").is_err());
    }

    #[test]
    fn parse_node_pins_rejects_bad_fingerprint_length() {
        assert!(parse_node_pins("node-1:abc").is_err());
    }

    #[test]
    fn parse_node_pins_rejects_uppercase_hex() {
        let fp = "A".repeat(64);
        assert!(parse_node_pins(&format!("node-1:{fp}")).is_err());
    }

    #[test]
    fn extra_sans_env_var_is_startup_fatal() {
        let _guard = lock_env();
        std::env::set_var("HELION_EXTRA_SANS", "coordinator,localhost");
        let err = match Config::from_env() {
            Ok(_) => panic!("HELION_EXTRA_SANS must be rejected, not silently ignored"),
            Err(err) => err,
        };
        std::env::remove_var("HELION_EXTRA_SANS");
        assert!(err.to_string().contains("HELION_EXTRA_SANS"));
    }

    #[test]
    fn extra_sans_unset_is_fine() {
        let _guard = lock_env();
        std::env::remove_var("HELION_EXTRA_SANS");
        assert!(Config::from_env().is_ok());
    }

    #[test]
    fn coordinator_identity_defaults_to_helion_coordinator() {
        let _guard = lock_env();
        std::env::remove_var("HELION_COORDINATOR_IDENTITY");
        let cfg = Config::from_env().unwrap();
        assert_eq!(
            cfg.coordinator_identity,
            helion_auth::DEFAULT_COORDINATOR_IDENTITY
        );
    }

    #[test]
    fn coordinator_identity_is_overridable() {
        let _guard = lock_env();
        std::env::set_var("HELION_COORDINATOR_IDENTITY", "coordinator-b");
        let cfg = Config::from_env().unwrap();
        std::env::remove_var("HELION_COORDINATOR_IDENTITY");
        assert_eq!(cfg.coordinator_identity, "coordinator-b");
    }

    #[test]
    fn env_bool_rejects_garbage() {
        let _guard = lock_env();
        std::env::set_var("HELION_TEST_BOOL_GARBAGE", "banana");
        let result = env_bool("HELION_TEST_BOOL_GARBAGE", true);
        std::env::remove_var("HELION_TEST_BOOL_GARBAGE");
        assert!(result.is_err());
    }

    fn f64_with(key: &str, val: Option<&str>, default: f64, min: f64) -> anyhow::Result<f64> {
        match val {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        let result = env_positive_f64(key, default, min);
        std::env::remove_var(key);
        result
    }

    #[test]
    fn env_positive_f64_unset_and_empty_use_default() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_DEFAULT";
        assert_eq!(f64_with(key, None, 2.0, 1.0).unwrap(), 2.0);
        assert_eq!(f64_with(key, Some(""), 2.0, 1.0).unwrap(), 2.0);
    }

    #[test]
    fn env_positive_f64_accepts_valid_and_trims() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_VALID";
        assert_eq!(f64_with(key, Some("1000"), 2.0, 1.0).unwrap(), 1000.0);
        assert_eq!(f64_with(key, Some(" 7.5 "), 2.0, 1.0).unwrap(), 7.5);
        assert_eq!(f64_with(key, Some("10000"), 2.0, 1.0).unwrap(), 10000.0);
    }

    #[test]
    fn env_positive_f64_accepts_value_equal_to_min() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_EQ_MIN";
        assert_eq!(f64_with(key, Some("1"), 2.0, 1.0).unwrap(), 1.0);
    }

    #[test]
    fn env_positive_f64_rejects_zero_and_negative() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_NONPOS";
        for v in ["0", "-1", "-0.5"] {
            assert!(
                f64_with(key, Some(v), 2.0, f64::MIN_POSITIVE).is_err(),
                "{v} should be rejected"
            );
        }
    }

    #[test]
    fn env_positive_f64_rejects_below_min() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_BELOW_MIN";
        let err = f64_with(key, Some("0.5"), 2.0, 1.0).unwrap_err();
        assert!(format!("{err:#}").contains(key));
    }

    #[test]
    fn env_positive_f64_rejects_non_finite() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_NONFINITE";
        for v in ["NaN", "inf", "-inf", "infinity"] {
            assert!(
                f64_with(key, Some(v), 2.0, f64::MIN_POSITIVE).is_err(),
                "{v} should be rejected"
            );
        }
    }

    #[test]
    fn env_positive_f64_rejects_non_numeric() {
        let _guard = lock_env();
        let key = "HELION_TEST_F64_GARBAGE";
        for v in ["abc", "1,5", "1 2"] {
            assert!(
                f64_with(key, Some(v), 2.0, 1.0).is_err(),
                "{v:?} should be rejected"
            );
        }
    }

    fn clear_kek_env() {
        std::env::remove_var("HELION_SECRETSTORE_KEK");
        std::env::remove_var("HELION_SECRETSTORE_KEK_VERSION");
        for v in 1..=16u32 {
            std::env::remove_var(format!("HELION_SECRETSTORE_KEK_V{v}"));
        }
    }

    #[test]
    fn secretstore_keyring_unset_is_none() {
        let _guard = lock_env();
        clear_kek_env();
        assert!(secretstore_keyring_from_env().unwrap().is_none());
    }

    #[test]
    fn secretstore_keyring_invalid_kek_errors() {
        let _guard = lock_env();
        clear_kek_env();
        std::env::set_var("HELION_SECRETSTORE_KEK", "not-a-valid-key");
        let result = secretstore_keyring_from_env();
        clear_kek_env();
        assert!(result.is_err());
    }

    #[test]
    fn secretstore_keyring_zero_version_errors() {
        let _guard = lock_env();
        clear_kek_env();
        std::env::set_var("HELION_SECRETSTORE_KEK", hex::encode([7u8; 32]));
        std::env::set_var("HELION_SECRETSTORE_KEK_VERSION", "0");
        let result = secretstore_keyring_from_env();
        clear_kek_env();
        assert!(result.is_err());
    }

    #[test]
    fn secretstore_keyring_loads_active_and_extra_versions() {
        let _guard = lock_env();
        clear_kek_env();
        std::env::set_var("HELION_SECRETSTORE_KEK", hex::encode([7u8; 32]));
        std::env::set_var("HELION_SECRETSTORE_KEK_VERSION", "2");
        std::env::set_var("HELION_SECRETSTORE_KEK_V1", hex::encode([9u8; 32]));
        let ring = secretstore_keyring_from_env()
            .unwrap()
            .expect("ring configured");
        clear_kek_env();

        assert_eq!(ring.active_version().get(), 2);
        let mut versions: Vec<u32> = ring.versions().iter().map(|v| v.get()).collect();
        versions.sort_unstable();
        assert_eq!(versions, vec![1, 2]);

        let env = ring.encrypt(b"secret").unwrap();
        assert_eq!(ring.decrypt(&env).unwrap(), b"secret");
    }

    #[test]
    fn strict_rest_refuses_the_plaintext_tier() {
        let err = require_rest_tls(true, helion_api::ClientCertTier::Off)
            .unwrap_err()
            .to_string();
        assert!(err.contains("HELION_PQC_REQUIRED"), "{err}");
        assert!(err.contains("HELION_REST_CLIENT_CERT_REQUIRED"), "{err}");
    }

    #[test]
    fn strict_rest_allows_the_tls_tiers() {
        use helion_api::ClientCertTier::{On, Warn};
        for tier in [Warn, On] {
            assert!(require_rest_tls(true, tier).is_ok(), "{tier}");
        }
    }

    #[test]
    fn lax_mode_allows_every_rest_tier() {
        use helion_api::ClientCertTier::{Off, On, Warn};
        for tier in [Off, Warn, On] {
            assert!(require_rest_tls(false, tier).is_ok(), "{tier}");
        }
    }

    /// Runs `Config::from_env()` with `vars` set, and removes them again. The
    /// caller holds `lock_env()`.
    fn config_with(vars: &[(&str, &str)]) -> anyhow::Result<Config> {
        for (key, value) in vars {
            std::env::set_var(key, value);
        }
        let result = Config::from_env();
        for (key, _) in vars {
            std::env::remove_var(key);
        }
        result
    }

    fn refusal(vars: &[(&str, &str)]) -> String {
        match config_with(vars) {
            Ok(_) => panic!("{vars:?} was accepted"),
            Err(err) => format!("{err:#}"),
        }
    }

    const DSN: (&str, &str) = ("HELION_ANALYTICS_DSN", "postgres://unused.invalid/db");

    #[test]
    fn analytics_pii_mode_and_salt_reach_the_config() {
        let _guard = lock_env();
        const KEY: &str = "HELION_ANALYTICS_PII_MODE";
        let cfg = config_with(&[
            DSN,
            (KEY, "hash_actor"),
            ("HELION_ANALYTICS_PII_SALT", "pepper"),
        ])
        .unwrap();
        let pii = cfg.analytics.expect("analytics configured").pii;
        assert_eq!(pii.mode, helion_analytics::PII_MODE_HASH_ACTOR);
        assert_eq!(pii.salt, "pepper");

        assert!(refusal(&[DSN, (KEY, "hash-actor")]).contains(KEY));
    }

    #[test]
    fn analytics_retention_days_reaches_the_config() {
        let _guard = lock_env();
        const KEY: &str = "HELION_ANALYTICS_RETENTION_DAYS";
        let cfg = config_with(&[DSN, (KEY, "30")]).unwrap();
        assert_eq!(
            cfg.analytics.expect("analytics configured").retention_days,
            30
        );

        assert!(refusal(&[DSN, (KEY, "a month")]).contains(KEY));
    }

    #[test]
    fn audit_ttl_takes_seconds_days_and_zero() {
        let _guard = lock_env();
        const KEY: &str = "HELION_AUDIT_TTL";
        const DAY: u64 = 86_400;
        std::env::remove_var(KEY);
        assert_eq!(
            config_with(&[]).unwrap().audit_ttl,
            Some(Duration::from_secs(90 * DAY))
        );
        for (value, want) in [("0", None), ("5d", Some(5 * DAY)), ("300", Some(300))] {
            assert_eq!(
                config_with(&[(KEY, value)]).unwrap().audit_ttl,
                want.map(Duration::from_secs),
                "{value}"
            );
        }

        assert!(refusal(&[(KEY, "5h")]).contains(KEY));
    }

    #[test]
    fn env_denylist_exceptions_reach_the_config() {
        let _guard = lock_env();
        const KEY: &str = "HELION_ENV_DENYLIST_EXCEPTIONS";
        let cfg = config_with(&[(KEY, "role=gpu:LD_LIBRARY_PATH")]).unwrap();
        assert_eq!(cfg.env_denylist_exceptions.len(), 1);
        let rule = &cfg.env_denylist_exceptions[0];
        assert_eq!(rule.selector_key, "role");
        assert_eq!(rule.selector_value, "gpu");
        assert!(rule.allowed_keys.contains("LD_LIBRARY_PATH"));

        assert!(refusal(&[(KEY, "LD_LIBRARY_PATH")]).contains(KEY));
    }

    #[test]
    fn node_cert_ttl_hours_reaches_the_config() {
        let _guard = lock_env();
        const KEY: &str = "HELION_NODE_CERT_TTL_HOURS";
        let cfg = config_with(&[(KEY, "48")]).unwrap();
        assert_eq!(cfg.node_cert_ttl, Duration::from_secs(48 * 3600));

        assert!(refusal(&[(KEY, "0")]).contains(KEY));
    }

    #[test]
    fn ca_cert_ttl_days_accepts_only_the_fixed_lifetime() {
        let _guard = lock_env();
        const KEY: &str = "HELION_CA_CERT_TTL_DAYS";
        assert!(config_with(&[(KEY, "730")]).is_ok());
        assert!(refusal(&[(KEY, "731")]).contains(KEY));
    }
}
