//! ML-DSA co-signature carried inside the X.509 certificate (#200).
//!
//! The ML-DSA half of a certificate lives in the certificate itself, in the
//! X.509 alternative-signature extensions, so any verifier can check it
//! without an out-of-band map.
//!
//! # Wire format
//!
//! * Root CA certificate: extension `2.5.29.72`, non-critical. Its value is a
//!   SubjectPublicKeyInfo DER
//!   `SEQUENCE { SEQUENCE { OID <ml-dsa-65|ml-dsa-87> } BIT STRING (0 unused bits) <public key bytes> }`.
//!   The AlgorithmIdentifier has NO parameters. OIDs (FIPS 204 / NIST CSOR):
//!   ML-DSA-65 `2.16.840.1.101.3.4.3.18`, ML-DSA-87 `2.16.840.1.101.3.4.3.19`
//!   (the digits equal `const-oid` 0.10.2 `db::fips204::ID_ML_DSA_65` / `_87`).
//! * Leaf certificate (node, coordinator, operator): extension `2.5.29.73` is
//!   an AlgorithmIdentifier DER (same OID rule, no parameters); extension
//!   `2.5.29.74` is a BIT STRING DER (0 unused bits) holding the raw ML-DSA
//!   signature. Both are non-critical.
//! * The ML-DSA signature is pure ML-DSA with an empty context, over the DER
//!   TBSCertificate with the `2.5.29.74` Extension removed and every
//!   enclosing length re-encoded (the X.509 alternative-signature rule). The
//!   ECDSA signature covers the whole TBS, `2.5.29.74` included.
//!
//! Every parser here is strict DER: definite lengths only, minimal length
//! encoding, no high-tag-number form. Every malformed or ambiguous input is an
//! `Err`; nothing falls through to accept.

use rcgen::CustomExtension;
use x509_parser::asn1_rs::Oid;
use x509_parser::prelude::FromDer;

use crate::error::{Error, Result};
use crate::mldsa::MlDsaPublicKey;
use crate::paramset::PqcDsa;

/// `2.5.29.72`: the CA's ML-DSA public key (root cert only).
pub const OID_ALT_PUBLIC_KEY: &[u64] = &[2, 5, 29, 72];
/// `2.5.29.73`: the AlgorithmIdentifier of the ML-DSA co-signature (leaf).
pub const OID_ALT_SIG_ALGORITHM: &[u64] = &[2, 5, 29, 73];
/// `2.5.29.74`: the ML-DSA co-signature value (leaf).
pub const OID_ALT_SIG_VALUE: &[u64] = &[2, 5, 29, 74];
/// ML-DSA-65 `2.16.840.1.101.3.4.3.18`.
pub const OID_ML_DSA_65: &[u64] = &[2, 16, 840, 1, 101, 3, 4, 3, 18];
/// ML-DSA-87 `2.16.840.1.101.3.4.3.19`.
pub const OID_ML_DSA_87: &[u64] = &[2, 16, 840, 1, 101, 3, 4, 3, 19];

/// DER content bytes (no tag, no length) of the OIDs above.
const OID_ML_DSA_65_CONTENT: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12];
const OID_ML_DSA_87_CONTENT: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x13];
const OID_ALT_SIG_VALUE_CONTENT: &[u8] = &[0x55, 0x1d, 0x4a];

const TAG_BIT_STRING: u8 = 0x03;
const TAG_OID: u8 = 0x06;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_EXTENSIONS: u8 = 0xA3;

/// Result of checking a leaf's co-signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafCosign {
    /// Neither `2.5.29.73` nor `2.5.29.74` is present.
    Absent,
    /// Both are present and the ML-DSA signature verified under the anchor.
    Verified,
}

fn bad(msg: &str) -> Error {
    Error::InvalidInput(format!("ML-DSA co-signature: {msg}"))
}

fn oid_content(dsa: PqcDsa) -> &'static [u8] {
    match dsa {
        PqcDsa::MlDsa65 => OID_ML_DSA_65_CONTENT,
        PqcDsa::MlDsa87 => OID_ML_DSA_87_CONTENT,
    }
}

