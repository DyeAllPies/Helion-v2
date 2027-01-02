//! Regression guard: every rustls config Helion builds for its own links offers
//! TLS 1.3 only. A TLS 1.2-only peer is refused with a protocol-version alert,
//! a TLS 1.3 peer lands on `X25519MLKEM768`, and no plain TLS builder returns.
//! TLS 1.2 is refused because hybrid ML-KEM exists only in TLS 1.3.

use helion_pqcrypto::ca::{ensure_crypto_provider, tls13_client_config, CA};
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::node_tls::{coordinator_dial_config, node_listener_config};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{
    AlertDescription, ClientConfig, ClientConnection, Connection, Error, NamedGroup,
    PeerIncompatible, ProtocolVersion, ServerConfig, ServerConnection,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const COORDINATOR: &str = "coordinator-test";
const NODE: &str = "node-test";

/// One CA with a coordinator and a node identity, so that in every refusal case
/// the certificates are valid and only the protocol version can fail.
struct Pki {
    ca: CA,
    ca_pem: String,
    coordinator: (String, String),
    node: (String, String),
}

fn pki() -> Pki {
    ensure_crypto_provider();
    let ca = CA::new(None).unwrap();
    let s = ca.issue_node_cert(COORDINATOR, &[]).unwrap();
    let n = ca.issue_node_cert(NODE, &[]).unwrap();
    let ca_pem = ca.cert_pem().to_string();
    Pki {
        ca,
        ca_pem,
        coordinator: (s.cert_pem.to_string(), s.key_pem.to_string()),
        node: (n.cert_pem.to_string(), n.key_pem.to_string()),
    }
}

// The configs under test.

fn coordinator_listener(p: &Pki) -> ServerConfig {
    let (cert, key) = &p.coordinator;
    p.ca.server_tls_config_with_client_auth(cert, key, false)
        .unwrap()
}

fn client_cert_server(p: &Pki) -> ServerConfig {
    let (cert, key) = &p.coordinator;
    p.ca.server_tls_config(cert, key).unwrap()
}

fn node_listener(p: &Pki) -> ServerConfig {
    let (cert, key) = &p.node;
    node_listener_config(&p.ca_pem, cert, key, COORDINATOR, &CosignPolicy::default()).unwrap()
}

fn node_tls_client(p: &Pki) -> ClientConfig {
    let (cert, key) = &p.node;
    p.ca.node_tls_config(cert, key).unwrap()
}

fn node_coordinator_client(p: &Pki) -> ClientConfig {
    let (cert, key) = &p.node;
    tls13_client_config(&p.ca_pem, Some((cert, key)), &CosignPolicy::default()).unwrap()
}

fn bootstrap_client(p: &Pki) -> ClientConfig {
    tls13_client_config(&p.ca_pem, None, &CosignPolicy::default()).unwrap()
}

fn coordinator_dialler(p: &Pki) -> ClientConfig {
    let (cert, key) = &p.coordinator;
    coordinator_dial_config(&p.ca_pem, cert, key, &CosignPolicy::default()).unwrap()
}

// The TLS 1.2-only peers.

fn chain(pem_str: &str) -> Vec<CertificateDer<'static>> {
    pem::parse_many(pem_str)
        .unwrap()
        .iter()
        .map(|p| CertificateDer::from(p.contents().to_vec()))
        .collect()
}

fn private_key(pem_str: &str) -> PrivateKeyDer<'static> {
    let obj = pem::parse(pem_str).unwrap();
    PrivateKeyDer::from(PrivatePkcs8KeyDer::from(obj.contents().to_vec()))
}

fn tls12_client(p: &Pki, identity: Option<&(String, String)>) -> ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(p.ca.cert_der().clone()).unwrap();
    let builder = ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
        .with_root_certificates(roots);
    match identity {
        Some((cert, key)) => builder
            .with_client_auth_cert(chain(cert), private_key(key))
            .unwrap(),
        None => builder.with_no_client_auth(),
    }
}

fn tls12_server(identity: &(String, String)) -> ServerConfig {
    let (cert, key) = identity;
    ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
        .with_no_client_auth()
        .with_single_cert(chain(cert), private_key(key))
        .unwrap()
}

// Handshake drivers.

