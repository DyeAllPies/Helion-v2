//! `helion-registry` — dataset/model metadata registry. Replaces
//! `internal/registry` (frozen on the `v2` branch).
//!
//! Design (ported from `types.go`'s module doc comment): metadata only.
//! Registered entries carry a URI pointing at the actual bytes in the
//! artifact store (`internal/artifacts`, not yet ported — out of scope of
//! this crate). Entries are immutable once registered — version bumps
//! create a new entry rather than mutating an existing one.
//!
//! [`record`] holds the persisted [`record::Dataset`]/[`record::Model`]
//! shapes (prost messages, standing in for the not-yet-generated
//! `coordinatorpb` equivalents — see that module's doc comment).
//! [`validate`] is the submit-time validation Go's REST handler runs
//! before persistence. [`store::RegistryStore`] is the
//! `helion-persistence`-backed store satisfying both dataset and model
//! operations, ported from `store.go`/`badger.go`.
//!
//! Out of scope: REST handlers (not yet ported) and `BuildWorkflowLineage`
//! (`helion-scheduler`'s territory once `helion-scheduler::workflow`'s
//! job-spec fields land — see that crate's doc comment).

pub mod record;
pub mod store;
pub mod validate;

pub use record::{Dataset, DatasetRef, Model};
pub use store::{RegistryError, RegistryStore, Result};
pub use validate::{validate_dataset, validate_model, ValidationError};