fn dsa_from_oid_content(content: &[u8]) -> Result<PqcDsa> {
    if content == OID_ML_DSA_65_CONTENT {
        Ok(PqcDsa::MlDsa65)
    } else if content == OID_ML_DSA_87_CONTENT {
        Ok(PqcDsa::MlDsa87)
    } else {
        Err(bad("unknown algorithm OID"))
    }
}

fn oid(arcs: &[u64]) -> Result<Oid<'static>> {
    Oid::from(arcs).map_err(|_| bad("invalid OID constant"))
}

/// DER length octets for `n`.
fn der_len(n: usize) -> Vec<u8> {
    if n < 0x80 {
        // In range: n < 0x80.
        return vec![n as u8];
    }
    let be: Vec<u8> = n
        .to_be_bytes()
        .iter()
        .copied()
        .skip_while(|b| *b == 0)
        .collect();
    // In range: a usize has at most 8 significant bytes.
    let mut out = vec![0x80 | (be.len() as u8)];
    out.extend_from_slice(&be);
    out
}

fn write_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&der_len(content.len()));
    out.extend_from_slice(content);
    out
}

/// Reads one strict-DER TLV from the front of `buf`: `(tag, content, rest)`.
fn read_tlv(buf: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let tag = *buf.first().ok_or_else(|| bad("empty TLV"))?;
    if tag & 0x1f == 0x1f {
        return Err(bad("high-tag-number form"));
    }
    let first = *buf.get(1).ok_or_else(|| bad("truncated length"))?;
    let (len, hdr) = if first < 0x80 {
        (usize::from(first), 2usize)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 {
            return Err(bad("indefinite length"));
        }
        if n > 4 {
            return Err(bad("length too large"));
        }
        let bytes = buf.get(2..2 + n).ok_or_else(|| bad("truncated length"))?;
        if bytes.first() == Some(&0) {
            return Err(bad("non-minimal length"));
        }
        let mut len = 0usize;
        for b in bytes {
            len = (len << 8) | usize::from(*b);
        }
        if len < 0x80 {
            return Err(bad("non-minimal length"));
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len).ok_or_else(|| bad("length overflow"))?;
    let content = buf
        .get(hdr..end)
        .ok_or_else(|| bad("length exceeds buffer"))?;
    let rest = buf.get(end..).ok_or_else(|| bad("length exceeds buffer"))?;
    Ok((tag, content, rest))
}

/// The prefix of `buf` that was consumed to leave `rest` (its suffix).
fn consumed<'a>(buf: &'a [u8], rest: &[u8]) -> &'a [u8] {
    buf.get(..buf.len().saturating_sub(rest.len()))
        .unwrap_or(&[])
}

/// Reads exactly one TLV with `tag` and nothing after it; returns its content.
fn read_exact(buf: &[u8], tag: u8, what: &str) -> Result<Vec<u8>> {
    let (t, content, rest) = read_tlv(buf)?;
    if t != tag || !rest.is_empty() {
        return Err(bad(what));
    }
    Ok(content.to_vec())
}

fn algorithm_identifier(dsa: PqcDsa) -> Vec<u8> {
    write_tlv(TAG_SEQUENCE, &write_tlv(TAG_OID, oid_content(dsa)))
}

fn bit_string(payload: &[u8]) -> Vec<u8> {
    let mut content = vec![0u8];
    content.extend_from_slice(payload);
    write_tlv(TAG_BIT_STRING, &content)
}

/// `2.5.29.72` extension (root CA cert) carrying `key`.
pub fn alt_public_key_extension(key: &MlDsaPublicKey) -> CustomExtension {
    let mut spki = algorithm_identifier(key.dsa());
    spki.extend_from_slice(&bit_string(&key.to_bytes()));
    CustomExtension::from_oid_content(OID_ALT_PUBLIC_KEY, write_tlv(TAG_SEQUENCE, &spki))
}