fn connect(
    client: ClientConfig,
    server: ServerConfig,
    server_name: &'static str,
) -> (Connection, Connection) {
    let name = ServerName::try_from(server_name).unwrap();
    let client = ClientConnection::new(Arc::new(client), name).unwrap();
    let server = ServerConnection::new(Arc::new(server)).unwrap();
    (client.into(), server.into())
}

/// Delivers everything `from` has queued to `to`, returning `to`'s first error.
fn pump(from: &mut Connection, to: &mut Connection) -> Result<(), Error> {
    let mut buf = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut buf).unwrap();
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        to.read_tls(&mut rd).unwrap();
        to.process_new_packets()?;
    }
    Ok(())
}

/// The server rejects the client's first flight, and the client receives the
/// alert. Holds whichever side is the TLS 1.2-only one.
fn assert_refused(client: ClientConfig, server: ServerConfig, server_name: &'static str) {
    let (mut client, mut server) = connect(client, server, server_name);
    assert_eq!(
        pump(&mut client, &mut server),
        Err(Error::PeerIncompatible(
            PeerIncompatible::Tls12NotOfferedOrEnabled
        ))
    );
    assert_eq!(
        pump(&mut server, &mut client),
        Err(Error::AlertReceived(AlertDescription::ProtocolVersion))
    );
}

/// The handshake completes, on TLS 1.3 and the hybrid group on both sides.
fn assert_tls13_hybrid(client: ClientConfig, server: ServerConfig, server_name: &'static str) {
    let (mut client, mut server) = connect(client, server, server_name);
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            break;
        }
        pump(&mut client, &mut server).unwrap();
        pump(&mut server, &mut client).unwrap();
    }
    for conn in [&client, &server] {
        assert!(!conn.is_handshaking(), "handshake did not complete");
        assert_eq!(conn.protocol_version(), Some(ProtocolVersion::TLSv1_3));
        assert_eq!(
            conn.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::X25519MLKEM768
        );
    }
}

// TLS 1.2-only clients against Helion servers.

#[test]
fn coordinator_listener_config_refuses_tls12() {
    let p = pki();
    assert_refused(
        tls12_client(&p, None),
        coordinator_listener(&p),
        COORDINATOR,
    );
}

#[test]
fn server_config_requiring_client_cert_refuses_tls12() {
    let p = pki();
    assert_refused(
        tls12_client(&p, Some(&p.node)),
        client_cert_server(&p),
        COORDINATOR,
    );
}

#[test]
fn node_listener_config_refuses_tls12() {
    let p = pki();
    assert_refused(
        tls12_client(&p, Some(&p.coordinator)),
        node_listener(&p),
        NODE,
    );
}

// Helion clients against TLS 1.2-only servers.

#[test]
fn node_tls_config_refuses_tls12_server() {
    let p = pki();
    assert_refused(
        node_tls_client(&p),
        tls12_server(&p.coordinator),
        COORDINATOR,
    );
}

#[test]
fn node_coordinator_client_refuses_tls12_server() {
    let p = pki();
    assert_refused(
        node_coordinator_client(&p),
        tls12_server(&p.coordinator),
        COORDINATOR,
    );
}

#[test]
fn bootstrap_client_refuses_tls12_server() {
    let p = pki();
    assert_refused(
        bootstrap_client(&p),
        tls12_server(&p.coordinator),
        COORDINATOR,
    );
}

#[test]
fn coordinator_dial_config_refuses_tls12_server() {
    let p = pki();
    assert_refused(coordinator_dialler(&p), tls12_server(&p.node), NODE);
}

// TLS 1.3 peers.

#[test]
fn node_client_handshakes_with_coordinator_listener() {
    let p = pki();
    assert_tls13_hybrid(
        node_coordinator_client(&p),
        coordinator_listener(&p),
        COORDINATOR,
    );
}

#[test]
fn bootstrap_client_handshakes_with_coordinator_listener() {
    let p = pki();
    assert_tls13_hybrid(bootstrap_client(&p), coordinator_listener(&p), COORDINATOR);
}

#[test]
fn node_tls_config_handshakes_with_server_config() {
    let p = pki();
    assert_tls13_hybrid(node_tls_client(&p), client_cert_server(&p), COORDINATOR);
}

#[test]
fn coordinator_dial_handshakes_with_node_listener() {
    let p = pki();
    assert_tls13_hybrid(coordinator_dialler(&p), node_listener(&p), NODE);
}

// Source scan.

