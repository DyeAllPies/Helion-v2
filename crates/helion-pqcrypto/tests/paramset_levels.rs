//! `HELION_PQC_KEM` / `HELION_PQC_DSA`: parsing, the TLS provider each KEM level
//! selects, and the ML-DSA level each DSA setting signs with.
//!
//! Tests run in parallel: only `from_env_reads_both_variables` reads or sets the
//! variables, and only `install_default_selects_the_level_once_per_process`
//! installs a process-default provider.

use helion_pqcrypto::ca::CA;
use helion_pqcrypto::cosign::LeafCosign;
use helion_pqcrypto::mldsa::MlDsaKeyPair;
use helion_pqcrypto::paramset::{PqcDsa, PqcKem, PqcParams, DSA_ENV, KEM_ENV};
use helion_pqcrypto::{tls_kx, Error, Result};
use rustls::NamedGroup;
use std::ffi::OsString;
use std::sync::Arc;

const OID_65_CONTENT: [u8; 9] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12];
const OID_87_CONTENT: [u8; 9] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x13];

fn invalid_input<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::InvalidInput(msg)) => msg,
        other => panic!("expected Error::InvalidInput, got {other:?}"),
    }
}

fn params(kem: PqcKem) -> PqcParams {
    PqcParams {
        kem,
        dsa: PqcDsa::MlDsa65,
    }
}

fn group_names(provider: &rustls::crypto::CryptoProvider) -> Vec<NamedGroup> {
    provider.kx_groups.iter().map(|g| g.name()).collect()
}

fn non_unicode() -> OsString {
    #[cfg(windows)]
    {
        std::os::windows::ffi::OsStringExt::from_wide(&[0xD800])
    }
    #[cfg(unix)]
    {
        std::os::unix::ffi::OsStringExt::from_vec(vec![0xff])
    }
}

