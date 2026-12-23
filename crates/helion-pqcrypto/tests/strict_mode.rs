//! `HELION_PQC_REQUIRED` strict mode: the value parser, the environment read,
//! and the refusal of rustls configurations that offer no ML-KEM hybrid group.
//!
//! The tests of one binary share a process and run in parallel, so two kinds of
//! process-wide state each have a single owner here.
//! `pqc_required_is_read_from_the_environment` is the only test that sets or
//! removes the variable, so no other test can change it under its reads.
//! `classical_process_default_refuses_every_product_config` is the only test
//! that touches the process-default `CryptoProvider`, which can be installed
//! once: every other test builds its configs from an explicit provider.

use helion_pqcrypto::ca::{self, CA, TLS13_ONLY};
use helion_pqcrypto::cosign_tls::CosignPolicy;
use helion_pqcrypto::strict::{
    enforce_client_config, enforce_process_default, enforce_provider, enforce_server_config,
    parse_pqc_required, pqc_required_from_env, PQC_REQUIRED_ENV,
};
use helion_pqcrypto::{node_tls, tls_kx, Error};
use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use std::ffi::OsString;
use std::sync::Arc;

/// Builds a fresh provider, since each config takes its own.
type Provider = fn() -> CryptoProvider;

/// A provider with no ML-KEM group: the three groups ring offers.
fn classical() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1],
        ..default_provider()
    }
}

fn server_config(p: CryptoProvider) -> ServerConfig {
    ServerConfig::builder_with_provider(Arc::new(p))
        .with_protocol_versions(TLS13_ONLY)
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(rustls::server::ResolvesServerCertUsingSni::new()))
}

fn client_config(p: CryptoProvider) -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(p))
        .with_protocol_versions(TLS13_ONLY)
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth()
}

/// A value that is not valid Unicode.
#[cfg(unix)]
fn non_unicode() -> OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(b"\xff").to_os_string()
}

/// A value that is not valid Unicode: an unpaired surrogate.
#[cfg(windows)]
fn non_unicode() -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(&[0xD800])
}

#[test]
fn parse_pqc_required_table() {
    let off = [
        None,
        Some(""),
        Some("0"),
        Some("false"),
        Some("off"),
        Some(" OFF "),
    ];
    for value in off {
        assert!(
            matches!(parse_pqc_required(value), Ok(false)),
            "{value:?} must read as off"
        );
    }
    for value in ["1", "true", "on", " TRUE "] {
        assert!(
            matches!(parse_pqc_required(Some(value)), Ok(true)),
            "{value:?} must read as on"
        );
    }
    for value in ["maybe", "yes", "2"] {
        assert!(
            matches!(parse_pqc_required(Some(value)), Err(Error::InvalidInput(_))),
            "{value:?} must be refused"
        );
    }
}

#[test]
fn pqc_required_is_read_from_the_environment() {
    std::env::remove_var(PQC_REQUIRED_ENV);
    assert!(matches!(pqc_required_from_env(), Ok(false)), "unset");

    std::env::set_var(PQC_REQUIRED_ENV, "1");
    assert!(matches!(pqc_required_from_env(), Ok(true)), "1");

    std::env::set_var(PQC_REQUIRED_ENV, "0");
    assert!(matches!(pqc_required_from_env(), Ok(false)), "0");

    std::env::set_var(PQC_REQUIRED_ENV, "maybe");
    assert!(
        matches!(pqc_required_from_env(), Err(Error::InvalidInput(_))),
        "maybe"
    );

    std::env::set_var(PQC_REQUIRED_ENV, non_unicode());
    assert!(
        matches!(pqc_required_from_env(), Err(Error::InvalidInput(_))),
        "a non-Unicode value must not read as unset"
    );

    std::env::remove_var(PQC_REQUIRED_ENV);
}

#[test]
fn strict_mode_accepts_both_hybrid_providers() {
    let providers: [(Provider, &str); 2] = [
        (ca::hybrid_provider, "X25519MLKEM768"),
        (tls_kx::hybrid_provider_1024, "SecP384r1MLKEM1024"),
    ];
    for (provider, first_group) in providers {
        for posture in [
            enforce_provider("p", true, &provider()),
            enforce_server_config("srv", true, &server_config(provider())),
            enforce_client_config("cli", true, &client_config(provider())),
        ] {
            let posture = posture.expect(first_group);
            assert!(posture.offers_hybrid, "{first_group}");
            assert_eq!(posture.first_group, first_group);
        }
    }
}

#[test]
fn strict_mode_refuses_a_classical_server_config() {
    let cfg = server_config(classical());
    match enforce_server_config("srv", true, &cfg) {
        Err(Error::PqcRequired(m)) => {
            assert!(m.contains("srv"), "{m}");
            assert!(m.contains("first group: X25519"), "{m}");
        }
        other => panic!("expected PqcRequired, got {other:?}"),
    }
    let posture = enforce_server_config("srv", false, &cfg).unwrap();
    assert!(!posture.offers_hybrid);

    let empty = CryptoProvider {
        kx_groups: Vec::new(),
        ..classical()
    };
    assert!(matches!(
        enforce_provider("empty", true, &empty),
        Err(Error::PqcRequired(_))
    ));
}

#[test]
fn strict_mode_refuses_a_classical_client_config() {
    let cfg = client_config(classical());
    match enforce_client_config("cli", true, &cfg) {
        Err(Error::PqcRequired(m)) => {
            assert!(m.contains("cli"), "{m}");
            assert!(m.contains("first group: X25519"), "{m}");
        }
        other => panic!("expected PqcRequired, got {other:?}"),
    }
    let posture = enforce_client_config("cli", false, &cfg).unwrap();
    assert!(!posture.offers_hybrid);
}

#[test]
fn classical_process_default_refuses_every_product_config() {
    classical()
        .install_default()
        .expect("first install in this binary");

    let ca = CA::new(None).unwrap();
    let issued = ca.issue_node_cert("coordinator-test", &[]).unwrap();
    let (cert, key) = (issued.cert_pem.as_str(), issued.key_pem.as_str());
    let policy = CosignPolicy::default();

    let rest = ca
        .server_tls_config_with_client_auth(cert, key, false)
        .unwrap();
    let listener =
        node_tls::node_listener_config(ca.cert_pem(), cert, key, "coordinator-test", &policy)
            .unwrap();
    for (label, cfg) in [("rest", rest), ("node listener", listener)] {
        let result = enforce_server_config(label, true, &cfg);
        assert!(
            matches!(result, Err(Error::PqcRequired(_))),
            "{label}: {result:?}"
        );
    }

    let outbound = ca::tls13_client_config(ca.cert_pem(), None, &policy).unwrap();
    let dial = node_tls::coordinator_dial_config(ca.cert_pem(), cert, key, &policy).unwrap();
    for (label, cfg) in [("outbound", outbound), ("coordinator dial", dial)] {
        let result = enforce_client_config(label, true, &cfg);
        assert!(
            matches!(result, Err(Error::PqcRequired(_))),
            "{label}: {result:?}"
        );
    }

    assert!(matches!(
        enforce_process_default("p", true),
        Err(Error::PqcRequired(_))
    ));
    let posture = enforce_process_default("p", false).unwrap();
    assert!(!posture.offers_hybrid);
}
