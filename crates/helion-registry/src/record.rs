//! The persisted shape of [`Dataset`]/[`Model`] entries.
//!
//! Stands in for `coordinatorpb.Dataset`/`coordinatorpb.Model` (not yet
//! wired into a generated crate this far down the rewrite) the same way
//! `helion-scheduler::record::JobRecord` does for `coordinatorpb.Job` —
//! see that module's doc comment for the full rationale, including why
//! [`ShareRecord`] is redefined here rather than imported: `Share` itself
//! has no `prost::Message` impl (it lives in `helion-authz`, which has no
//! `prost` dependency), so every persisting crate flattens it to the wire
//! independently rather than depending on another crate's domain type.

use std::time::{Duration, UNIX_EPOCH};

use helion_authz::{Action, Share};

fn action_to_i32(a: Action) -> i32 {
    use Action::*;
    match a {
        Read => 0,
        List => 1,
        Write => 2,
        Cancel => 3,
        Delete => 4,
        Reveal => 5,
        Admin => 6,
    }
}

fn action_from_i32(v: i32) -> Option<Action> {
    use Action::*;
    match v {
        0 => Some(Read),
        1 => Some(List),
        2 => Some(Write),
        3 => Some(Cancel),
        4 => Some(Delete),
        5 => Some(Reveal),
        6 => Some(Admin),
        _ => None,
    }
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ShareRecord {
    #[prost(string, tag = "1")]
    pub grantee: String,
    #[prost(int32, repeated, tag = "2")]
    pub actions: Vec<i32>,
    #[prost(string, tag = "3")]
    pub granted_by: String,
    #[prost(int64, tag = "4")]
    pub granted_at_nanos: i64,
}

impl From<&Share> for ShareRecord {
    fn from(s: &Share) -> Self {
        Self {
            grantee: s.grantee.clone(),
            actions: s.actions.iter().map(|&a| action_to_i32(a)).collect(),
            granted_by: s.granted_by.clone(),
            granted_at_nanos: system_time_to_nanos(s.granted_at),
        }
    }
}

impl From<&ShareRecord> for Share {
    fn from(r: &ShareRecord) -> Self {
        Self {
            grantee: r.grantee.clone(),
            actions: r
                .actions
                .iter()
                .filter_map(|&v| action_from_i32(v))
                .collect(),
            granted_by: r.granted_by.clone(),
            granted_at: UNIX_EPOCH + Duration::from_nanos(r.granted_at_nanos.max(0) as u64),
        }
    }
}

/// Lineage pointer a [`Model`] carries back to the dataset it was trained
/// on. Both fields empty means "lineage not recorded" — mirrors Go's
/// `DatasetRef`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct DatasetRef {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub version: String,
}

/// A registered metadata record pointing at artifact bytes representing a
/// training/evaluation/inference dataset. Mirrors Go's `registry.Dataset`.
///
/// `created_at_nanos` is Unix nanoseconds rather than `SystemTime` for the
/// same wire-roundtrip reason as `JobRecord` (see that type's doc
/// comment): `prost` has no native timestamp scalar without pulling in
/// `prost-types`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Dataset {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub version: String,
    #[prost(string, tag = "3")]
    pub uri: String,
    #[prost(int64, tag = "4")]
    pub size_bytes: i64,
    #[prost(string, tag = "5")]
    pub sha256: String,
    #[prost(map = "string, string", tag = "6")]
    pub tags: std::collections::HashMap<String, String>,
    #[prost(int64, tag = "7")]
    pub created_at_nanos: i64,
    /// Feature 36's fully-qualified principal ID. Pre-feature-36 records
    /// backfill this from a legacy bare-subject field on load — see
    /// [`crate::store::RegistryStore::backfill_dataset_owner`].
    #[prost(string, tag = "8")]
    pub owner_principal: String,
    /// Pre-feature-36 legacy field — kept only so a record persisted
    /// before that feature still round-trips its owner-backfill input.
    #[prost(string, tag = "9")]
    pub created_by: String,
    #[prost(message, repeated, tag = "10")]
    pub shares: Vec<ShareRecord>,
}

impl Dataset {
    pub fn shares(&self) -> Vec<Share> {
        self.shares.iter().map(Share::from).collect()
    }

    pub fn set_shares(&mut self, shares: &[Share]) {
        self.shares = shares.iter().map(ShareRecord::from).collect();
    }
}

/// A registered metadata record pointing at artifact bytes representing a
/// trained model. Mirrors Go's `registry.Model`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Model {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub version: String,
    #[prost(string, tag = "3")]
    pub uri: String,
    #[prost(string, tag = "4")]
    pub framework: String,
    #[prost(string, tag = "5")]
    pub source_job_id: String,
    #[prost(message, optional, tag = "6")]
    pub source_dataset: Option<DatasetRef>,
    #[prost(map = "string, double", tag = "7")]
    pub metrics: std::collections::HashMap<String, f64>,
    #[prost(int64, tag = "8")]
    pub size_bytes: i64,
    #[prost(string, tag = "9")]
    pub sha256: String,
    #[prost(map = "string, string", tag = "10")]
    pub tags: std::collections::HashMap<String, String>,
    #[prost(int64, tag = "11")]
    pub created_at_nanos: i64,
    #[prost(string, tag = "12")]
    pub owner_principal: String,
    #[prost(string, tag = "13")]
    pub created_by: String,
    #[prost(message, repeated, tag = "14")]
    pub shares: Vec<ShareRecord>,
}

impl Model {
    pub fn shares(&self) -> Vec<Share> {
        self.shares.iter().map(Share::from).collect()
    }

    pub fn set_shares(&mut self, shares: &[Share]) {
        self.shares = shares.iter().map(ShareRecord::from).collect();
    }
}

fn system_time_to_nanos(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

pub(crate) fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn dataset_round_trips_through_encode_decode() {
        let mut d = Dataset {
            name: "imagenet".into(),
            version: "v1".into(),
            uri: "s3://bucket/imagenet".into(),
            created_at_nanos: now_nanos(),
            owner_principal: "user:alice".into(),
            ..Default::default()
        };
        d.tags.insert("split".into(), "train".into());

        let bytes = d.encode_to_vec();
        let decoded = Dataset::decode(bytes.as_slice()).expect("decode");
        assert_eq!(decoded.name, "imagenet");
        assert_eq!(decoded.tags.get("split").map(String::as_str), Some("train"));
    }

    #[test]
    fn model_shares_round_trip() {
        let mut m = Model {
            name: "resnet".into(),
            version: "v1".into(),
            uri: "s3://bucket/resnet".into(),
            ..Default::default()
        };
        m.set_shares(&[Share {
            grantee: "group:ml-team".to_string(),
            actions: vec![Action::Read],
            granted_by: "user:owner".to_string(),
            granted_at: std::time::SystemTime::now(),
        }]);

        let bytes = m.encode_to_vec();
        let decoded = Model::decode(bytes.as_slice()).expect("decode");
        assert_eq!(decoded.shares().len(), 1);
        assert_eq!(decoded.shares()[0].grantee, "group:ml-team");
    }
}
