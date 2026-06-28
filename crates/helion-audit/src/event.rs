use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event_type::EventType;

/// A single audit log entry.
///
/// `principal`/`principal_kind` are populated whenever the call site passed
/// a non-anonymous [`helion_authz::Principal`] into [`crate::Logger::log`];
/// `actor` is the legacy bare-string attribution every call site already
/// supplies and is kept alongside rather than replaced, mirroring the Go
/// original's migration note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub timestamp: i64, // unix nanos (UTC)
    #[serde(rename = "type")]
    pub event_type: EventType,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal_kind: Option<String>,
    #[serde(default)]
    pub details: Value,
}