fn leaf_der(ca: &CA) -> Vec<u8> {
    let issued = ca.issue_node_cert("node-test", &[]).unwrap();
    pem::parse(&issued.cert_pem).unwrap().contents().to_vec()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn defaults_are_768_and_65() {
    for p in [
        PqcParams::default(),
        PqcParams::parse(None, None).unwrap(),
        PqcParams::parse(Some(""), Some("  ")).unwrap(),
    ] {
        assert_eq!(p.kem, PqcKem::MlKem768);
        assert_eq!(p.dsa, PqcDsa::MlDsa65);
        assert_eq!(p.kem.level(), 768);
        assert_eq!(p.dsa.level(), 65);
    }
}

#[test]
fn parse_accepts_each_value() {
    let cases = [
        ("768", "65", PqcKem::MlKem768, PqcDsa::MlDsa65, 768, 65),
        ("768", "87", PqcKem::MlKem768, PqcDsa::MlDsa87, 768, 87),
        ("1024", "65", PqcKem::MlKem1024, PqcDsa::MlDsa65, 1024, 65),
        ("1024", "87", PqcKem::MlKem1024, PqcDsa::MlDsa87, 1024, 87),
        (
            " 1024 ",
            " 87 ",
            PqcKem::MlKem1024,
            PqcDsa::MlDsa87,
            1024,
            87,
        ),
    ];
    for (kem, dsa, want_kem, want_dsa, kem_level, dsa_level) in cases {
        let p = PqcParams::parse(Some(kem), Some(dsa)).unwrap();
        assert_eq!(p.kem, want_kem, "kem {kem:?} dsa {dsa:?}");
        assert_eq!(p.dsa, want_dsa, "kem {kem:?} dsa {dsa:?}");
        assert_eq!(p.kem.level(), kem_level);
        assert_eq!(p.dsa.level(), dsa_level);
    }
}

#[test]
fn parse_refuses_unknown_values_naming_the_variable() {
    for kem in ["512", "769", "1024x", "ml-kem-768"] {
        let msg = invalid_input(PqcParams::parse(Some(kem), Some("65")));
        assert!(msg.contains(KEM_ENV), "kem {kem:?}: {msg}");
    }
    for dsa in ["44", "66", "ml-dsa-65"] {
        let msg = invalid_input(PqcParams::parse(Some("768"), Some(dsa)));
        assert!(msg.contains(DSA_ENV), "dsa {dsa:?}: {msg}");
    }
}

#[test]
fn from_env_reads_both_variables() {
    std::env::remove_var(KEM_ENV);
    std::env::remove_var(DSA_ENV);
    assert_eq!(
        PqcParams::from_env().unwrap(),
        PqcParams {
            kem: PqcKem::MlKem768,
            dsa: PqcDsa::MlDsa65,
        }
    );

    std::env::set_var(KEM_ENV, "1024");
    std::env::set_var(DSA_ENV, "87");
    assert_eq!(
        PqcParams::from_env().unwrap(),
        PqcParams {
            kem: PqcKem::MlKem1024,
            dsa: PqcDsa::MlDsa87,
        }
    );

    std::env::set_var(KEM_ENV, "512");
    let msg = invalid_input(PqcParams::from_env());
    assert!(msg.contains(KEM_ENV), "{msg}");

    std::env::set_var(KEM_ENV, "768");
    std::env::set_var(DSA_ENV, "44");
    let msg = invalid_input(PqcParams::from_env());
    assert!(msg.contains(DSA_ENV), "{msg}");

    for (bad, unset) in [(KEM_ENV, DSA_ENV), (DSA_ENV, KEM_ENV)] {
        std::env::remove_var(unset);
        std::env::set_var(bad, non_unicode());
        let msg = invalid_input(PqcParams::from_env());
        assert!(msg.contains(bad), "{msg}");
        assert!(msg.contains("not valid Unicode"), "{msg}");
    }

    std::env::remove_var(KEM_ENV);
    std::env::remove_var(DSA_ENV);
}

#[test]
fn each_kem_level_selects_its_provider() {
    for (kem, first) in [
        (PqcKem::MlKem768, NamedGroup::X25519MLKEM768),
        (PqcKem::MlKem1024, tls_kx::named_group()),
    ] {
        let p = params(kem);
        assert_eq!(
            group_names(&p.tls_provider().unwrap()),
            [
                first,
                NamedGroup::X25519,
                NamedGroup::secp256r1,
                NamedGroup::secp384r1,
            ],
            "{kem:?}"
        );
        p.require_tls_supported().unwrap();
    }
}

#[test]
fn install_default_selects_the_level_once_per_process() {
    let installed_first = || {
        rustls::crypto::CryptoProvider::get_default()
            .expect("a default provider is installed")
            .kx_groups[0]
            .name()
    };

    params(PqcKem::MlKem768).install_default().unwrap();
    assert_eq!(installed_first(), NamedGroup::X25519MLKEM768);

    let msg = invalid_input(params(PqcKem::MlKem1024).install_default());
    assert!(msg.contains("HELION_PQC_KEM=1024"), "{msg}");
    assert_eq!(installed_first(), NamedGroup::X25519MLKEM768);
}

#[test]
fn each_dsa_level_selects_its_signature_set() {
    for (dsa, own, other) in [
        (PqcDsa::MlDsa65, OID_65_CONTENT, OID_87_CONTENT),
        (PqcDsa::MlDsa87, OID_87_CONTENT, OID_65_CONTENT),
    ] {
        assert_eq!(MlDsaKeyPair::generate_for(dsa).unwrap().dsa(), dsa);

        let ca = CA::new_with_mldsa(None, dsa).unwrap();
        assert_eq!(ca.mldsa_public_key().unwrap().dsa(), dsa);
        assert_eq!(ca.mldsa_keypair().unwrap().dsa(), dsa);

        let der = leaf_der(&ca);
        assert_eq!(ca.verify_cosign(&der).unwrap(), LeafCosign::Verified);
        assert!(contains(&der, &own), "{dsa:?}: its OID is missing");
        assert!(!contains(&der, &other), "{dsa:?}: the other OID is present");
    }
}

#[test]
fn a_65_signature_is_refused_by_an_87_key() {
    let small = MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap();
    let large = MlDsaKeyPair::generate_for(PqcDsa::MlDsa87).unwrap();
    let message = b"level check";
    let signature = small.sign(message).unwrap();
    small.public_key().verify(message, &signature).unwrap();
    assert!(large.public_key().verify(message, &signature).is_err());

    let ca_65 = CA::new_with_mldsa(None, PqcDsa::MlDsa65).unwrap();
    let ca_87 = CA::new_with_mldsa(None, PqcDsa::MlDsa87).unwrap();
    let msg = invalid_input(ca_87.verify_cosign(&leaf_der(&ca_65)));
    assert!(msg.contains("level differs"), "{msg}");
}

#[test]
fn reissue_with_mldsa_at_87() {
    let base = CA::new(None).unwrap();
    let pair = Arc::new(MlDsaKeyPair::generate_for(PqcDsa::MlDsa87).unwrap());
    let re = CA::reissue_with_mldsa(base.cert_pem(), &base.key_pem().unwrap(), pair).unwrap();

    let anchor = CA::from_cert_pem(re.cert_pem()).unwrap();
    assert_eq!(anchor.mldsa_public_key().unwrap().dsa(), PqcDsa::MlDsa87);
    assert_eq!(
        anchor.verify_cosign(&leaf_der(&re)).unwrap(),
        LeafCosign::Verified
    );
}
