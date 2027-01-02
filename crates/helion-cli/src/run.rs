//! `helion-run <command> [args...]`: submits one job and prints its ID and
//! initial status. There is no flag parsing: every argument belongs to the
//! job.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::rngs::OsRng;
use rand::RngCore as _;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};

use crate::tls::{user_agent, ClientSpec, EnvProxy, Pqc};
use crate::{decode_first, error_chain, no_proxy, Deps};

/// Go's default transport has a 30 s dial and a 10 s TLS handshake limit;
/// without one, a server that accepts and never completes the TLS handshake
/// hangs the program.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize)]
struct SubmitRequest<'a> {
    id: &'a str,
    command: &'a str,
    args: &'a [String],
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct JobResponse {
    id: String,
    status: String,
    error: String,
}

/// The whole program; returns the exit code (0 submitted, 1 otherwise).
pub async fn run(args: &[OsString], deps: &mut Deps<'_>) -> i32 {
    match submit(args, deps).await {
        Ok(line) => {
            let _ = writeln!(deps.stdout, "{line}");
            0
        }
        Err(message) => {
            let _ = writeln!(deps.stderr, "helion-run: {message}");
            1
        }
    }
}

async fn submit(args: &[OsString], deps: &mut Deps<'_>) -> Result<String, String> {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some((command, rest)) = args.split_first() else {
        return Err("usage: helion-run <command> [args...]\n  \
                    HELION_COORDINATOR must be set to the coordinator HTTP address"
            .into());
    };

    let coordinator = (deps.env)("HELION_COORDINATOR");
    if coordinator.is_empty() {
        return Err("HELION_COORDINATOR environment variable is not set".into());
    }
    let pqc = Pqc::from_env(deps.env)?;
    // A caller retrying after a network failure sets HELION_JOB_ID, so the
    // coordinator answers 409 instead of creating a second job.
    let mut job_id = (deps.env)("HELION_JOB_ID");
    if job_id.is_empty() {
        job_id = generate_id(deps.stderr);
    }
    let body = serde_json::to_vec(&SubmitRequest {
        id: &job_id,
        command,
        args: rest,
    })
    .map_err(|e| format!("marshal request: {e}"))?;

    let url = format!("{}/jobs", coordinator.trim_end_matches('/'));
    let parsed = reqwest::Url::parse(&url).map_err(|e| format!("build request: {e}"))?;
    let https = parsed.scheme() == "https";
    let ca_file = (deps.env)("HELION_CA_FILE");
    pqc.check_strict(https, false, !ca_file.is_empty())?;
    let ca_pem = if https && !ca_file.is_empty() {
        Some(
            (deps.read_file)(Path::new(&ca_file))
                .map_err(|e| format!("read HELION_CA_FILE: {e}"))?,
        )
    } else {
        None
    };
    let has_ca = ca_pem.is_some();
    let proxy = env_proxy(deps.env, &url, &parsed)?;
    let client = (deps.new_client)(&ClientSpec {
        ca_pem,
        insecure_skip_verify: false,
        pqc,
        versions: rustls::DEFAULT_VERSIONS,
        proxy,
        connect_timeout: Some(CONNECT_TIMEOUT),
        user_agent: user_agent("run"),
    })
    .map_err(|e| match has_ca {
        true => format!("HELION_CA_FILE: {e}"),
        false => format!("build HTTP client: {e}"),
    })?;

    let mut request = client
        .post(parsed)
        .header(CONTENT_TYPE, "application/json")
        .body(body);
    let token = (deps.env)("HELION_TOKEN");
    if !token.is_empty() {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("POST {url}: {}", error_chain(&e)))?;
    let status = response.status();
    let code = status.as_u16();
    if status.is_redirection() {
        return Err(format!(
            "coordinator returned HTTP {code}: redirects are not followed"
        ));
    }
    let decode_error = |e: String| format!("decode response (HTTP {code}): {e}");
    let bytes = response
        .bytes()
        .await
        .map_err(|e| decode_error(error_chain(&e)))?;
    let job: JobResponse = decode_first(&bytes).map_err(decode_error)?;
    if code != 201 {
        return Err(format!("coordinator returned HTTP {code}: {}", job.error));
    }
    Ok(format!("job_id={} status={}", job.id, job.status))
}

/// The proxy Go's `http.ProxyFromEnvironment` picks for `url`: `HTTP_PROXY`
/// or `HTTPS_PROXY` by scheme, never `ALL_PROXY` or a system setting, and none
/// for the local host. A value that cannot be used is an error, so the request
/// and its token never go out directly instead.
fn env_proxy(
    env: &dyn Fn(&str) -> String,
    written: &str,
    url: &reqwest::Url,
) -> Result<Option<EnvProxy>, String> {
    let (https, names) = match url.scheme() {
        "https" => (true, ["HTTPS_PROXY", "https_proxy"]),
        "http" => (false, ["HTTP_PROXY", "http_proxy"]),
        _ => return Ok(None),
    };
    if is_loopback(url) {
        return Ok(None);
    }
    let first = |names: [&'static str; 2]| {
        names
            .into_iter()
            .map(|name| (name, env(name)))
            .find(|(_, value)| !value.is_empty())
    };
    let Some((name, value)) = first(names) else {
        return Ok(None);
    };
    // In CGI, `HTTP_PROXY` can come from a request's `Proxy` header.
    if !https && !env("REQUEST_METHOD").is_empty() {
        return Err(format!("refusing to use {name} in a CGI environment"));
    }
    // The value is not printed: it may hold a password.
    let proxy =
        proxy_url(&value).ok_or_else(|| format!("{name} is not an http or https proxy URL"))?;
    if first(["NO_PROXY", "no_proxy"])
        .is_some_and(|(_, list)| no_proxy::excludes(&list, written, url))
    {
        return Ok(None);
    }
    Ok(Some(EnvProxy { https, url: proxy }))
}

/// An `http` or `https` proxy address; one without a scheme is `http`.
fn proxy_url(value: &str) -> Option<reqwest::Url> {
    let text = match value.contains("://") {
        true => value.to_string(),
        false => format!("http://{value}"),
    };
    reqwest::Url::parse(&text)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
}

/// A proxy is never used to reach the local host.
fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// `job-<unix seconds>-<4 hex>`: sortable by time. Without randomness the
/// suffix is `0000` and a warning is printed rather than the program stopping.
pub fn generate_id(stderr: &mut dyn Write) -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut bytes = [0u8; 2];
    if let Err(err) = OsRng.try_fill_bytes(&mut bytes) {
        let _ = writeln!(
            stderr,
            "helion-run: warning: crypto/rand unavailable, ID entropy reduced: {err}"
        );
        return format!("job-{seconds}-0000");
    }
    format!("job-{seconds}-{:02x}{:02x}", bytes[0], bytes[1])
}
