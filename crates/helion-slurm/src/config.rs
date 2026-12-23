//! Environment configuration of the Slurm backend (#61).
//!
//! Every value is read once at startup and a bad one is an error: a
//! misspelled setting must stop the coordinator, not weaken the connection.

use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};

/// Lowest slurmrestd data-parser version the adapter's JSON keys were read in.
const MIN_API_MINOR: u32 = 40;

/// Where the slurmrestd token comes from.
#[derive(Clone)]
pub enum TokenSource {
    /// A file re-read on every request, so a renewed JWT is picked up.
    File(PathBuf),
    /// A fixed token from the environment.
    Inline(String),
}

/// Settings of the Slurm backend. Built by [`SlurmConfig::from_env`].
#[derive(Clone)]
pub struct SlurmConfig {
    /// `scheme://host[:port]`, no trailing slash, no userinfo.
    pub url: String,
    /// `v0.0.N` with N of 40 or more.
    pub api_version: String,
    pub user: String,
    pub token: TokenSource,
    pub backend_name: String,
    pub partition: Option<String>,
    /// Whether slurmdbd's endpoint may be asked about a job slurmctld forgot.
    pub accounting: bool,
    /// Working directory of a job that sets none.
    pub work_dir: String,
    /// In-flight cap handed to the registry; 0 means no cap.
    pub max_in_flight: usize,
    /// PEM file of extra trust anchors for an https endpoint.
    pub ca_file: Option<PathBuf>,
    /// Directory on a filesystem the coordinator and the compute nodes share,
    /// where job inputs and outputs are staged; `None` means jobs with
    /// inputs or outputs are refused.
    pub stage_dir: Option<PathBuf>,
    /// The compute nodes' path to `stage_dir` (defaults to `stage_dir`).
    pub stage_dir_remote: Option<PathBuf>,
}

// Written by hand so no token, and no path a token is read from, can reach a log.
impl std::fmt::Debug for SlurmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlurmConfig")
            .field("url", &self.url)
            .field("api_version", &self.api_version)
            .field("user", &self.user)
            .field("token", &"<redacted>")
            .field("backend_name", &self.backend_name)
            .field("partition", &self.partition)
            .field("accounting", &self.accounting)
            .field("work_dir", &self.work_dir)
            .field("max_in_flight", &self.max_in_flight)
            .field("ca_file", &self.ca_file.is_some())
            .field("stage_dir", &self.stage_dir)
            .field("stage_dir_remote", &self.stage_dir_remote)
            .finish()
    }
}

/// `[A-Za-z0-9._-]{1,64}`.
pub(crate) fn is_plain_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

fn parse_bool(name: &str, v: &str) -> Result<bool> {
    match v {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => bail!("{name} must be 1, true, 0 or false"),
    }
}

fn valid_api_version(v: &str) -> bool {
    let Some(minor) = v.strip_prefix("v0.0.") else {
        return false;
    };
    !minor.is_empty()
        && minor.len() <= 6
        && minor.bytes().all(|b| b.is_ascii_digit())
        && minor
            .parse::<u32>()
            .map(|n| n >= MIN_API_MINOR)
            .unwrap_or(false)
}

/// `localhost` or a loopback IP literal.
fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(a) => IpAddr::V4(*a).is_loopback(),
        url::Host::Ipv6(a) => IpAddr::V6(*a).is_loopback(),
    }
}

/// Whether `origin` is plain http to this machine. A proxy cannot reach that
/// endpoint as meant, and would be handed the token in the clear.
pub(crate) fn is_loopback_http(origin: &str) -> bool {
    url::Url::parse(origin)
        .is_ok_and(|u| u.scheme() == "http" && u.host().is_some_and(|h| is_loopback_host(&h)))
}

/// Checks the endpoint is an origin and returns it without a trailing slash.
/// The error never repeats the value, which may carry a password.
fn parse_origin(raw: &str, allow_http: bool) -> Result<String> {
    let url = url::Url::parse(raw).map_err(|_| anyhow!("HELION_SLURM_URL is not a valid URL"))?;
    let https = match url.scheme() {
        "https" => true,
        "http" => false,
        _ => bail!("HELION_SLURM_URL scheme must be http or https"),
    };
    if !url.username().is_empty() || url.password().is_some() {
        bail!("HELION_SLURM_URL must not carry user information");
    }
    if url.path() != "/" && !url.path().is_empty() {
        bail!("HELION_SLURM_URL must be an origin with no path");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("HELION_SLURM_URL must carry no query or fragment");
    }
    let Some(host) = url.host() else {
        bail!("HELION_SLURM_URL has no host");
    };
    if !https && !allow_http && !is_loopback_host(&host) {
        bail!("HELION_SLURM_URL uses plain http; set HELION_SLURM_ALLOW_HTTP=1 or use https");
    }
    let mut origin = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    Ok(origin)
}

