//! Fakes for the programs' side effects, and local HTTP and TLS servers.
#![allow(dead_code)] // Each test binary uses its own subset.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use axum_server::Handle;
use helion_cli::tls::{self, ClientSpec};
use helion_cli::{issue, run, Deps};
use helion_pqcrypto::CA;

pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// A program's environment and files, held in memory.
#[derive(Default)]
pub struct Fake {
    pub env: HashMap<&'static str, String>,
    pub files: RefCell<HashMap<String, Vec<u8>>>,
    pub write_fails: bool,
    /// Record what the program asked for, then hand it a plain client.
    pub plain_client: bool,
    /// Replaces the connect limit the program asked for, so a test of an
    /// unreachable address ends soon.
    pub connect_limit: Option<std::time::Duration>,
    /// Use the real file system for writes.
    pub real_writes: bool,
    pub clients: RefCell<Vec<ClientSpec>>,
}

impl Fake {
    pub fn new(env: &[(&'static str, &str)]) -> Self {
        Fake {
            env: env.iter().map(|(k, v)| (*k, v.to_string())).collect(),
            ..Fake::default()
        }
    }

    /// The environment `helion-issue-op-cert` needs to reach `url`.
    pub fn admin(url: &str) -> Self {
        Fake::new(&[("HELION_COORDINATOR", url), ("HELION_TOKEN", "admin-tok")])
    }

    pub fn file(&self, path: &str, bytes: &[u8]) {
        self.files
            .borrow_mut()
            .insert(path.to_string(), bytes.to_vec());
    }

    pub fn written(&self, path: &str) -> Option<Vec<u8>> {
        self.files.borrow().get(path).cloned()
    }

    pub async fn run(&self, args: &[&str]) -> Outcome {
        self.drive(args, false).await
    }

    pub async fn issue(&self, args: &[&str]) -> Outcome {
        self.drive(args, true).await
    }

    async fn drive(&self, args: &[&str], is_issue: bool) -> Outcome {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let env = |key: &str| self.env.get(key).cloned().unwrap_or_default();
        let read_file = |path: &Path| {
            self.written(&path.to_string_lossy())
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        };
        let write_file = |path: &Path, bytes: &[u8]| {
            if self.write_fails {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else if self.real_writes {
                helion_cli::p12_file::write_p12(path, bytes)
            } else {
                self.file(&path.to_string_lossy(), bytes);
                Ok(())
            }
        };
        let new_client = |spec: &ClientSpec| {
            self.clients.borrow_mut().push(spec.clone());
            if self.plain_client {
                reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .map_err(|e| e.to_string())
            } else {
                let mut spec = spec.clone();
                spec.connect_timeout = self.connect_limit.or(spec.connect_timeout);
                tls::new_client(&spec)
            }
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut deps = Deps {
            env: &env,
            read_file: &read_file,
            write_file: &write_file,
            new_client: &new_client,
            stdout: &mut stdout,
            stderr: &mut stderr,
        };
        let code = if is_issue {
            issue::run(&args, &mut deps).await
        } else {
            run::run(&args, &mut deps).await
        };
        Outcome {
            code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    }
}

#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("JSON request body")
    }
}

pub type Seen = Arc<Mutex<Vec<Request>>>;

/// A server that records each request and answers all of them alike.
pub fn recording_router(status: u16, headers: &[(&str, &str)], body: &str) -> (Router, Seen) {
    let seen: Seen = Arc::default();
    let record = seen.clone();
    let status = StatusCode::from_u16(status).unwrap();
    let mut reply_headers = HeaderMap::new();
    for (name, value) in headers {
        reply_headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    let body = body.to_string();
    let router = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, request: Bytes| {
            record.lock().unwrap().push(Request {
                method,
                path: uri.path().to_string(),
                headers,
                body: request.to_vec(),
            });
            let reply = (status, reply_headers.clone(), body.clone());
            async move { reply }
        },
    );
    (router, seen)
}

pub async fn serve_http(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

pub async fn server(status: u16, body: &str) -> (String, Seen) {
    let (router, seen) = recording_router(status, &[], body);
    (serve_http(router).await, seen)
}

pub async fn serve_tls(router: Router, config: rustls::ServerConfig) -> String {
    let handle = Handle::<SocketAddr>::new();
    let server = axum_server::bind_rustls(
        "127.0.0.1:0".parse().unwrap(),
        RustlsConfig::from_config(Arc::new(config)),
    )
    .handle(handle.clone());
    tokio::spawn(async move { server.serve(router.into_make_service()).await.unwrap() });
    let addr = handle.listening().await.expect("TLS server listens");
    format!("https://localhost:{}", addr.port())
}

/// The coordinator's own REST TLS configuration under `ca`.
pub fn coordinator_tls(ca: &CA) -> rustls::ServerConfig {
    let leaf = ca.issue_node_cert("localhost", &[]).unwrap();
    ca.server_tls_config_with_client_auth(&leaf.cert_pem, &leaf.key_pem, false)
        .unwrap()
}

/// A server limited to TLS 1.2, with a certificate under `ca`.
pub fn tls12_only(ca: &CA) -> rustls::ServerConfig {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    helion_pqcrypto::ca::ensure_crypto_provider();
    let leaf = ca.issue_node_cert("localhost", &[]).unwrap();
    let cert = CertificateDer::from(pem::parse(&leaf.cert_pem).unwrap().into_contents());
    let key = PrivateKeyDer::try_from(pem::parse(&leaf.key_pem).unwrap().into_contents()).unwrap();
    rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap()
}

pub fn new_ca() -> CA {
    helion_pqcrypto::ca::ensure_crypto_provider();
    CA::new(None).unwrap()
}

/// A good issuance reply carrying `p12`.
pub fn issued_reply(p12: &[u8]) -> String {
    use base64::Engine as _;
    serde_json::json!({
        "common_name": "alice@ops",
        "serial_hex": "deadbeef",
        "fingerprint_hex": "abc123",
        "not_before": "2026-04-20T00:00:00Z",
        "not_after": "2026-07-19T00:00:00Z",
        "p12_base64": base64::engine::general_purpose::STANDARD.encode(p12),
        "audit_notice": "(audit: operator_cert_issued)",
    })
    .to_string()
}

pub const JOB_REPLY: &str = r#"{"id":"id","status":"pending"}"#;