/// Ways of naming a rustls (or wrapper) config that may offer TLS 1.2. A guard
/// over these forms only, not a proof that no other form exists.
const PLAIN_TLS_FORMS: &[&str] = &[
    "ServerConfig::builder()",
    "ClientConfig::builder()",
    "Config::builder_with_provider(",
    "Config::builder_with_details(",
    "with_safe_default_protocol_versions",
    "ServerTlsConfig",
    "ClientTlsConfig",
    "RustlsConfig::from_pem",
    "RustlsConfig::from_der",
    "version::TLS12",
    "ALL_VERSIONS",
    "DEFAULT_VERSIONS",
];

/// Third-party clients (not Helion's own links) keep TLS 1.2 on purpose. The
/// one builder there for Helion's own links is fixed to TLS 1.3.
const ALLOWED: &str = "helion-pqcrypto/src/outbound.rs";

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The 1-based numbers of the lines in `text` that name a plain TLS form,
/// outside comments and test modules. Test modules are skipped because their
/// fake peers need groups and versions the production configs refuse.
///
/// A test module is a column-0 `#[cfg(test)]` directly above a column-0
/// `mod ... {`. It is skipped only when the first non-empty, unindented line
/// after that is exactly `}`, up to and including it; otherwise nothing is
/// skipped. The opener is matched as text, so the same two lines inside a raw
/// string or block comment also open a skip.
fn plain_tls_lines(text: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let opens_test_module = lines[i] == "#[cfg(test)]"
            && lines
                .get(i + 1)
                .is_some_and(|l| l.starts_with("mod ") && l.ends_with('{'));
        if opens_test_module {
            let close = lines[i + 2..]
                .iter()
                .position(|l| !l.is_empty() && !l.starts_with(char::is_whitespace));
            if let Some(end) = close.filter(|&end| lines[i + 2 + end] == "}") {
                i += end + 3;
                continue;
            }
        }
        if !lines[i].trim_start().starts_with("//")
            && PLAIN_TLS_FORMS.iter().any(|form| lines[i].contains(form))
        {
            found.push(i + 1);
        }
        i += 1;
    }
    found
}

#[test]
fn the_scan_skips_test_modules_only() {
    let inside = "#[cfg(test)]\nmod tests {\n    ServerConfig::builder();\n}\n";
    assert_eq!(plain_tls_lines(inside), Vec::<usize>::new());

    let around = "ServerConfig::builder();\n\
                  #[cfg(test)]\n\
                  mod tests {\n    \
                  ServerConfig::builder();\n\
                  }\n\
                  ClientConfig::builder();\n";
    assert_eq!(plain_tls_lines(around), [1, 6]);

    let function = "#[cfg(test)]\nfn fake() {\n    ServerConfig::builder();\n}\n";
    assert_eq!(plain_tls_lines(function), [3]);

    let unclosed = "#[cfg(test)]\nmod tests {\n    ServerConfig::builder();\n    }\n";
    assert_eq!(plain_tls_lines(unclosed), [3]);

    let commented_close = "#[cfg(test)]\n\
                           mod tests {\n    \
                           ServerConfig::builder();\n\
                           } // mod tests\n\
                           fn production() {\n    \
                           ClientConfig::builder();\n\
                           }\n";
    assert_eq!(plain_tls_lines(commented_close), [3, 6]);

    let column_0_text = "#[cfg(test)]\nmod tests {\n    ServerConfig::builder();\nraw\n}\n";
    assert_eq!(plain_tls_lines(column_0_text), [3]);

    let indented = "    #[cfg(test)]\nmod tests {\n    ServerConfig::builder();\n}\n";
    assert_eq!(plain_tls_lines(indented), [3]);
}

#[test]
fn no_plain_tls_builder_returns() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }

    // An empty or misrooted walk must not pass.
    for expected in [
        "helion-pqcrypto/src/ca.rs",
        "helion-coordinator/src/main.rs",
        "helion-node/src/main.rs",
    ] {
        assert!(
            files.iter().any(|f| f.ends_with(expected)),
            "the walk did not visit {expected}"
        );
    }

    let mut offenders = Vec::new();
    for file in files.iter().filter(|f| !f.ends_with(ALLOWED)) {
        let text = std::fs::read_to_string(file).unwrap();
        for line in plain_tls_lines(&text) {
            offenders.push(format!("{}:{line}", file.display()));
        }
    }
    assert!(offenders.is_empty(), "plain TLS builders: {offenders:?}");
}