impl SlurmConfig {
    /// Reads the process environment. `Ok(None)` when `HELION_SLURM_URL` is
    /// unset or empty (no Slurm backend).
    pub fn from_env() -> Result<Option<SlurmConfig>> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    /// Like [`Self::from_env`] over any lookup, so a caller can supply values
    /// without touching the process environment. An empty value counts as unset.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Option<SlurmConfig>> {
        let get = |k: &str| lookup(k).filter(|v| !v.is_empty());
        let Some(raw_url) = get("HELION_SLURM_URL") else {
            return Ok(None);
        };

        let allow_http = match get("HELION_SLURM_ALLOW_HTTP") {
            Some(v) => parse_bool("HELION_SLURM_ALLOW_HTTP", &v)?,
            None => false,
        };
        let url = parse_origin(&raw_url, allow_http)?;

        let api_version = get("HELION_SLURM_API_VERSION").ok_or_else(|| {
            anyhow!("HELION_SLURM_API_VERSION is required when HELION_SLURM_URL is set")
        })?;
        if !valid_api_version(&api_version) {
            bail!("HELION_SLURM_API_VERSION must look like v0.0.{MIN_API_MINOR} or later");
        }

        let user =
            get("HELION_SLURM_USER").ok_or_else(|| anyhow!("HELION_SLURM_USER is required"))?;
        if !is_plain_name(&user) {
            bail!("HELION_SLURM_USER must be 1-64 bytes of [A-Za-z0-9._-]");
        }

        let token = match (get("HELION_SLURM_TOKEN_FILE"), get("HELION_SLURM_TOKEN")) {
            (Some(f), None) => TokenSource::File(PathBuf::from(f)),
            (None, Some(t)) => TokenSource::Inline(t),
            (Some(_), Some(_)) => {
                bail!("set only one of HELION_SLURM_TOKEN_FILE and HELION_SLURM_TOKEN")
            }
            (None, None) => {
                bail!("one of HELION_SLURM_TOKEN_FILE and HELION_SLURM_TOKEN is required")
            }
        };

        let backend_name = get("HELION_SLURM_BACKEND_NAME").unwrap_or_else(|| "slurm".to_string());
        helion_scheduler::backend::validate_backend_name(&backend_name)
            .map_err(|e| anyhow!("HELION_SLURM_BACKEND_NAME: {e}"))?;

        let partition = match get("HELION_SLURM_PARTITION") {
            Some(p) if is_plain_name(&p) => Some(p),
            Some(_) => bail!("HELION_SLURM_PARTITION must be 1-64 bytes of [A-Za-z0-9._-]"),
            None => None,
        };

        let accounting = match get("HELION_SLURM_ACCOUNTING") {
            Some(v) => parse_bool("HELION_SLURM_ACCOUNTING", &v)?,
            None => false,
        };

        let work_dir = get("HELION_SLURM_WORK_DIR")
            .ok_or_else(|| anyhow!("HELION_SLURM_WORK_DIR is required"))?;
        if work_dir.contains('\0') || !std::path::Path::new(&work_dir).is_absolute() {
            bail!("HELION_SLURM_WORK_DIR must be an absolute path");
        }

        let max_in_flight = match get("HELION_SLURM_MAX_IN_FLIGHT") {
            Some(v) => v.parse::<usize>().map_err(|_| {
                anyhow!("HELION_SLURM_MAX_IN_FLIGHT must be a non-negative integer")
            })?,
            None => 0,
        };

        let ca_file = get("HELION_SLURM_CA_FILE").map(PathBuf::from);

        let abs_path = |name: &str| -> Result<Option<PathBuf>> {
            match get(name) {
                None => Ok(None),
                Some(v) => {
                    if v.contains('\0') || !std::path::Path::new(&v).is_absolute() {
                        bail!("{name} must be an absolute path");
                    }
                    Ok(Some(PathBuf::from(v)))
                }
            }
        };
        let stage_dir = abs_path("HELION_SLURM_STAGE_DIR")?;
        let stage_dir_remote = abs_path("HELION_SLURM_STAGE_DIR_REMOTE")?;
        if stage_dir.is_none() && stage_dir_remote.is_some() {
            bail!("HELION_SLURM_STAGE_DIR_REMOTE needs HELION_SLURM_STAGE_DIR");
        }

        Ok(Some(SlurmConfig {
            url,
            api_version,
            user,
            token,
            backend_name,
            partition,
            accounting,
            work_dir,
            max_in_flight,
            ca_file,
            stage_dir,
            stage_dir_remote,
        }))
    }
}
