//! mTLS bundle: a CA plus an issued cert/key pair, wired into rustls configs
//! for tonic's gRPC transport. Replaces Go's `internal/auth.Bundle`.

use std::sync::Arc;

use helion_pqcrypto::mldsa::MlDsaKeyPair;
use helion_pqcrypto::paramset::PqcDsa;
use helion_pqcrypto::CA;

use crate::error::{Error, Result};
use crate::sealed::{get_sealed_secret, put_sealed_secret};

/// Everything a coordinator or node needs to establish mTLS.
pub struct Bundle {
    pub ca: Arc<CA>,
    pub cert_pem: String,
    pub key_pem: String,
    /// Whether this boot added an ML-DSA key to a pre-existing CA root.
    pub ca_migration: CaMigration,
}

/// What [`Bundle::load_or_create_coordinator_bundle`] did to a persisted CA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaMigration {
    /// The CA was created or loaded unchanged.
    None,
    /// A root without an ML-DSA key was re-issued with one, and persisted.
    MlDsaAdded,
    /// As `MlDsaAdded`, but with no keyring: the new key lives in memory only.
    MlDsaAddedUnpersisted,
}

/// Seed record: `[level as u8 (65 or 87), 32-byte seed]`.
fn encode_mldsa_seed(dsa: PqcDsa, seed: &[u8; 32]) -> Vec<u8> {
    let mut v = Vec::with_capacity(33);
    v.push(dsa.level() as u8);
    v.extend_from_slice(seed);
    v
}

fn decode_mldsa_seed(bytes: &[u8]) -> Result<(PqcDsa, Vec<u8>)> {
    if bytes.len() != 33 {
        return Err(Error::Other(format!(
            "persisted CA ML-DSA seed record has {} bytes, expected 33",
            bytes.len()
        )));
    }
    let dsa = match bytes[0] {
        65 => PqcDsa::MlDsa65,
        87 => PqcDsa::MlDsa87,
        b => {
            return Err(Error::Other(format!(
                "persisted CA ML-DSA seed record has unknown level byte {b}"
            )))
        }
    };
    Ok((dsa, bytes[1..].to_vec()))
}

/// Identity a coordinator uses when none is configured — a single-
/// coordinator cluster's cert CN/SAN and the value the node side checks
/// for (`helion-node/src/main.rs`'s `mtls_channel`) when it isn't told to
/// expect anything else. Kept as a named constant (rather than inlined at
/// both call sites) so the coordinator and node defaults can't drift.
pub const DEFAULT_COORDINATOR_IDENTITY: &str = "helion-coordinator";

impl Bundle {
    /// Creates a CA and issues a coordinator certificate from it, with the
    /// given `identity` as the cert's CN/SAN.
    ///
    /// Prior to #162, this identity was always the fixed literal
    /// `"helion-coordinator"` (see #157's security review) — fine for a
    /// single-coordinator cluster, but it meant every coordinator in a
    /// deployment shared one identity, so nothing on the node side could
    /// distinguish which coordinator issued a cert. Callers running a
    /// single coordinator should keep passing [`DEFAULT_COORDINATOR_IDENTITY`]
    /// (`helion-coordinator/src/config.rs`'s `HELION_COORDINATOR_IDENTITY`
    /// defaults to it); a deployment running more than one coordinator
    /// (active/standby, sharded control plane) gives each one its own
    /// `identity` here, and configures each node with the specific identity
    /// it should trust (`helion-node`'s `--coordinator-identity` /
    /// `HELION_COORDINATOR_IDENTITY`) rather than relying on a single
    /// baked-in literal both sides happened to agree on. The trust boundary
    /// is still the CA, not the hostname — `identity` only narrows "a cert
    /// this cluster's CA issued" down to "...to the specific coordinator
    /// this node was told to expect," which matters once more than one
    /// coordinator identity can exist under the same CA.
    pub fn new_coordinator_bundle(identity: &str) -> Result<Self> {
        let ca = CA::new(None)?;
        let issued = ca.issue_node_cert(identity, &[])?;
        Ok(Bundle {
            ca: Arc::new(ca),
            cert_pem: issued.cert_pem,
            key_pem: issued.key_pem,
            ca_migration: CaMigration::None,
        })
    }

