//! PKCS#12 bundle for an operator client certificate, in the same profile as
//! Go's `pkcs12.Modern2023`: PBES2 (PBKDF2-HMAC-SHA256, AES-256-CBC) for the
//! cert and key bags, an HMAC-SHA256 integrity MAC, 2048 iterations.
//!
//! The DER is written by hand. Errors never carry the password or the key.

use std::num::NonZeroU32;

use aws_lc_rs::cipher::{EncryptionContext, PaddedBlockEncryptingKey, UnboundCipherKey, AES_256};
use aws_lc_rs::iv::FixedLength;
use aws_lc_rs::{digest, hmac, pbkdf2, rand};
use time::OffsetDateTime;
use zeroize::Zeroizing;

use crate::error::{Error, Result};

const ITERATIONS: u32 = 2048;

const OID_DATA: &[u64] = &[1, 2, 840, 113549, 1, 7, 1];
const OID_ENCRYPTED_DATA: &[u64] = &[1, 2, 840, 113549, 1, 7, 6];
const OID_PBES2: &[u64] = &[1, 2, 840, 113549, 1, 5, 13];
const OID_PBKDF2: &[u64] = &[1, 2, 840, 113549, 1, 5, 12];
const OID_HMAC_SHA256: &[u64] = &[1, 2, 840, 113549, 2, 9];
const OID_AES256_CBC: &[u64] = &[2, 16, 840, 1, 101, 3, 4, 1, 42];
const OID_SHA256: &[u64] = &[2, 16, 840, 1, 101, 3, 4, 2, 1];
const OID_CERT_BAG: &[u64] = &[1, 2, 840, 113549, 1, 12, 10, 1, 3];
const OID_SHROUDED_KEY_BAG: &[u64] = &[1, 2, 840, 113549, 1, 12, 10, 1, 2];
const OID_X509_CERTIFICATE: &[u64] = &[1, 2, 840, 113549, 1, 9, 22, 1];
const OID_LOCAL_KEY_ID: &[u64] = &[1, 2, 840, 113549, 1, 9, 21];

/// What an audit record or a reply says about an issued certificate.
pub struct OperatorCertFacts {
    /// Lowercase hex SHA-256 of the certificate DER.
    pub fingerprint_hex: String,
    pub not_before: OffsetDateTime,
    pub not_after: OffsetDateTime,
}

/// Reads the fingerprint and validity window of a PEM certificate.
pub fn cert_facts(cert_pem: &str) -> Result<OperatorCertFacts> {
    let pem_obj = pem::parse(cert_pem).map_err(|e| Error::Pem(e.to_string()))?;
    let (_, cert) = x509_parser::parse_x509_certificate(pem_obj.contents())
        .map_err(|e| Error::InvalidInput(format!("parse certificate: {e}")))?;
    let fingerprint_hex = digest::digest(&digest::SHA256, pem_obj.contents())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(OperatorCertFacts {
        fingerprint_hex,
        not_before: cert.validity().not_before.to_datetime(),
        not_after: cert.validity().not_after.to_datetime(),
    })
}