/// `2.5.29.73` extension (leaf cert) naming the co-signature algorithm.
pub fn alt_signature_algorithm_extension(dsa: PqcDsa) -> CustomExtension {
    CustomExtension::from_oid_content(OID_ALT_SIG_ALGORITHM, algorithm_identifier(dsa))
}

/// `2.5.29.74` extension (leaf cert) carrying the raw ML-DSA signature.
pub fn alt_signature_value_extension(signature: &[u8]) -> CustomExtension {
    CustomExtension::from_oid_content(OID_ALT_SIG_VALUE, bit_string(signature))
}

/// The DER TBSCertificate of `cert_der` with its single `2.5.29.74` Extension
/// removed and every enclosing length re-encoded: the message the ML-DSA
/// co-signature covers. Zero or several `2.5.29.74` extensions, a TBS whose
/// `[3]` extensions field is not last, and any non-DER encoding are errors.
pub fn tbs_without_alt_signature(cert_der: &[u8]) -> Result<Vec<u8>> {
    let (tag, outer, rest) = read_tlv(cert_der)?;
    if tag != TAG_SEQUENCE || !rest.is_empty() {
        return Err(bad("certificate is not one SEQUENCE"));
    }
    let (tbs_tag, tbs_content, after_tbs) = read_tlv(outer)?;
    if tbs_tag != TAG_SEQUENCE {
        return Err(bad("first certificate field is not the TBS SEQUENCE"));
    }
    let tbs_raw = consumed(outer, after_tbs);

    // (tag, content, raw TLV) of each TBS field.
    let mut fields: Vec<(u8, &[u8], &[u8])> = Vec::new();
    let mut cur = tbs_content;
    while !cur.is_empty() {
        let (t, c, r) = read_tlv(cur)?;
        fields.push((t, c, consumed(cur, r)));
        cur = r;
    }
    let (last, head) = fields.split_last().ok_or_else(|| bad("empty TBS"))?;
    if last.0 != TAG_EXTENSIONS || head.iter().any(|f| f.0 == TAG_EXTENSIONS) {
        return Err(bad("TBS extensions field is not the last field"));
    }
    let ext_seq = read_exact(last.1, TAG_SEQUENCE, "extensions are not one SEQUENCE")?;

    // (raw Extension TLV, is it 2.5.29.74).
    let mut exts: Vec<(&[u8], bool)> = Vec::new();
    let mut cur: &[u8] = &ext_seq;
    while !cur.is_empty() {
        let (t, c, r) = read_tlv(cur)?;
        if t != TAG_SEQUENCE {
            return Err(bad("extension is not a SEQUENCE"));
        }
        let (ot, oc, _) = read_tlv(c)?;
        if ot != TAG_OID {
            return Err(bad("extension has no OID"));
        }
        exts.push((consumed(cur, r), oc == OID_ALT_SIG_VALUE_CONTENT));
        cur = r;
    }
    if exts.iter().filter(|e| e.1).count() != 1 {
        return Err(bad(
            "certificate must carry exactly one 2.5.29.74 extension",
        ));
    }

    let build = |drop_alt_sig: bool| -> Vec<u8> {
        let mut e = Vec::new();
        for (raw, is_alt) in &exts {
            if drop_alt_sig && *is_alt {
                continue;
            }
            e.extend_from_slice(raw);
        }
        let mut t = Vec::new();
        for f in head {
            t.extend_from_slice(f.2);
        }
        t.extend_from_slice(&write_tlv(TAG_EXTENSIONS, &write_tlv(TAG_SEQUENCE, &e)));
        write_tlv(TAG_SEQUENCE, &t)
    };
    // Guard against a length-encoding or parser difference between this
    // reader and the one that verifies the ECDSA signature.
    if build(false) != tbs_raw {
        return Err(bad("TBS does not re-encode identically"));
    }
    Ok(build(true))
}

