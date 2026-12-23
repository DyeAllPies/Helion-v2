//! The durable, wire-format representation of a registered node.
//!
//! Stands in for `coordinatorpb.Node` the same way [`crate::record::JobRecord`]
//! stands in for `coordinatorpb.Job` — see that module's doc comment for why
//! this crate defines its own small `prost::Message` types rather than
//! depending on a not-yet-generated proto crate.
//!
//! Label bounds (`MAX_LABEL_ENTRIES`/`MAX_LABEL_KEY_LEN`/`MAX_LABEL_VALUE_LEN`)
//! mirror `internal/cluster/registry_node.go`'s `maxNodeLabelEntries`/
//! `maxNodeLabelKeyLen`/`maxNodeLabelValLen`, themselves duplicated from the
//! job-side `node_selector` bounds so the two sides compare cleanly.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 1–63 characters: alphanumeric plus hyphens, must start with an
/// alphanumeric character. Mirrors `registry_node.go`'s `nodeIDPattern`,
/// re-derived here as a manual scan rather than pulling in `regex` for one
/// fixed pattern.
///
/// Also refuses an id ending in `-` and an id made only of ASCII digits: the
/// id is the node's TLS name (the coordinator dials with it), and neither is a
/// valid DNS name. The Go registry accepts both.
pub fn validate_node_id(id: &str) -> Result<(), String> {
    let bytes = id.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        && bytes[bytes.len() - 1] != b'-'
        && !bytes.iter().all(|b| b.is_ascii_digit());
    if valid {
        Ok(())
    } else {
        Err(format!(
            "node id {id:?} is invalid: must match ^[a-zA-Z0-9][a-zA-Z0-9-]{{0,62}}$, must not end in '-' and must not be all digits (the id is the node's TLS name)"
        ))
    }
}

const MAX_LABEL_ENTRIES: usize = 32;
const MAX_LABEL_KEY_LEN: usize = 63;
const MAX_LABEL_VALUE_LEN: usize = 253;

fn valid_label_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= MAX_LABEL_KEY_LEN
        && k.bytes().all(|b| b != b'=' && b >= 0x20 && b != 0x7f)
}

fn valid_label_value(v: &str) -> bool {
    v.len() <= MAX_LABEL_VALUE_LEN && v.bytes().all(|b| b >= 0x20 && b != 0x7f)
}

/// Drops label entries that wouldn't round-trip safely through the
/// scheduler's `node_selector` comparison (NUL/control bytes, oversize,
/// empty keys, keys containing `=`), and caps the map at
/// [`MAX_LABEL_ENTRIES`] entries. Mirrors `sanitiseNodeLabels` — a dropped
/// entry never aborts registration, the rest of the map is still accepted.
pub fn sanitise_node_labels(src: HashMap<String, String>) -> HashMap<String, String> {
    src.into_iter()
        .filter(|(k, v)| valid_label_key(k) && valid_label_value(v))
        .take(MAX_LABEL_ENTRIES)
        .collect()
}

/// The persisted/in-memory-index shape of a node. All timestamps are Unix
/// nanoseconds (`i64`) for the same reason as `JobRecord` — see that
/// module's doc comment. `healthy` is deliberately not a field: it is
/// derived from `last_seen_nanos` at read time (see [`NodeRecord::healthy`]),
/// matching `nodeEntry.snapshot`'s `Healthy: e.isHealthy(staleAfter)`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct NodeRecord {
    #[prost(string, tag = "1")]
    pub node_id: String,
    #[prost(string, tag = "2")]
    pub address: String,
    #[prost(int64, tag = "3")]
    pub registered_at_nanos: i64,
    #[prost(int64, optional, tag = "4")]
    pub last_seen_nanos: Option<i64>,
    #[prost(int32, tag = "5")]
    pub running_jobs: i32,
    #[prost(uint32, tag = "6")]
    pub cpu_millicores: u32,
    #[prost(uint64, tag = "7")]
    pub total_mem_bytes: u64,
    #[prost(uint32, tag = "8")]
    pub max_slots: u32,
    #[prost(uint32, tag = "9")]
    pub total_gpus: u32,
    #[prost(map = "string, string", tag = "10")]
    pub labels: HashMap<String, String>,
    #[prost(uint32, tag = "11")]
    pub gpus_in_use: u32,
}

impl NodeRecord {
    pub fn new(node_id: impl Into<String>, address: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            address: address.into(),
            registered_at_nanos: now_nanos(),
            last_seen_nanos: None,
            running_jobs: 0,
            cpu_millicores: 0,
            total_mem_bytes: 0,
            max_slots: 0,
            total_gpus: 0,
            labels: HashMap::new(),
            gpus_in_use: 0,
        }
    }

    /// Mirrors `nodeEntry.isHealthy`: healthy iff a heartbeat has ever
    /// landed and the most recent one is within `stale_after`.
    pub fn healthy(&self, stale_after: Duration) -> bool {
        match self.last_seen_nanos {
            None => false,
            Some(nanos) => now_nanos().saturating_sub(nanos) < stale_after.as_nanos() as i64,
        }
    }
}

pub fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_node_id_accepts_alphanumeric_and_hyphen() {
        assert!(validate_node_id("node-1").is_ok());
        assert!(validate_node_id("a").is_ok());
        assert!(validate_node_id(&"a".repeat(63)).is_ok());
    }

    #[test]
    fn validate_node_id_rejects_bad_input() {
        assert!(validate_node_id("").is_err());
        assert!(validate_node_id("-leading-hyphen").is_err());
        assert!(validate_node_id("../etc/passwd").is_err());
        assert!(validate_node_id(&"a".repeat(64)).is_err());
        assert!(validate_node_id("node\n1").is_err());
    }

    #[test]
    fn sanitise_node_labels_drops_invalid_entries_keeps_valid() {
        let mut src = HashMap::new();
        src.insert("gpu".to_string(), "a100".to_string());
        src.insert("bad=key".to_string(), "v".to_string());
        src.insert("ctrl".to_string(), "v\u{0}al".to_string());
        let out = sanitise_node_labels(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out.get("gpu"), Some(&"a100".to_string()));
    }

    #[test]
    fn sanitise_node_labels_caps_entry_count() {
        let src: HashMap<String, String> = (0..40)
            .map(|i| (format!("k{i}"), "v".to_string()))
            .collect();
        let out = sanitise_node_labels(src);
        assert_eq!(out.len(), MAX_LABEL_ENTRIES);
    }

    #[test]
    fn healthy_false_when_never_seen() {
        let r = NodeRecord::new("n1", "10.0.0.1:9090");
        assert!(!r.healthy(Duration::from_secs(30)));
    }

    #[test]
    fn healthy_true_just_after_heartbeat() {
        let mut r = NodeRecord::new("n1", "10.0.0.1:9090");
        r.last_seen_nanos = Some(now_nanos());
        assert!(r.healthy(Duration::from_secs(30)));
    }
}
