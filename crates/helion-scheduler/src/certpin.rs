//! Certificate pinning: bind a node ID to the SHA-256 fingerprint of its
//! TLS certificate, so a newly-issued cert for the same node ID (e.g. CA
//! compromise) can't silently replace the old one without an explicit
//! revoke -> re-register cycle.
//!
//! Ported from `internal/cluster/certpin.go`. The ML-DSA out-of-band
//! signature check (`CertVerifier`/`pqcrypto.CA`) and coordinator-signed
//! cert issuance (`CertIssuer`) are deferred — they depend on
//! `internal/pqcrypto`, which Phase 3 (#71) hasn't ported yet. Only the
//! fingerprint-pinning half, which has no such dependency, is in scope here.

use std::collections::HashMap;
use std::sync::RwLock;

/// Returned by [`NodeRegistry::register`][crate::registry::NodeRegistry::register]
/// when a presented certificate's fingerprint differs from the pin already
/// stored for the node.
#[derive(Debug, thiserror::Error)]
#[error("cert pinning: fingerprint mismatch for node {0} — re-register with a new node ID")]
pub struct FingerprintMismatch(pub String);

/// Hex-encoded SHA-256 fingerprint of DER certificate bytes.
pub fn cert_fingerprint(der_bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(der_bytes);
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Stores and retrieves the pinned certificate fingerprint for a node, kept
/// in memory. The Go original has this behind a `CertPinner` interface so
/// tests and production could swap implementations — but in practice only
/// one type ever backed it (`MemCertPinner`/`NewConfiguredCertPinner` are
/// the same Go type with different constructors; no BadgerDB-backed
/// implementation was ever written). A trait for a single implementation
/// is the same anti-pattern `helion_persistence::Store` already settled
/// for `JobStore` — see `store.rs`'s module doc comment — so this is a
/// concrete type, not a trait, here too.
#[derive(Default)]
pub struct CertPinner {
    pins: RwLock<HashMap<String, String>>,
}

impl CertPinner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-populates pins so operators can provision known-good node
    /// fingerprints at startup — mirrors `NewConfiguredCertPinner`. Nodes
    /// not present here still fall back to trust-on-first-use.
    pub fn with_pins(pins: HashMap<String, String>) -> Self {
        Self {
            pins: RwLock::new(pins),
        }
    }

    pub fn get_pin(&self, node_id: &str) -> Option<String> {
        self.pins
            .read()
            .expect("pins lock poisoned")
            .get(node_id)
            .cloned()
    }

    pub fn set_pin(&self, node_id: &str, fingerprint: &str) {
        self.pins
            .write()
            .expect("pins lock poisoned")
            .insert(node_id.to_string(), fingerprint.to_string());
    }

    pub fn delete_pin(&self, node_id: &str) {
        self.pins
            .write()
            .expect("pins lock poisoned")
            .remove(node_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_deterministic() {
        let a = cert_fingerprint(b"fake-der-bytes");
        let b = cert_fingerprint(b"fake-der-bytes");
        assert_eq!(a, b);
        assert_eq!(a.len(), 64); // 32 bytes, hex-encoded
    }

    #[test]
    fn fingerprint_differs_for_different_input() {
        assert_ne!(cert_fingerprint(b"a"), cert_fingerprint(b"b"));
    }

    #[test]
    fn cert_pinner_first_seen_then_persists() {
        let pinner = CertPinner::new();
        assert_eq!(pinner.get_pin("node-1"), None);
        pinner.set_pin("node-1", "abc123");
        assert_eq!(pinner.get_pin("node-1"), Some("abc123".to_string()));
        pinner.delete_pin("node-1");
        assert_eq!(pinner.get_pin("node-1"), None);
    }

    #[test]
    fn with_pins_preconfigures_entries() {
        let mut pins = HashMap::new();
        pins.insert("node-1".to_string(), "deadbeef".to_string());
        let pinner = CertPinner::with_pins(pins);
        assert_eq!(pinner.get_pin("node-1"), Some("deadbeef".to_string()));
    }
}