/// The ML-DSA key a CA certificate declares in `2.5.29.72`: `Ok(None)` only
/// when the extension is absent; a present but malformed one is an error.
pub fn parse_anchor_public_key(cert_der: &[u8]) -> Result<Option<MlDsaPublicKey>> {
    let (rest, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der)
        .map_err(|e| Error::InvalidInput(format!("parse cert DER: {e}")))?;
    if !rest.is_empty() {
        return Err(bad("trailing bytes after certificate"));
    }
    let ext = cert
        .tbs_certificate
        .get_extension_unique(&oid(OID_ALT_PUBLIC_KEY)?)
        .map_err(|e| Error::InvalidInput(format!("2.5.29.72: {e}")))?;
    let Some(ext) = ext else {
        return Ok(None);
    };
    let spki = read_exact(ext.value, TAG_SEQUENCE, "2.5.29.72 is not one SEQUENCE")?;
    let (alg_tag, alg, bits) = read_tlv(&spki)?;
    if alg_tag != TAG_SEQUENCE {
        return Err(bad("2.5.29.72 algorithm is not a SEQUENCE"));
    }
    let oid_bytes = read_exact(
        alg,
        TAG_OID,
        "2.5.29.72 algorithm has parameters or is not an OID",
    )?;
    let dsa = dsa_from_oid_content(&oid_bytes)?;
    let bits = read_exact(bits, TAG_BIT_STRING, "2.5.29.72 key is not one BIT STRING")?;
    match bits.split_first() {
        Some((0, key)) => Ok(Some(MlDsaPublicKey::from_bytes(dsa, key)?)),
        _ => Err(bad("2.5.29.72 BIT STRING has unused bits or is empty")),
    }
}

/// Checks the ML-DSA co-signature of a leaf certificate against `anchor`, the
/// CA key the caller holds. A `2.5.29.72` on the leaf is ignored: the anchor is
/// only ever the argument.
pub fn verify_leaf(cert_der: &[u8], anchor: &MlDsaPublicKey) -> Result<LeafCosign> {
    let (rest, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der)
        .map_err(|e| Error::InvalidInput(format!("parse cert DER: {e}")))?;
    if !rest.is_empty() {
        return Err(bad("trailing bytes after certificate"));
    }
    cert.tbs_certificate
        .extensions_map()
        .map_err(|e| Error::InvalidInput(format!("certificate extensions: {e}")))?;
    let alg_ext = cert
        .tbs_certificate
        .get_extension_unique(&oid(OID_ALT_SIG_ALGORITHM)?)
        .map_err(|e| Error::InvalidInput(format!("2.5.29.73: {e}")))?;
    let sig_ext = cert
        .tbs_certificate
        .get_extension_unique(&oid(OID_ALT_SIG_VALUE)?)
        .map_err(|e| Error::InvalidInput(format!("2.5.29.74: {e}")))?;
    let (alg_ext, sig_ext) = match (alg_ext, sig_ext) {
        (None, None) => return Ok(LeafCosign::Absent),
        (Some(a), Some(s)) => (a, s),
        _ => return Err(bad("exactly one of 2.5.29.73 / 2.5.29.74 is present")),
    };

    let alg = read_exact(alg_ext.value, TAG_SEQUENCE, "2.5.29.73 is not one SEQUENCE")?;
    let oid_bytes = read_exact(&alg, TAG_OID, "2.5.29.73 has parameters or is not an OID")?;
    let dsa = dsa_from_oid_content(&oid_bytes)?;
    if dsa != anchor.dsa() {
        return Err(bad("co-signature level differs from the anchor's"));
    }
    let bits = read_exact(
        sig_ext.value,
        TAG_BIT_STRING,
        "2.5.29.74 is not one BIT STRING",
    )?;
    let sig = match bits.split_first() {
        Some((0, sig)) => sig,
        _ => return Err(bad("2.5.29.74 BIT STRING has unused bits or is empty")),
    };

    let tbs = tbs_without_alt_signature(cert_der)?;
    anchor.verify(&tbs, sig).map_err(|_| Error::MlDsaVerify)?;
    Ok(LeafCosign::Verified)
}
