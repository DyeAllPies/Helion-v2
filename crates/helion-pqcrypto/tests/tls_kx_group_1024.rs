//! The `SecP384r1MLKEM1024` group and its 1024-level provider: a CA mTLS
//! handshake, the wire layout checked against rustls's own P-384 and
//! ML-KEM-1024 groups, refused key shares and the strict-mode check.
//!
//! Its own test binary, so the 1024 provider can be the process default.

use helion_pqcrypto::ca::CA;
use helion_pqcrypto::paramset::{PqcDsa, PqcKem, PqcParams};
use helion_pqcrypto::strict::{enforce_provider, provider_posture};
use helion_pqcrypto::tls_kx::{hybrid_provider_1024, SECP384R1MLKEM1024};
use rustls::crypto::aws_lc_rs::kx_group::{MLKEM1024, SECP384R1, X25519};
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, CryptoProvider};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, Connection, NamedGroup, ServerConnection};
use std::sync::Arc;

const P384_LEN: usize = 97;
const SHARE_LEN: usize = 1665;
const SECRET_LEN: usize = 80;
const BAD_LENGTHS: [usize; 6] = [0, 96, 97, 1568, 1664, 1666];

fn invalid_key_share() -> Option<rustls::Error> {
    Some(rustls::Error::PeerMisbehaved(
        rustls::PeerMisbehaved::InvalidKeyShare,
    ))
}

/// Moves bytes both ways in memory until neither side is handshaking.
fn handshake(mut client: Connection, mut server: Connection) -> (Connection, Connection) {
    for _ in 0..16 {
        if !client.is_handshaking() && !server.is_handshaking() {
            return (client, server);
        }
        pump(&mut client, &mut server);
        pump(&mut server, &mut client);
    }
    panic!("handshake did not complete in 16 rounds");
}

/// Delivers everything `from` has queued to `to`.
fn pump(from: &mut Connection, to: &mut Connection) {
    let mut buf = Vec::new();
    while from.wants_write() {
        from.write_tls(&mut buf).unwrap();
    }
    let mut rd = &buf[..];
    while !rd.is_empty() {
        to.read_tls(&mut rd).unwrap();
        to.process_new_packets().unwrap();
    }
}

/// A fresh client exchange and the server's answer to its share.
fn exchange() -> (Box<dyn ActiveKeyExchange>, CompletedKeyExchange) {
    let client = SECP384R1MLKEM1024.start().unwrap();
    let server = SECP384R1MLKEM1024
        .start_and_complete(client.pub_key())
        .unwrap();
    (client, server)
}

fn client_share() -> Vec<u8> {
    SECP384R1MLKEM1024.start().unwrap().pub_key().to_vec()
}

fn server_refusal(share: &[u8]) -> Option<rustls::Error> {
    SECP384R1MLKEM1024.start_and_complete(share).err()
}

/// `share`, cut or extended with zero bytes to `len`.
fn resized(share: &[u8], len: usize) -> Vec<u8> {
    let mut out = share.to_vec();
    out.resize(len, 0);
    out
}

#[test]
fn ca_mtls_handshake_at_1024_negotiates_secp384r1mlkem1024() {
    PqcParams {
        kem: PqcKem::MlKem1024,
        dsa: PqcDsa::MlDsa65,
    }
    .install_default()
    .unwrap();
    let ca = CA::new(None).unwrap();
    let s = ca.issue_node_cert("coordinator-test", &[]).unwrap();
    let c = ca.issue_node_cert("node-test", &[]).unwrap();
    let server_cfg = ca.server_tls_config(&s.cert_pem, &s.key_pem).unwrap();
    let client_cfg = ca.node_tls_config(&c.cert_pem, &c.key_pem).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let client = ClientConnection::new(Arc::new(client_cfg), name).unwrap();
    let server = ServerConnection::new(Arc::new(server_cfg)).unwrap();
    let (c, s) = handshake(client.into(), server.into());
    for conn in [&c, &s] {
        assert_eq!(
            conn.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::from(0x11ED)
        );
    }
}

