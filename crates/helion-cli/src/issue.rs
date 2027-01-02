//! `helion-issue-op-cert`: asks the coordinator to mint an operator client
//! certificate (`POST /admin/operator-certs`) and writes its PKCS#12 bundle.
//! The returned PEM and key are discarded. Exit codes: 0 issued, 1 usage,
//! 2 coordinator error, 3 the P12 could not be written.

use std::ffi::OsString;
use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use rustls::SupportedProtocolVersion;
use serde::{Deserialize, Serialize};

use crate::flags::{self, FlagError, Flags};
use crate::tls::{user_agent, ClientSpec, Pqc};
use crate::{decode_first, error_chain, Deps};

/// The coordinator's REST listener speaks TLS 1.3 only.
static VERSIONS: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];

#[derive(Serialize)]
struct IssueRequest<'a> {
    common_name: &'a str,
    #[serde(skip_serializing_if = "is_zero")]
    ttl_days: i64,
    p12_password: &'a str,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct IssueResponse {
    common_name: String,
    serial_hex: String,
    fingerprint_hex: String,
    not_before: String,
    not_after: String,
    p12_base64: String,
    audit_notice: String,
}

/// The values that must not reach the terminal, even when a server or an
/// error repeats them.
#[derive(Default)]
struct Secrets(Vec<String>);

