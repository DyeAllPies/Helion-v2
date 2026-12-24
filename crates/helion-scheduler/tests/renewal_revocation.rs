//! A node renews its certificate by registering again, so revocation has to
//! stop `register` on both paths a renewing node can take.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use helion_pqcrypto::CA;
use helion_scheduler::registry::{NodeRegistry, RegisterAuth, RegistryError};

#[test]
fn a_revoked_node_cannot_renew() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = NodeRegistry::open(dir.path().join("nodes.redb"), Duration::from_secs(5))
        .expect("open registry");
    registry.set_ca(Arc::new(CA::new(None).expect("CA")));
    registry.set_coordinator_identity("helion-coordinator");
    let register = |auth: &RegisterAuth| {
        registry.register("node-1", "127.0.0.1:9100", HashMap::new(), None, auth)
    };

    register(&RegisterAuth::admitted()).expect("first register");
    let renewed = register(&RegisterAuth::with_cert("node-1")).expect("renewal");
    assert!(renewed.signed_certificate.is_some());

    registry.revoke_node("node-1", "test").expect("revoke");

    // With a still-valid certificate, and with an expired one (bootstrap path).
    for auth in [RegisterAuth::with_cert("node-1"), RegisterAuth::admitted()] {
        let result = register(&auth);
        assert!(
            matches!(result, Err(RegistryError::Revoked(_))),
            "{auth:?}: {result:?}"
        );
    }
}
