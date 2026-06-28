//! FIDO2 / WebAuthn credential storage and session state for admin
//! endpoints (feature 34). Replaces Go's `internal/webauthn`.
//!
//! ## Role
//!
//! Feature 27 raises authentication to cert-mTLS; feature 33 binds a
//! JWT to a specific cert CN. But the browser is still a trusted
//! runtime — a malicious extension, a compromised dashboard
//! dependency, or an RCE against the browser process can all reuse the
//! installed cert to sign arbitrary requests. WebAuthn moves the key
//! into a hardware authenticator (YubiKey, Secure Enclave, Windows
//! Hello TPM) that requires physical user interaction for each
//! signature, so a compromised browser can no longer silently
//! authenticate.
//!
//! This crate owns:
//! - [`CredentialRecord`] — the on-disk view of a registered credential.
//! - [`CredentialStore`] — persisted credentials keyed by credential ID,
//!   with per-operator lookup, plus its [`MemStore`] and [`RedbStore`]
//!   implementations.
//! - [`SessionStore`] — short-lived begin/finish ceremony state.
//! - [`Tier`] — `HELION_AUTH_WEBAUTHN_REQUIRED` enforcement-tier parsing.
//!
//! ## Safety properties
//!
//! 1. **Hardware-bound signatures** — the authenticator's private key
//!    never leaves the device.
//! 2. **Replay-resistance** — [`credential::verify_not_replay`] rejects
//!    any assertion whose signature counter hasn't strictly advanced
//!    (WebAuthn spec §7.2).
//! 3. **User-handle privacy** — [`user_handle_for`] derives an opaque
//!    handle from the operator subject rather than persisting the
//!    subject itself in the wire-visible handle (spec §5.4.3).
//!
//! ## Deferred to Phase 4 (`helion-api`)
//!
//! The actual register/login ceremony — `BeginRegistration`/
//! `FinishLogin` and the `webauthn.User` adapter the go-webauthn
//! library required — depends on whichever Rust ceremony crate Phase 4
//! picks (e.g. `webauthn-rs`). That crate's session-data and
//! user-trait shapes are pre-1.0 and not guessed at here; this crate
//! only ports the storage and session-bookkeeping primitives those
//! handlers will sit on top of, via [`SessionStore<T>`]'s generic
//! payload type.

pub mod credential;
pub mod error;
pub mod redb_store;
pub mod session;
pub mod store;
pub mod tier;

#[cfg(test)]
mod test_support;

pub use credential::{
    decode_credential_id, encode_credential_id, user_handle_for, Credential, CredentialRecord,
};
pub use error::{Error, Result};
pub use redb_store::RedbStore;
pub use session::{SessionPurpose, SessionStore};
pub use store::{CredentialStore, MemStore};
pub use tier::Tier;