impl Secrets {
    fn add(&mut self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        self.0.push(secret.to_string());
        if let Ok(quoted) = serde_json::to_string(secret) {
            let escaped = &quoted[1..quoted.len() - 1];
            if escaped != secret {
                self.0.push(escaped.to_string());
            }
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in &self.0 {
            out = out.replace(secret, "***");
        }
        out
    }
}

/// An exit code and the message that goes with it.
type Failure = (i32, String);

/// The whole program; returns the exit code.
pub async fn run(args: &[OsString], deps: &mut Deps<'_>) -> i32 {
    let Some(args) = args.iter().map(|a| a.to_str()).collect::<Option<Vec<_>>>() else {
        let _ = writeln!(
            deps.stderr,
            "helion-issue-op-cert: an argument is not valid UTF-8"
        );
        return 1;
    };
    let flags = match flags::parse(&args) {
        Ok(flags) => flags,
        Err(err) => {
            if let FlagError::Message(message) = err {
                let _ = writeln!(deps.stderr, "{message}");
            }
            let _ = write!(deps.stderr, "{}", flags::usage());
            return 1;
        }
    };
    match issue(&flags, deps).await {
        Ok(()) => 0,
        Err((code, message)) => {
            let _ = writeln!(deps.stderr, "helion-issue-op-cert: {message}");
            code
        }
    }
}

async fn issue(flags: &Flags, deps: &mut Deps<'_>) -> Result<(), Failure> {
    let usage = |message: &str| (1, message.to_string());
    let coordinator = (deps.env)("HELION_COORDINATOR");
    let coordinator = coordinator.trim_end_matches('/');
    if coordinator.is_empty() {
        return Err(usage(
            "HELION_COORDINATOR is required (e.g. https://127.0.0.1:8080)",
        ));
    }
    let token = (deps.env)("HELION_TOKEN");
    if token.is_empty() {
        return Err(usage("HELION_TOKEN is required (admin JWT)"));
    }
    if flags.operator_cn.is_empty() {
        return Err(usage("--operator-cn is required"));
    }
    if flags.out.is_empty() {
        return Err(usage("--out is required (path to write .p12 file)"));
    }
    let mut password = flags.p12_password.clone();
    if !flags.p12_password_file.is_empty() {
        let raw = (deps.read_file)(Path::new(&flags.p12_password_file))
            .map_err(|e| (1, format!("read p12 password file: {e}")))?;
        password = String::from_utf8_lossy(&raw)
            .trim_end_matches(['\r', '\n'])
            .to_string();
    }
    if password.is_empty() {
        return Err(usage(
            "either --p12-password or --p12-password-file is required",
        ));
    }
    let mut secrets = Secrets::default();
    secrets.add(&password);
    secrets.add(&token);

    let body = serde_json::to_vec(&IssueRequest {
        common_name: &flags.operator_cn,
        ttl_days: flags.ttl_days,
        p12_password: &password,
    })
    .map_err(|e| (1, format!("marshal request: {e}")))?;

    let url = format!("{coordinator}/admin/operator-certs");
    let parsed = reqwest::Url::parse(&url);
    let ca_file = (deps.env)("HELION_CA_FILE");
    let pqc = Pqc::from_env(deps.env).map_err(|e| (1, e))?;
    let https = parsed.as_ref().is_ok_and(|u| u.scheme() == "https");
    pqc.check_strict(https, flags.insecure_skip_verify, !ca_file.is_empty())
        .map_err(|e| (1, e))?;

    let mut ca_pem = None;
    if flags.insecure_skip_verify {
        let _ = writeln!(
            deps.stderr,
            "[warn] --insecure-skip-verify: coordinator server cert NOT verified"
        );
    } else if !ca_file.is_empty() {
        ca_pem = Some(
            (deps.read_file)(Path::new(&ca_file))
                .map_err(|e| (1, format!("read HELION_CA_FILE: {e}")))?,
        );
    }
    let has_ca = ca_pem.is_some();
    let client = (deps.new_client)(&ClientSpec {
        ca_pem,
        insecure_skip_verify: flags.insecure_skip_verify,
        pqc,
        versions: VERSIONS,
        proxy: None,
        connect_timeout: None,
        user_agent: user_agent("issue-op-cert"),
    })
    .map_err(|e| match has_ca {
        true => (1, format!("HELION_CA_FILE: {e}")),
        false => (1, format!("build HTTP client: {e}")),
    })?;

    // Go builds a request for a scheme-less name and fails sending it (exit 2),
    // but cannot parse one with a `:` in its first path segment, such as
    // `127.0.0.1:8080` (exit 1).
    let colon_first = coordinator
        .split('/')
        .next()
        .is_some_and(|s| s.contains(':'));
    let parsed = parsed.map_err(|e| match e {
        url::ParseError::RelativeUrlWithoutBase if !colon_first => (
            2,
            "POST /admin/operator-certs: HELION_COORDINATOR has no scheme; \
             start it with http:// or https://"
                .to_string(),
        ),
        e => (1, secrets.redact(&format!("build request: {e}"))),
    })?;
    let transport = |e: reqwest::Error| {
        let message = format!("POST /admin/operator-certs: {}", error_chain(&e));
        (2, secrets.redact(&message))
    };
    let response = client
        .post(parsed)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(body)
        .send()
        .await
        .map_err(transport)?;
    let code = response.status().as_u16();
    if code != 200 {
        let raw = response.bytes().await.unwrap_or_default();
        let from_json = serde_json::from_slice::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_string))
            .filter(|e| !e.is_empty());
        let detail = from_json.unwrap_or_else(|| String::from_utf8_lossy(&raw).into_owned());
        return Err((
            2,
            format!("coordinator {code}: {}", secrets.redact(&detail)),
        ));
    }
    let decode = |message: String| {
        let message = format!("decode response: {message}");
        (2, secrets.redact(&message))
    };
    let raw = response
        .bytes()
        .await
        .map_err(|e| decode(error_chain(&e)))?;
    let issued: IssueResponse = decode_first(&raw).map_err(decode)?;

    let encoded = issued.p12_base64.replace(['\r', '\n'], "");
    let p12 = STANDARD
        .decode(encoded)
        .map_err(|e| (2, secrets.redact(&format!("decode p12_base64: {e}"))))?;
    (deps.write_file)(Path::new(&flags.out), &p12)
        .map_err(|e| (3, format!("write {}: {e}", flags.out)))?;

    let _ = write!(
        deps.stderr,
        "issued operator cert:\n  common_name      {}\n  serial_hex       {}\n  \
         fingerprint_hex  {}\n  not_before       {}\n  not_after        {}\n",
        secrets.redact(&issued.common_name),
        secrets.redact(&issued.serial_hex),
        secrets.redact(&issued.fingerprint_hex),
        secrets.redact(&issued.not_before),
        secrets.redact(&issued.not_after),
    );
    let _ = writeln!(
        deps.stderr,
        "  p12              {} ({} bytes)\n\n{}",
        flags.out,
        p12.len(),
        secrets.redact(&issued.audit_notice),
    );
    Ok(())
}
