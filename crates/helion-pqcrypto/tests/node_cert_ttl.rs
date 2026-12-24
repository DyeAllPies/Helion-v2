//! The node certificate lifetime seam the renewal tests depend on.

use std::time::{Duration, SystemTime};

use helion_pqcrypto::{renewal, CA};

/// How far ahead of now the `notAfter` of a freshly issued node certificate is.
fn remaining(ca: &CA) -> Duration {
    let issued = ca.issue_node_cert("node-1", &[]).expect("issue");
    renewal::not_after(&issued.cert_pem)
        .expect("not_after")
        .duration_since(SystemTime::now())
        .unwrap_or_default()
}

#[test]
fn set_node_cert_ttl_shortens_issued_certificates() {
    let ca = CA::new(None).expect("CA");
    let default = remaining(&ca);
    assert!(
        default > Duration::from_secs(23 * 3600) && default < Duration::from_secs(25 * 3600),
        "default lifetime is about 24 h, got {default:?}"
    );

    ca.set_node_cert_ttl(Duration::from_secs(10));
    let short = remaining(&ca);
    assert!(short <= Duration::from_secs(10), "got {short:?}");

    ca.set_node_cert_ttl(Duration::ZERO);
    let issued = ca.issue_node_cert("node-1", &[]).expect("issue");
    assert!(renewal::is_expired(&issued.cert_pem).expect("is_expired"));
}
