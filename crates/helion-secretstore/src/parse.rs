//! Operator-supplied KEK parsing (hex or base64).

use crate::error::{Error, Result};
use crate::keyring::KEK_SIZE;

/// Decodes a KEK from an operator-supplied string. Accepts 64-character hex
/// or standard/URL-safe base64 (padded or not) that decodes to exactly
/// [`KEK_SIZE`] bytes. Rejects anything else.
///
/// Raw env-var bytes are deliberately not accepted: encoding across shells
/// and container runtimes is unreliable for non-ASCII content, while
/// hex/base64 are terminal-safe.
pub fn parse_kek(input: &str) -> Result<Vec<u8>> {
    let input = input.trim();
    if input.is_empty() {
        return Err(Error::InvalidKek("empty".into()));
    }

    if input.len() == 2 * KEK_SIZE {
        if let Ok(decoded) = hex::decode(input) {
            return validate(decoded);
        }
    }

    use base64::Engine;
    for engine in [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::STANDARD_NO_PAD,
        base64::engine::general_purpose::URL_SAFE,
        base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ] {
        if let Ok(decoded) = engine.decode(input) {
            if decoded.len() == KEK_SIZE {
                return validate(decoded);
            }
        }
    }

    Err(Error::InvalidKek(
        "expected 64-char hex or base64-encoded 32 bytes".into(),
    ))
}

fn validate(decoded: Vec<u8>) -> Result<Vec<u8>> {
    if decoded.iter().all(|&b| b == 0) {
        return Err(Error::InvalidKek(
            "all-zero bytes rejected (looks like uninitialised memory)".into(),
        ));
    }
    Ok(decoded)
}