/// Encodes `cert_pem` and its PKCS#8 `key_pem` as a password-protected
/// PKCS#12 file. A password with a character above U+FFFF is refused, since
/// the MAC key derivation takes a BMPString.
pub fn encode(cert_pem: &str, key_pem: &str, password: &str) -> Result<Vec<u8>> {
    let mac_password = bmp_password(password)?;
    let cert = pem::parse(cert_pem).map_err(|e| Error::Pem(e.to_string()))?;
    // The parse error is dropped: it could quote the key.
    let key = pem::parse(key_pem).map_err(|_| Error::Pem("private key".into()))?;
    if key.tag() != "PRIVATE KEY" {
        return Err(Error::InvalidInput("private key must be PKCS#8".into()));
    }
    let key_der = Zeroizing::new(key.into_contents());
    let cert_der = cert.contents();

    let local_key_id = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, cert_der);
    let attributes = tlv(
        0x31,
        &sequence(&[
            &oid(OID_LOCAL_KEY_ID),
            &tlv(0x31, &octet_string(local_key_id.as_ref())),
        ]),
    );
    let safe_bag =
        |bag_id: &[u64], value: &[u8]| sequence(&[&oid(bag_id), &explicit0(value), &attributes]);

    // certContent: an EncryptedData holding the cert bag.
    let cert_bag = sequence(&[
        &oid(OID_X509_CERTIFICATE),
        &explicit0(&octet_string(cert_der)),
    ]);
    let cert_safe = sequence(&[&safe_bag(OID_CERT_BAG, &cert_bag)]);
    let (cert_alg, cert_ciphertext) = encrypt(password, &cert_safe)?;
    let cert_content = sequence(&[
        &oid(OID_ENCRYPTED_DATA),
        &explicit0(&sequence(&[
            &integer(0),
            &sequence(&[&oid(OID_DATA), &cert_alg, &tlv(0x80, &cert_ciphertext)]),
        ])),
    ]);

    // keyContent: plain data holding the shrouded key bag.
    let (key_alg, key_ciphertext) = encrypt(password, &key_der)?;
    let key_bag = sequence(&[&key_alg, &octet_string(&key_ciphertext)]);
    let key_safe = sequence(&[&safe_bag(OID_SHROUDED_KEY_BAG, &key_bag)]);
    let key_content = data_content(&key_safe);

    let auth_safe = sequence(&[&cert_content, &key_content]);

    let mac_salt = random_16()?;
    let mac_key = mac_key(&mac_password, &mac_salt);
    let tag = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, mac_key.as_ref()),
        &auth_safe,
    );
    let mac_data = sequence(&[
        &sequence(&[&sequence(&[&oid(OID_SHA256)]), &octet_string(tag.as_ref())]),
        &octet_string(&mac_salt),
        &integer(ITERATIONS),
    ]);

    Ok(sequence(&[
        &integer(3),
        &data_content(&auth_safe),
        &mac_data,
    ]))
}

/// The password as UTF-16BE with a two-byte NUL terminator.
fn bmp_password(password: &str) -> Result<Zeroizing<Vec<u8>>> {
    if password.chars().any(|c| u32::from(c) > 0xFFFF) {
        return Err(Error::InvalidInput(
            "PKCS#12 password must not contain characters above U+FFFF".into(),
        ));
    }
    let mut out = Zeroizing::new(Vec::with_capacity(password.len() * 2 + 2));
    for unit in password.encode_utf16() {
        out.extend_from_slice(&unit.to_be_bytes());
    }
    out.extend_from_slice(&[0, 0]);
    Ok(out)
}

/// RFC 7292 appendix B with SHA-256 and ID 3 (MAC key). The 32-byte output
/// is one hash block, so the appendix's block-chaining step never runs.
fn mac_key(bmp_password: &[u8], salt: &[u8]) -> Zeroizing<[u8; 32]> {
    const BLOCK: usize = 64;
    let password_len = bmp_password.len().div_ceil(BLOCK) * BLOCK;
    let mut input = Zeroizing::new(Vec::with_capacity(2 * BLOCK + password_len));
    input.extend_from_slice(&[3u8; BLOCK]);
    input.extend(salt.iter().cycle().take(BLOCK));
    input.extend(bmp_password.iter().cycle().take(password_len));

    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(digest::digest(&digest::SHA256, &input).as_ref());
    for _ in 1..ITERATIONS {
        let next = digest::digest(&digest::SHA256, out.as_ref());
        out.copy_from_slice(next.as_ref());
    }
    out
}

/// PBES2 encryption under a fresh salt and IV; returns the AlgorithmIdentifier
/// and the ciphertext. PBKDF2 takes the password's UTF-8 bytes.
fn encrypt(password: &str, plaintext: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let failed = |_| Error::InvalidInput("PKCS#12 encryption failed".into());
    let salt = random_16()?;
    let iv = random_16()?;

    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(ITERATIONS).expect("non-zero iteration count"),
        &salt,
        password.as_bytes(),
        key.as_mut(),
    );
    let cipher = UnboundCipherKey::new(&AES_256, key.as_ref())
        .and_then(PaddedBlockEncryptingKey::cbc_pkcs7)
        .map_err(failed)?;
    let mut buffer = plaintext.to_vec();
    cipher
        .less_safe_encrypt(&mut buffer, EncryptionContext::Iv128(FixedLength::from(iv)))
        .map_err(failed)?;

    let kdf = sequence(&[
        &oid(OID_PBKDF2),
        &sequence(&[
            &octet_string(&salt),
            &integer(ITERATIONS),
            &sequence(&[&oid(OID_HMAC_SHA256)]),
        ]),
    ]);
    let scheme = sequence(&[&oid(OID_AES256_CBC), &octet_string(&iv)]);
    let algorithm = sequence(&[&oid(OID_PBES2), &sequence(&[&kdf, &scheme])]);
    Ok((algorithm, buffer))
}

