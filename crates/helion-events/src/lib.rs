//! In-memory pub/sub event bus, replacing Go's `internal/events`.

mod bus;
pub mod topics;

pub use bus::{Event, EventBus, Subscription};
