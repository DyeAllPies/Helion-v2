//! Durable, tamper-evident audit log (replaces `internal/audit`).
//!
//! [`Logger`] writes structured [`Event`]s to the same `helion-persistence`
//! store the rest of the coordinator uses, keyed so a prefix scan returns
//! them in chronological order. [`daily_root`] adds an optional Merkle-chain
//! integrity layer on top: once a day, that day's events are hashed into a
//! tree whose root chains to the previous day's, so retroactive tampering
//! with any past event is detectable without re-verifying every row.

mod error;
mod event;
mod event_type;
mod logger;
mod merkle;
mod signing;

pub mod daily_root;

pub use daily_root::{
    verify_event_proof, AuditVerifyReport, ChainVerifyResult, DailyRoot, EventProof,
};
pub use error::{Error, Result};
pub use event::Event;
pub use event_type::EventType;
pub use logger::{Logger, Query};
pub use signing::{
    root_signing_bytes, verify_root_signature, AuditPublicKeys, AuditSigner, RootSignature,
    ROOT_SIGN_DOMAIN,
};
