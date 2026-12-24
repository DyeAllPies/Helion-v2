//! Job log storage, PG reconciliation, and secret scrubbing.
//!
//! Replaces `internal/logstore` (frozen on the `v2` branch): `store.go` →
//! [`store`], `reconciler.go` → [`reconciler`], `scrub.go` → [`scrub`].
//! Backed by [`helion_persistence::Store`] (`redb`) rather than BadgerDB —
//! see `docs/architecture/rust-rewrite.md`.

mod error;
mod reconciler;
mod scrub;
mod store;

pub use error::{Error, Result};
pub use reconciler::{
    spawn, sweep_once, ConfirmError, LogEntryKey, PgLogConfirmer, ReconcilerConfig,
    ReconcilerHandle,
};
pub use scrub::{scrub as scrub_chunk, ScrubbingStore, SecretsLookup, REDACTED_SENTINEL};
pub use store::{
    select_run, LogEntry, LogStore, MemLogStore, PersistentLogStore, Reconcilable, RunLog,
};
