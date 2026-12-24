//! Which node ids registration refuses so that no node can hold the
//! coordinator's identity, or a name TLS cannot dial (#213).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use helion_pqcrypto::CA;
use helion_scheduler::registry::{
    NodeRegistry, RegisterAuth, RegisterOutcome, RegistryError, Result,
};
use tempfile::TempDir;

/// A registry with a CA wired; `identity` is left unset when `None`.
fn registry(identity: Option<&str>) -> (TempDir, NodeRegistry) {
    let dir = tempfile::tempdir().unwrap();
    let registry = NodeRegistry::open(dir.path().join("db"), Duration::from_secs(10)).unwrap();
    registry.set_ca(Arc::new(CA::new(None).unwrap()));
    if let Some(identity) = identity {
        registry.set_coordinator_identity(identity);
    }
    (dir, registry)
}

fn register(registry: &NodeRegistry, id: &str) -> Result<RegisterOutcome> {
    registry.register(
        id,
        "127.0.0.1:9000",
        HashMap::new(),
        None,
        &RegisterAuth::admitted(),
    )
}

#[test]
fn coordinator_identity_is_refused_in_any_case() {
    let (_dir, registry) = registry(Some("helion-coordinator"));

    for id in ["helion-coordinator", "Helion-Coordinator"] {
        let outcome = register(&registry, id);
        assert!(
            matches!(&outcome, Err(RegistryError::ReservedNodeId(refused)) if refused == id),
            "{id}: {outcome:?}"
        );
    }
    register(&registry, "node-1").unwrap();
}

#[test]
fn custom_identity_is_the_one_refused() {
    let (_dir, registry) = registry(Some("coord-a"));

    let outcome = register(&registry, "coord-a");
    assert!(
        matches!(outcome, Err(RegistryError::ReservedNodeId(_))),
        "{outcome:?}"
    );
    register(&registry, "helion-coordinator").unwrap();
}

#[test]
fn ca_without_identity_refuses_every_node() {
    let (_dir, registry) = registry(None);

    for id in ["node-1", "helion-coordinator"] {
        let outcome = register(&registry, id);
        assert!(
            matches!(outcome, Err(RegistryError::CoordinatorIdentityUnset)),
            "{id}: {outcome:?}"
        );
    }
}

#[test]
fn ids_that_tls_cannot_name_are_refused() {
    let (_dir, registry) = registry(Some("helion-coordinator"));

    for id in ["123", "a-"] {
        let outcome = register(&registry, id);
        assert!(
            matches!(outcome, Err(RegistryError::InvalidNodeId(_))),
            "{id}: {outcome:?}"
        );
    }
}
