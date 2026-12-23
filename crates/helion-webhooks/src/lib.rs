//! Webhook registration + event-bus delivery, replacing `internal/webhooks`
//! (issue #9).
//!
//! A webhook subscribes to one or more event-bus topics (the same topics
//! the dashboard's `/ws` stream uses — see `helion_events::topics`) and
//! receives a signed HTTP POST for every matching event, via [`Dispatcher`].
//! Secrets are never returned by [`WebhookStore`]'s read paths in API
//! responses — see `helion-api`'s webhook handlers — only used
//! server-side to compute the HMAC-SHA256 delivery signature.

mod dispatch;
mod egress;
mod record;
mod store;
mod validate;

pub use dispatch::Dispatcher;
pub use egress::{
    literal_host_blocked, send_error_text, BlockedTargetFilterResolver, BLOCKED_TARGET_MSG,
};
pub use store::{
    DeliveryOutcome, Webhook, WebhookError, WebhookStore, MAX_CONSECUTIVE_FAILURES,
    MAX_DELIVERY_ATTEMPTS,
};
pub use validate::{
    is_blocked_target, validate_secret, validate_topics, validate_url, ValidationError,
    MIN_SECRET_BYTES,
};
