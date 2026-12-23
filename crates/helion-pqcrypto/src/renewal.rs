//! When a machine certificate is due for replacement. Callers own the sleeping
//! (this crate has no async runtime): they ask [`renew_at`], and renew once the
//! wall clock has passed it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

/// How long a caller waits before trying again after a failed renewal.
pub const RENEWAL_RETRY: Duration = Duration::from_secs(60);

/// The `notAfter` of the first certificate in `cert_pem`.
pub fn not_after(cert_pem: &str) -> Result<SystemTime> {
    let first = pem::parse_many(cert_pem)
        .map_err(|e| Error::Pem(e.to_string()))?
        .into_iter()
        .find(|p| p.tag() == "CERTIFICATE")
        .ok_or_else(|| Error::InvalidInput("no certificate in PEM".to_string()))?;
    let (_, cert) = x509_parser::parse_x509_certificate(first.contents())
        .map_err(|e| Error::InvalidInput(format!("certificate parse: {e}")))?;
    let secs = cert.validity().not_after.timestamp();
    let secs = u64::try_from(secs)
        .map_err(|_| Error::InvalidInput("certificate notAfter is before the epoch".to_string()))?;
    Ok(UNIX_EPOCH + Duration::from_secs(secs))
}

/// The midpoint between now and the certificate's `notAfter`; now when it has
/// already expired.
pub fn renew_at(cert_pem: &str) -> Result<SystemTime> {
    let now = SystemTime::now();
    let end = not_after(cert_pem)?;
    Ok(match end.duration_since(now) {
        Ok(left) => now + left / 2,
        Err(_) => now,
    })
}

/// True once the certificate's `notAfter` has passed.
pub fn is_expired(cert_pem: &str) -> Result<bool> {
    Ok(SystemTime::now() >= not_after(cert_pem)?)
}