#[test]
fn round_trip_gives_equal_80_byte_secrets_and_1665_byte_shares() {
    let client = SECP384R1MLKEM1024.start().unwrap();
    assert_eq!(client.pub_key().len(), SHARE_LEN);
    assert_eq!(client.pub_key()[0], 0x04);
    let server = SECP384R1MLKEM1024
        .start_and_complete(client.pub_key())
        .unwrap();
    assert_eq!(server.group, NamedGroup::from(0x11ED));
    assert_eq!(server.pub_key.len(), SHARE_LEN);
    assert_eq!(server.secret.secret_bytes().len(), SECRET_LEN);
    let secret = client.complete(&server.pub_key).unwrap();
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
}

#[test]
fn shares_and_secret_put_p384_first() {
    // Our client against rustls's two groups as the server.
    let c = SECP384R1MLKEM1024.start().unwrap();
    let a = SECP384R1
        .start_and_complete(&c.pub_key()[..P384_LEN])
        .unwrap();
    let b = MLKEM1024
        .start_and_complete(&c.pub_key()[P384_LEN..])
        .unwrap();
    let share = [a.pub_key.as_slice(), b.pub_key.as_slice()].concat();
    let expected = [a.secret.secret_bytes(), b.secret.secret_bytes()].concat();
    assert_eq!(c.complete(&share).unwrap().secret_bytes(), expected);

    // Rustls's two groups as the client against our server.
    let p = SECP384R1.start().unwrap();
    let q = MLKEM1024.start().unwrap();
    let share = [p.pub_key(), q.pub_key()].concat();
    let s = SECP384R1MLKEM1024.start_and_complete(&share).unwrap();
    let classical = p.complete(&s.pub_key[..P384_LEN]).unwrap();
    let post_quantum = q.complete(&s.pub_key[P384_LEN..]).unwrap();
    let expected = [classical.secret_bytes(), post_quantum.secret_bytes()].concat();
    assert_eq!(s.secret.secret_bytes(), expected);
}

#[test]
fn client_shares_of_wrong_length_are_refused() {
    let good = client_share();
    for len in BAD_LENGTHS {
        assert_eq!(
            server_refusal(&resized(&good, len)),
            invalid_key_share(),
            "client share of {len} bytes"
        );
    }
}

#[test]
fn server_shares_of_wrong_length_are_refused() {
    let good = exchange().1.pub_key;
    for len in BAD_LENGTHS {
        let client = SECP384R1MLKEM1024.start().unwrap();
        assert_eq!(
            client.complete(&resized(&good, len)).err(),
            invalid_key_share(),
            "server share of {len} bytes"
        );
    }
}

/// Regression guard: a point off the curve, and a wrong point format byte.
#[test]
fn off_curve_p384_point_is_refused() {
    let edits: [fn(&mut [u8]); 2] = [|s| s[P384_LEN - 1] ^= 1, |s| s[0] = 0x02];
    for edit in edits {
        let mut share = client_share();
        edit(&mut share);
        assert_eq!(server_refusal(&share), invalid_key_share());

        let (client, server) = exchange();
        let mut share = server.pub_key;
        edit(&mut share);
        assert_eq!(client.complete(&share).err(), invalid_key_share());
    }
}

/// Regression guard: an encapsulation key with coefficients of q or more.
#[test]
fn bad_mlkem_encapsulation_key_is_refused() {
    let mut share = client_share();
    share[P384_LEN..P384_LEN + 1536].fill(0xFF);
    assert_eq!(server_refusal(&share), invalid_key_share());
}

#[test]
fn corrupted_ciphertext_gives_a_different_secret() {
    let (client, server) = exchange();
    let mut share = server.pub_key;
    share[P384_LEN + 10] ^= 1;
    let secret = client.complete(&share).unwrap();
    let ours = secret.secret_bytes();
    let theirs = server.secret.secret_bytes();
    assert_eq!(ours.len(), SECRET_LEN);
    assert_eq!(ours[..48], theirs[..48]);
    assert_ne!(ours[48..], theirs[48..]);
}

#[test]
fn strict_check_accepts_the_1024_provider_and_refuses_classical() {
    let provider = hybrid_provider_1024();
    let posture = provider_posture(&provider);
    assert!(posture.offers_hybrid);
    assert_eq!(posture.first_group, "SecP384r1MLKEM1024");
    assert!(enforce_provider("t", true, &provider).is_ok());

    let classical = CryptoProvider {
        kx_groups: vec![X25519],
        ..hybrid_provider_1024()
    };
    assert!(enforce_provider("t", true, &classical).is_err());
}