fn random_16() -> Result<[u8; 16]> {
    let mut out = [0u8; 16];
    rand::fill(&mut out).map_err(|_| Error::InvalidInput("random generator failed".into()))?;
    Ok(out)
}

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    if content.len() < 0x80 {
        out.push(content.len() as u8);
    } else {
        let bytes = content.len().to_be_bytes();
        let skip = bytes.iter().take_while(|&&b| b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(content);
    out
}

fn sequence(parts: &[&[u8]]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

/// `[0] EXPLICIT`.
fn explicit0(inner: &[u8]) -> Vec<u8> {
    tlv(0xA0, inner)
}

fn octet_string(bytes: &[u8]) -> Vec<u8> {
    tlv(0x04, bytes)
}

/// ContentInfo of type `data`.
fn data_content(bytes: &[u8]) -> Vec<u8> {
    sequence(&[&oid(OID_DATA), &explicit0(&octet_string(bytes))])
}

fn integer(value: u32) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = bytes.iter().take(3).take_while(|&&b| b == 0).count();
    let mut content = bytes[skip..].to_vec();
    if content[0] & 0x80 != 0 {
        content.insert(0, 0);
    }
    tlv(0x02, &content)
}

fn oid(arcs: &[u64]) -> Vec<u8> {
    let mut content = Vec::new();
    let first = arcs[0] * 40 + arcs[1];
    for &arc in std::iter::once(&first).chain(&arcs[2..]) {
        let mut shift = 63;
        while shift > 0 && arc >> shift == 0 {
            shift -= 7;
        }
        while shift > 0 {
            content.push(0x80 | ((arc >> shift) & 0x7F) as u8);
            shift -= 7;
        }
        content.push((arc & 0x7F) as u8);
    }
    tlv(0x06, &content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CA;
    use time::Duration as TimeDuration;

    fn issue_one_day() -> crate::ca::IssuedCert {
        CA::new(None)
            .unwrap()
            .issue_operator_cert("alice@ops", Some(TimeDuration::days(1)))
            .unwrap()
    }

    /// The password goes in on stdin: never in argv, and as its own UTF-8
    /// bytes, which an environment variable does not keep on Windows.
    fn openssl_reads(path: &std::path::Path, password: &str) -> std::process::Output {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = std::process::Command::new("openssl")
            .args(["pkcs12", "-nodes", "-passin", "stdin", "-in"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run openssl");
        writeln!(child.stdin.take().expect("piped stdin"), "{password}").unwrap();
        child.wait_with_output().expect("openssl output")
    }

    fn without_whitespace(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn p12_opens_in_openssl() {
        let issued = issue_one_day();
        // Non-ASCII, so the two password encodings differ by more than padding.
        for password in ["correct horse battery", "p\u{e4}ssw\u{f6}rd-\u{20ac}"] {
            let p12 = encode(&issued.cert_pem, &issued.key_pem, password).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("operator.p12");
            std::fs::write(&path, p12).unwrap();

            let out = openssl_reads(&path, password);
            assert!(
                out.status.success(),
                "openssl for {password:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(text.contains("PRIVATE KEY"));
            let cert_body: String = issued
                .cert_pem
                .lines()
                .filter(|l| !l.starts_with("-----"))
                .collect();
            assert!(without_whitespace(&text).contains(&without_whitespace(&cert_body)));

            assert!(!openssl_reads(&path, "not the password").status.success());
        }
    }

    #[test]
    fn p12_refuses_a_password_outside_the_bmp() {
        let issued = issue_one_day();
        let got = encode(&issued.cert_pem, &issued.key_pem, "password\u{1f511}");
        assert!(matches!(got, Err(Error::InvalidInput(_))));
    }

    #[test]
    fn cert_facts_reads_validity_and_fingerprint() {
        let facts = cert_facts(&issue_one_day().cert_pem).unwrap();
        assert_eq!(facts.not_after - facts.not_before, TimeDuration::days(1));
        assert_eq!(facts.fingerprint_hex.len(), 64);
        assert!(facts.fingerprint_hex.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