    /// Like [`Self::new_coordinator_bundle`], but with a keyring configured
    /// the CA is persisted in `store` and reused on every later boot; only
    /// the coordinator cert is re-issued each time.
    ///
    /// Nodes load the CA cert once at startup (`helion-node`'s
    /// `HELION_CA_CERT`), so a CA that changes across a coordinator restart
    /// strands them with a `BadSignature` handshake failure. Persisting it
    /// also keeps node certs issued before the restart valid.
    ///
    /// The CA private key is never written to disk unencrypted. With `ring`
    /// configured, the key is stored sealed under it and the cert (public)
    /// is stored raw. The key is written before the cert, so "cert present"
    /// implies "key written"; a crash between the two writes leaves no cert
    /// and the next boot mints again over the orphan key. Without a keyring
    /// nothing is persisted: each boot mints a fresh CA, as
    /// [`Self::new_coordinator_bundle`] does, and nodes must restart with the
    /// coordinator to pick up the new CA cert.
    ///
    /// When a cert record exists, this never mints a new CA over it. If its
    /// key is sealed and no keyring is configured, it fails with
    /// [`crate::Error::SecretLocked`]; a legacy plaintext key record is used
    /// as found (and sealed when a keyring is configured), but no new
    /// plaintext copy is ever written. Any other unreadable key fails.
    ///
    /// The CA's ML-DSA key is persisted as a 33-byte seed record (level byte
    /// and seed) sealed under `ring`, written before the ECDSA key and the
    /// cert. Invariant: a persisted root that declares an ML-DSA key is never
    /// paired with a freshly generated one; a new key is generated only when
    /// the root declares none. A declared key whose seed is missing, a seed
    /// level that differs from `dsa` or from the root's, or any unreadable
    /// seed record is an error. A root with no ML-DSA key is re-issued with
    /// one (same ECDSA key, subject and validity), reported in
    /// [`Bundle::ca_migration`]; with no keyring that key is in memory only.
    pub fn load_or_create_coordinator_bundle(
        store: &helion_persistence::Store,
        ring: Option<&helion_secretstore::KeyRing>,
        identity: &str,
        dsa: PqcDsa,
    ) -> Result<Self> {
        let seed_plain = helion_persistence::ca_mldsa_seed_key();
        let seed_enc = helion_persistence::ca_mldsa_seed_enc_key();
        let mut migration = CaMigration::None;
        let cert_key = helion_persistence::ca_cert_key();
        let plain_key = helion_persistence::ca_key_key();
        let enc_key = helion_persistence::ca_key_enc_key();

        let ca = match store.get_raw(&cert_key) {
            Err(helion_persistence::Error::NotFound) => {
                let ca = CA::new_with_mldsa(None, dsa)?;
                // Without a keyring the key could only be stored plaintext,
                // so persist nothing and keep this boot's CA in memory only.
                let Some(ring) = ring else {
                    return Self::from_ca(ca, identity, migration);
                };
                let kp = ca
                    .mldsa_keypair()
                    .ok_or_else(|| Error::Other("fresh CA has no ML-DSA key".into()))?;
                put_sealed_secret(
                    store,
                    Some(ring),
                    &seed_plain,
                    &seed_enc,
                    &encode_mldsa_seed(kp.dsa(), kp.seed()),
                )?;
                let key_pem = ca
                    .key_pem()
                    .ok_or_else(|| Error::Other("fresh CA has no private key".into()))?;
                put_sealed_secret(store, Some(ring), &plain_key, &enc_key, key_pem.as_bytes())?;
                store.put_raw(&cert_key, ca.cert_pem().as_bytes())?;
                ca
            }
            Err(e) => return Err(e.into()),
            Ok(cert_bytes) => {
                let cert_pem = String::from_utf8(cert_bytes)
                    .map_err(|e| Error::Other(format!("persisted CA cert is not UTF-8: {e}")))?;
                let sealed = match get_sealed_secret(store, ring, &plain_key, &enc_key) {
                    Ok(sealed) => sealed,
                    Err(Error::SecretLocked) => return Err(Error::SecretLocked),
                    Err(e) => {
                        return Err(Error::Other(format!(
                            "persisted CA cert has no readable key: {e}"
                        )))
                    }
                };
                let key_pem = String::from_utf8(sealed.plaintext.clone())
                    .map_err(|e| Error::Other(format!("persisted CA key is not UTF-8: {e}")))?;
                let base = CA::from_pem(&cert_pem, &key_pem)?;
                let anchor = helion_pqcrypto::cosign::parse_anchor_public_key(base.cert_der())?;
                // Only ever re-seal under a keyring: a plaintext key record
                // found without one is used as is, never rewritten.
                if let (true, Some(ring)) = (sealed.needs_migration, ring) {
                    put_sealed_secret(store, Some(ring), &plain_key, &enc_key, &sealed.plaintext)?;
                }
                let seed = match get_sealed_secret(store, ring, &seed_plain, &seed_enc) {
                    Ok(s) => Some(s),
                    Err(Error::Persistence(helion_persistence::Error::NotFound)) => {
                        // A present but unreadable :enc record reads as
                        // absent above; never treat it as "no seed".
                        match store.get_raw(&seed_enc) {
                            Err(helion_persistence::Error::NotFound) => None,
                            Ok(_) => {
                                return Err(Error::Other(
                                    "persisted CA ML-DSA seed record is unreadable; refusing to mint a replacement".into(),
                                ))
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                    Err(e) => return Err(e),
                };
                let loaded = match &seed {
                    Some(s) => {
                        let (level, bytes) = decode_mldsa_seed(&s.plaintext)?;
                        if level != dsa || anchor.as_ref().is_some_and(|a| a.dsa() != level) {
                            return Err(Error::Other(format!(
                                "HELION_PQC_DSA={} but the persisted CA ML-DSA key is level {}; re-keying is not automatic",
                                dsa.level(),
                                level.level()
                            )));
                        }
                        Some(Arc::new(MlDsaKeyPair::from_seed(level, &bytes)?))
                    }
                    None => None,
                };
                match (anchor.is_some(), loaded) {
                    (true, Some(kp)) => {
                        let ca = CA::from_pem_with_mldsa(&cert_pem, &key_pem, kp)?;
                        if let (Some(s), Some(ring)) = (&seed, ring) {
                            if s.needs_migration {
                                put_sealed_secret(store, Some(ring), &seed_plain, &seed_enc, &s.plaintext)?;
                            }
                        }
                        ca
                    }
                    (true, None) => {
                        return Err(Error::Other(
                            "persisted CA cert declares an ML-DSA key but its seed record is missing; refusing to mint a replacement".into(),
                        ))
                    }
                    (false, Some(kp)) => {
                        // Crash after the seed write, before the cert write.
                        let ca = CA::reissue_with_mldsa(&cert_pem, &key_pem, kp)?;
                        store.put_raw(&cert_key, ca.cert_pem().as_bytes())?;
                        migration = CaMigration::MlDsaAdded;
                        ca
                    }
                    (false, None) => {
                        let kp = Arc::new(MlDsaKeyPair::generate_for(dsa)?);
                        match ring {
                            Some(ring) => {
                                put_sealed_secret(
                                    store,
                                    Some(ring),
                                    &seed_plain,
                                    &seed_enc,
                                    &encode_mldsa_seed(kp.dsa(), kp.seed()),
                                )?;
                                let ca = CA::reissue_with_mldsa(&cert_pem, &key_pem, kp)?;
                                store.put_raw(&cert_key, ca.cert_pem().as_bytes())?;
                                migration = CaMigration::MlDsaAdded;
                                ca
                            }
                            None => {
                                // The seed must not be written plaintext.
                                migration = CaMigration::MlDsaAddedUnpersisted;
                                CA::reissue_with_mldsa(&cert_pem, &key_pem, kp)?
                            }
                        }
                    }
                }
            }
        };

        Self::from_ca(ca, identity, migration)
    }

    /// Issues the coordinator cert for `identity` from `ca`.
    fn from_ca(ca: CA, identity: &str, ca_migration: CaMigration) -> Result<Self> {
        let issued = ca.issue_node_cert(identity, &[])?;
        Ok(Bundle {
            ca: Arc::new(ca),
            cert_pem: issued.cert_pem,
            key_pem: issued.key_pem,
            ca_migration,
        })
    }

    /// Issues a node certificate from an existing CA. If the CA holds an ML-DSA
    /// key, the resulting cert is dual-signed (the signature is embedded in the
    /// cert and checked via [`helion_pqcrypto::CA::verify_cosign`]).
    pub fn new_node_bundle(ca: Arc<CA>, node_id: &str) -> Result<Self> {
        let issued = ca.issue_node_cert(node_id, &[])?;
        Ok(Bundle {
            ca,
            cert_pem: issued.cert_pem,
            key_pem: issued.key_pem,
            ca_migration: CaMigration::None,
        })
    }

    /// Server-side rustls config for the coordinator's gRPC listener.
    pub fn server_tls_config(&self) -> Result<rustls::ServerConfig> {
        Ok(self.ca.server_tls_config(&self.cert_pem, &self.key_pem)?)
    }

    /// Client-side rustls config for a node agent dialing the coordinator.
    pub fn client_tls_config(&self) -> Result<rustls::ClientConfig> {
        Ok(self.ca.node_tls_config(&self.cert_pem, &self.key_pem)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_bundle_builds_tls_configs() {
        // See helion_pqcrypto::ca::ensure_crypto_provider's doc comment:
        // workspace-wide `cargo test` links other crates' rustls usage
        // (aws-lc-rs) into this same process, so rustls can't auto-pick a
        // provider without this explicit install (#105).
        helion_pqcrypto::ca::ensure_crypto_provider();
        let bundle = Bundle::new_coordinator_bundle(DEFAULT_COORDINATOR_IDENTITY).unwrap();
        bundle.server_tls_config().unwrap();
        bundle.client_tls_config().unwrap();
    }

    #[test]
    fn node_bundle_shares_ca_with_coordinator() {
        let coord = Bundle::new_coordinator_bundle(DEFAULT_COORDINATOR_IDENTITY).unwrap();
        let node = Bundle::new_node_bundle(coord.ca.clone(), "node-1").unwrap();
        assert_eq!(node.ca.cert_pem(), coord.ca.cert_pem());
        assert_ne!(node.cert_pem, coord.cert_pem);
    }

    #[test]
    fn distinct_coordinator_identities_are_not_mutually_trusted_by_name() {
        // #162: two coordinators sharing a CA but issued distinct
        // identities get distinct cert CNs — a node expecting one must not
        // silently accept the other.
        helion_pqcrypto::ca::ensure_crypto_provider();
        let a = Bundle::new_coordinator_bundle("coordinator-a").unwrap();
        let b = Bundle::new_coordinator_bundle("coordinator-b").unwrap();
        assert_ne!(a.cert_pem, b.cert_pem);
    }

    #[test]
    fn coordinator_ca_is_not_persisted_without_keyring() {
        // With no keyring the CA private key could only be written in
        // plaintext, so nothing is persisted and each boot mints a new CA.
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = helion_persistence::Store::open(dir.path().join("db")).expect("open");
        let first = Bundle::load_or_create_coordinator_bundle(
            &store,
            None,
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        for key in [
            helion_persistence::ca_cert_key(),
            helion_persistence::ca_key_key(),
            helion_persistence::ca_key_enc_key(),
        ] {
            assert!(matches!(
                store.get_raw(&key),
                Err(helion_persistence::Error::NotFound)
            ));
        }
        let second = Bundle::load_or_create_coordinator_bundle(
            &store,
            None,
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        assert_ne!(first.ca.cert_pem(), second.ca.cert_pem());
    }

    fn handshake(
        client_cfg: rustls::ClientConfig,
        server_cfg: rustls::ServerConfig,
        server_name: &str,
    ) -> std::result::Result<(), rustls::Error> {
        let mut client: rustls::Connection = rustls::ClientConnection::new(
            Arc::new(client_cfg),
            rustls::pki_types::ServerName::try_from(server_name.to_string()).unwrap(),
        )?
        .into();
        let mut server: rustls::Connection =
            rustls::ServerConnection::new(Arc::new(server_cfg))?.into();

        fn pump(
            from: &mut rustls::Connection,
            to: &mut rustls::Connection,
        ) -> std::result::Result<(), rustls::Error> {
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

        for _ in 0..16 {
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
            pump(&mut client, &mut server)?;
            pump(&mut server, &mut client)?;
        }
        Err(rustls::Error::General("handshake did not complete".into()))
    }

    fn kek_ring(byte: u8) -> helion_secretstore::KeyRing {
        helion_secretstore::KeyRing::new(std::num::NonZeroU32::new(1).unwrap(), &[byte; 32])
            .unwrap()
    }

    fn fresh_store(dir: &tempfile::TempDir) -> helion_persistence::Store {
        helion_persistence::Store::open(dir.path().join("db")).expect("open")
    }

    #[test]
    fn coordinator_ca_survives_restart_with_keyring() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let first = Bundle::load_or_create_coordinator_bundle(
            &store,
            Some(&kek_ring(7)),
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        assert_eq!(
            store.get_raw(&helion_persistence::ca_cert_key()).unwrap(),
            first.ca.cert_pem().as_bytes()
        );
        assert!(matches!(
            store.get_raw(&helion_persistence::ca_key_key()),
            Err(helion_persistence::Error::NotFound)
        ));
        let enc = store
            .get_raw(&helion_persistence::ca_key_enc_key())
            .unwrap();
        assert!(!enc.windows(11).any(|w| w == b"PRIVATE KEY"));

        let node = Bundle::new_node_bundle(first.ca.clone(), "node-1").unwrap();
        let second = Bundle::load_or_create_coordinator_bundle(
            &store,
            Some(&kek_ring(7)),
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        assert_eq!(second.ca.cert_pem(), first.ca.cert_pem());
        assert_eq!(second.ca.cert_der(), first.ca.cert_der());
        assert_ne!(second.cert_pem, first.cert_pem);
        handshake(
            node.client_tls_config().unwrap(),
            second.server_tls_config().unwrap(),
            DEFAULT_COORDINATOR_IDENTITY,
        )
        .unwrap();

        // Baseline: a freshly minted CA does not accept the earlier node cert.
        let fresh = Bundle::new_coordinator_bundle(DEFAULT_COORDINATOR_IDENTITY).unwrap();
        assert!(handshake(
            node.client_tls_config().unwrap(),
            fresh.server_tls_config().unwrap(),
            DEFAULT_COORDINATOR_IDENTITY,
        )
        .is_err());
    }

    #[test]
    fn wrong_kek_fails_closed_and_keeps_the_stored_ca() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let first = Bundle::load_or_create_coordinator_bundle(
            &store,
            Some(&kek_ring(7)),
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        let cert_before = store.get_raw(&helion_persistence::ca_cert_key()).unwrap();
        let enc_before = store
            .get_raw(&helion_persistence::ca_key_enc_key())
            .unwrap();

        let second = Bundle::load_or_create_coordinator_bundle(
            &store,
            Some(&kek_ring(9)),
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        );
        assert!(matches!(&second, Err(e) if !matches!(e, Error::SecretLocked)));
        assert_eq!(
            store.get_raw(&helion_persistence::ca_cert_key()).unwrap(),
            cert_before
        );
        assert_eq!(
            store
                .get_raw(&helion_persistence::ca_key_enc_key())
                .unwrap(),
            enc_before
        );

        let third = Bundle::load_or_create_coordinator_bundle(
            &store,
            Some(&kek_ring(7)),
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        assert_eq!(third.ca.cert_pem(), first.ca.cert_pem());
    }

    #[test]
    fn sealed_ca_without_keyring_is_locked() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        Bundle::load_or_create_coordinator_bundle(
            &store,
            Some(&kek_ring(7)),
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        )
        .unwrap();
        let cert_before = store.get_raw(&helion_persistence::ca_cert_key()).unwrap();
        let second = Bundle::load_or_create_coordinator_bundle(
            &store,
            None,
            DEFAULT_COORDINATOR_IDENTITY,
            PqcDsa::MlDsa65,
        );
        assert!(matches!(second, Err(Error::SecretLocked)));
        assert_eq!(
            store.get_raw(&helion_persistence::ca_cert_key()).unwrap(),
            cert_before
        );
    }

    fn load(
        store: &helion_persistence::Store,
        ring: Option<&helion_secretstore::KeyRing>,
        dsa: PqcDsa,
    ) -> Result<Bundle> {
        Bundle::load_or_create_coordinator_bundle(store, ring, DEFAULT_COORDINATOR_IDENTITY, dsa)
    }

    /// The error text of a load that must fail.
    fn refusal(result: Result<Bundle>) -> String {
        match result {
            Ok(_) => panic!("the load was accepted"),
            Err(e) => e.to_string(),
        }
    }

    fn assert_absent(store: &helion_persistence::Store, key: &[u8]) {
        assert!(matches!(
            store.get_raw(key),
            Err(helion_persistence::Error::NotFound)
        ));
    }

    /// Stores a root with no ML-DSA key, its private key sealed under `ring`
    /// or, with no keyring, raw. Returns the cert and key PEM.
    fn legacy_store(
        store: &helion_persistence::Store,
        ring: Option<&helion_secretstore::KeyRing>,
    ) -> (String, String) {
        let ca = CA::new(None).unwrap();
        let key_pem = ca.key_pem().unwrap();
        store
            .put_raw(&helion_persistence::ca_cert_key(), ca.cert_pem().as_bytes())
            .unwrap();
        match ring {
            Some(ring) => store
                .put(
                    &helion_persistence::ca_key_enc_key(),
                    &ring.encrypt(key_pem.as_bytes()).unwrap(),
                )
                .unwrap(),
            None => store
                .put_raw(&helion_persistence::ca_key_key(), key_pem.as_bytes())
                .unwrap(),
        }
        (ca.cert_pem().to_string(), key_pem)
    }

    /// A second load of what `first` persisted must change nothing.
    fn assert_reload_is_unchanged(
        store: &helion_persistence::Store,
        ring: &helion_secretstore::KeyRing,
        first: &Bundle,
    ) {
        let second = load(store, Some(ring), PqcDsa::MlDsa65).unwrap();
        assert_eq!(second.ca_migration, CaMigration::None);
        assert_eq!(second.ca.cert_pem(), first.ca.cert_pem());
        assert_eq!(
            second.ca.mldsa_keypair().unwrap().seed(),
            first.ca.mldsa_keypair().unwrap().seed()
        );
    }

    #[test]
    fn restart_keeps_the_same_mldsa_key() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        let first = load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        let second = load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        assert_eq!(
            second.ca.mldsa_keypair().unwrap().seed(),
            first.ca.mldsa_keypair().unwrap().seed()
        );
    }

    #[test]
    fn a_legacy_ca_gains_a_key_under_the_same_ecdsa_key() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        let (legacy_cert, legacy_key) = legacy_store(&store, Some(&ring));
        let loaded = load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        assert_eq!(loaded.ca_migration, CaMigration::MlDsaAdded);
        let stored = store.get_raw(&helion_persistence::ca_cert_key()).unwrap();
        assert_eq!(stored, loaded.ca.cert_pem().as_bytes());
        assert_ne!(loaded.ca.cert_pem(), legacy_cert);
        CA::from_pem(loaded.ca.cert_pem(), &legacy_key).unwrap();
        store
            .get_raw(&helion_persistence::ca_mldsa_seed_enc_key())
            .unwrap();
        assert_reload_is_unchanged(&store, &ring, &loaded);
    }

    #[test]
    fn a_declared_key_with_no_seed_is_refused() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        let cert_before = store.get_raw(&helion_persistence::ca_cert_key()).unwrap();
        let seed_enc = helion_persistence::ca_mldsa_seed_enc_key();
        store.delete(&seed_enc).unwrap();
        let err = refusal(load(&store, Some(&ring), PqcDsa::MlDsa65));
        assert!(err.contains("seed record is missing"), "{err}");
        assert_eq!(
            store.get_raw(&helion_persistence::ca_cert_key()).unwrap(),
            cert_before
        );
        assert_absent(&store, &seed_enc);
    }

    #[test]
    fn a_corrupt_seed_record_is_refused() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        let seed_enc = helion_persistence::ca_mldsa_seed_enc_key();

        store
            .put(&seed_enc, &ring.encrypt(&[65, 1, 2]).unwrap())
            .unwrap();
        let err = refusal(load(&store, Some(&ring), PqcDsa::MlDsa65));
        assert!(err.contains("expected 33"), "{err}");

        store.put_raw(&seed_enc, b"junk").unwrap();
        let err = refusal(load(&store, Some(&ring), PqcDsa::MlDsa65));
        assert!(err.contains("unreadable"), "{err}");
    }

    #[test]
    fn a_seed_of_another_pair_is_refused() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        let cert_before = store.get_raw(&helion_persistence::ca_cert_key()).unwrap();
        let other = MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap();
        let record = encode_mldsa_seed(other.dsa(), other.seed());
        store
            .put(
                &helion_persistence::ca_mldsa_seed_enc_key(),
                &ring.encrypt(&record).unwrap(),
            )
            .unwrap();
        let err = refusal(load(&store, Some(&ring), PqcDsa::MlDsa65));
        assert!(err.contains("does not match the supplied key"), "{err}");
        assert_eq!(
            store.get_raw(&helion_persistence::ca_cert_key()).unwrap(),
            cert_before
        );
    }

    #[test]
    fn a_changed_dsa_level_is_refused() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        let err = refusal(load(&store, Some(&ring), PqcDsa::MlDsa87));
        assert!(err.contains("HELION_PQC_DSA=87"), "{err}");
    }

    #[test]
    fn a_crash_between_seed_and_cert_reuses_the_seed() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let ring = kek_ring(7);
        legacy_store(&store, Some(&ring));
        let kp = MlDsaKeyPair::generate_for(PqcDsa::MlDsa65).unwrap();
        let record = encode_mldsa_seed(kp.dsa(), kp.seed());
        store
            .put(
                &helion_persistence::ca_mldsa_seed_enc_key(),
                &ring.encrypt(&record).unwrap(),
            )
            .unwrap();
        let loaded = load(&store, Some(&ring), PqcDsa::MlDsa65).unwrap();
        assert_eq!(loaded.ca_migration, CaMigration::MlDsaAdded);
        assert_eq!(loaded.ca.mldsa_keypair().unwrap().seed(), kp.seed());
        assert_reload_is_unchanged(&store, &ring, &loaded);
    }

    #[test]
    fn no_plaintext_seed_without_a_keyring() {
        helion_pqcrypto::ca::ensure_crypto_provider();
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fresh_store(&dir);
        let (legacy_cert, _) = legacy_store(&store, None);
        let loaded = load(&store, None, PqcDsa::MlDsa65).unwrap();
        assert_eq!(loaded.ca_migration, CaMigration::MlDsaAddedUnpersisted);
        assert_absent(&store, &helion_persistence::ca_mldsa_seed_key());
        assert_absent(&store, &helion_persistence::ca_mldsa_seed_enc_key());
        assert_eq!(
            store.get_raw(&helion_persistence::ca_cert_key()).unwrap(),
            legacy_cert.as_bytes()
        );
    }
}
