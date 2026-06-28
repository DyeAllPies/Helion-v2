//! The durable, wire-format representation of a job.
//!
//! `job.rs`'s typestate `Job<S>` is deliberately *not* what gets persisted:
//! a `redb`/`prost` round trip needs a concrete, statically-known message
//! type, but the whole point of the typestate is that `Job<Running>` and
//! `Job<Completed>` are different Rust types. `JobRecord` is the
//! runtime-tagged shape that bridges the two worlds — see `store.rs`'s
//! module doc comment for the full tradeoff writeup.
//!
//! This stands in for `coordinatorpb.Job` (the real proto, not yet wired
//! into a generated crate this far down the rewrite) the same way the
//! persistence crate's tests use a local `StringValue` in place of
//! `helionpb`'s not-yet-written messages — see
//! `crates/helion-persistence/tests/store_tests.rs`'s doc comment.

use std::time::{Duration, UNIX_EPOCH};

use helion_authz::{Action, Share};

use crate::job::JobData;
use crate::retry::RetryPolicy;
use crate::status::JobStatus;

/// Wire-format encoding of [`Action`], following the same manual
/// `_to_i32`/`_from_i32` pattern as [`JobStatus`] and `Backoff` below
/// rather than a `prost::Enumeration` derive — `prost` enums must be
/// plain `i32` on the wire either way, and this keeps one conversion
/// idiom for the whole file.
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

/// Wire-format mirror of [`Share`] — `Share` itself isn't `prost::Message`
/// (it lives in `helion-authz`, which has no `prost` dependency), so the
/// persisted job/workflow record needs its own flattened encoding, same
/// rationale as [`RetryPolicyRecord`] below.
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
            actions: r.actions.iter().filter_map(|&v| action_from_i32(v)).collect(),
            granted_by: r.granted_by.clone(),
            granted_at: UNIX_EPOCH + Duration::from_nanos(r.granted_at_nanos.max(0) as u64),
        }
    }
}

/// Wire-format encoding of [`JobStatus`]. `prost` enums must be `i32`;
/// kept private since callers only ever see [`JobStatus`] itself.
fn status_to_i32(s: JobStatus) -> i32 {
    use JobStatus::*;
    match s {
        Unknown => 0,
        Pending => 1,
        Dispatching => 2,
        Running => 3,
        Completed => 4,
        Failed => 5,
        Timeout => 6,
        Lost => 7,
        Retrying => 8,
        Scheduled => 9,
        Cancelled => 10,
        Skipped => 11,
        ServeReady => 12,
    }
}

fn status_from_i32(v: i32) -> JobStatus {
    use JobStatus::*;
    match v {
        1 => Pending,
        2 => Dispatching,
        3 => Running,
        4 => Completed,
        5 => Failed,
        6 => Timeout,
        7 => Lost,
        8 => Retrying,
        9 => Scheduled,
        10 => Cancelled,
        11 => Skipped,
        12 => ServeReady,
        _ => Unknown,
    }
}

/// Backoff kind, persisted as `i32` for the same reason as [`JobStatus`].
fn backoff_to_i32(b: crate::retry::Backoff) -> i32 {
    use crate::retry::Backoff::*;
    match b {
        None => 0,
        Linear => 1,
        Exponential => 2,
    }
}

fn backoff_from_i32(v: i32) -> crate::retry::Backoff {
    use crate::retry::Backoff::*;
    match v {
        1 => Linear,
        2 => Exponential,
        _ => None,
    }
}

/// `RetryPolicy`, flattened for the wire — `prost` has no `Option<Message>`
/// nesting helper as light as this needs, and the policy is small enough
/// that flattening avoids an extra wrapper message.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RetryPolicyRecord {
    #[prost(uint32, tag = "1")]
    pub max_attempts: u32,
    #[prost(int32, tag = "2")]
    pub backoff: i32,
    #[prost(uint64, tag = "3")]
    pub initial_delay_ms: u64,
    #[prost(uint64, tag = "4")]
    pub max_delay_ms: u64,
    #[prost(bool, tag = "5")]
    pub jitter: bool,
}

impl From<RetryPolicy> for RetryPolicyRecord {
    fn from(p: RetryPolicy) -> Self {
        Self {
            max_attempts: p.max_attempts,
            backoff: backoff_to_i32(p.backoff),
            initial_delay_ms: p.initial_delay_ms,
            max_delay_ms: p.max_delay_ms,
            jitter: p.jitter,
        }
    }
}

impl From<RetryPolicyRecord> for RetryPolicy {
    fn from(r: RetryPolicyRecord) -> Self {
        Self {
            max_attempts: r.max_attempts,
            backoff: backoff_from_i32(r.backoff),
            initial_delay_ms: r.initial_delay_ms,
            max_delay_ms: r.max_delay_ms,
            jitter: r.jitter,
        }
    }
}

/// The persisted/in-memory-index shape of a job: [`JobData`]'s fields plus
/// the runtime-checked [`JobStatus`] tag and the retry bookkeeping
/// (`attempt`, `retry_policy`) that `job.rs`'s typestate has no slot for
/// (it isn't part of the *lifecycle*, just metadata carried alongside it).
///
/// All timestamps are Unix nanoseconds (`i64`) rather than `SystemTime` —
/// `prost` has no native timestamp scalar without pulling in
/// `prost-types`, and nanos round-trip losslessly through `i64`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct JobRecord {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, optional, tag = "2")]
    pub node_id: Option<String>,
    #[prost(int64, tag = "3")]
    pub created_at_nanos: i64,
    #[prost(int64, optional, tag = "4")]
    pub dispatched_at_nanos: Option<i64>,
    #[prost(int64, optional, tag = "5")]
    pub finished_at_nanos: Option<i64>,
    #[prost(int32, tag = "6")]
    pub exit_code: i32,
    #[prost(string, optional, tag = "7")]
    pub error: Option<String>,
    #[prost(int32, tag = "8")]
    pub status: i32,
    #[prost(uint32, tag = "9")]
    pub attempt: u32,
    #[prost(message, optional, tag = "10")]
    pub retry_policy: Option<RetryPolicyRecord>,
    #[prost(uint32, tag = "11")]
    pub priority: u32,
    #[prost(string, optional, tag = "12")]
    pub unschedulable_reason: Option<String>,
    /// Grantee list widening this job's default owner-or-admin access
    /// policy. Mutated only via [`crate::store::JobStore::update_shares`] —
    /// see `shares.rs`'s module doc comment for the ownership-preservation
    /// invariant this field alone (never `node_id`/`status`/etc.) carries.
    #[prost(message, repeated, tag = "13")]
    pub shares: Vec<ShareRecord>,
}

impl JobRecord {
    /// Mirrors `Submit`'s defaulting: attempt 1, priority 50 ("normal"),
    /// status pending.
    pub fn new(id: impl Into<String>) -> Self {
        let data = JobData::new(id);
        Self::from_data(data, JobStatus::Pending, 1, 50, None)
    }

    pub fn from_data(
        data: JobData,
        status: JobStatus,
        attempt: u32,
        priority: u32,
        retry_policy: Option<RetryPolicy>,
    ) -> Self {
        Self {
            id: data.id,
            node_id: data.node_id,
            created_at_nanos: system_time_to_nanos(data.created_at),
            dispatched_at_nanos: data.dispatched_at.map(system_time_to_nanos),
            finished_at_nanos: data.finished_at.map(system_time_to_nanos),
            exit_code: data.exit_code,
            error: data.error,
            status: status_to_i32(status),
            attempt,
            retry_policy: retry_policy.map(Into::into),
            priority,
            unschedulable_reason: None,
            shares: Vec::new(),
        }
    }

    pub fn status(&self) -> JobStatus {
        status_from_i32(self.status)
    }

    pub fn set_status(&mut self, status: JobStatus) {
        self.status = status_to_i32(status);
    }

    pub fn retry_policy(&self) -> Option<RetryPolicy> {
        self.retry_policy.clone().map(Into::into)
    }

    /// Decodes [`Self::shares`] back into [`Share`]s.
    pub fn shares(&self) -> Vec<Share> {
        self.shares.iter().map(Share::from).collect()
    }

    /// Replaces [`Self::shares`] wholesale — mirrors Go's
    /// `j.Shares = append([]authz.Share(nil), shares...)` copy-in.
    pub fn set_shares(&mut self, shares: &[Share]) {
        self.shares = shares.iter().map(ShareRecord::from).collect();
    }
}

fn system_time_to_nanos(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn round_trips_through_encode_decode() {
        let mut r = JobRecord::new("job-1");
        r.set_status(JobStatus::Dispatching);
        r.node_id = Some("node-7".to_string());

        let bytes = r.encode_to_vec();
        let decoded = JobRecord::decode(bytes.as_slice()).expect("decode");

        assert_eq!(decoded.id, "job-1");
        assert_eq!(decoded.status(), JobStatus::Dispatching);
        assert_eq!(decoded.node_id.as_deref(), Some("node-7"));
    }

    #[test]
    fn share_round_trips_through_record() {
        let share = Share {
            grantee: "user:bob".to_string(),
            actions: vec![helion_authz::Action::Read, helion_authz::Action::Cancel],
            granted_by: "user:owner".to_string(),
            granted_at: std::time::SystemTime::now(),
        };

        let record = ShareRecord::from(&share);
        let bytes = record.encode_to_vec();
        let decoded = ShareRecord::decode(bytes.as_slice()).expect("decode");
        let back = Share::from(&decoded);

        assert_eq!(back.grantee, "user:bob");
        assert_eq!(back.actions, vec![helion_authz::Action::Read, helion_authz::Action::Cancel]);
        assert_eq!(back.granted_by, "user:owner");
    }

    #[test]
    fn job_record_shares_round_trip() {
        let mut r = JobRecord::new("job-shares");
        r.set_shares(&[Share {
            grantee: "group:ml-team".to_string(),
            actions: vec![helion_authz::Action::Read],
            granted_by: "user:owner".to_string(),
            granted_at: std::time::SystemTime::now(),
        }]);

        let bytes = r.encode_to_vec();
        let decoded = JobRecord::decode(bytes.as_slice()).expect("decode");
        assert_eq!(decoded.shares().len(), 1);
        assert_eq!(decoded.shares()[0].grantee, "group:ml-team");
    }

    #[test]
    fn retry_policy_round_trips() {
        let policy = RetryPolicy {
            max_attempts: 3,
            backoff: crate::retry::Backoff::Exponential,
            initial_delay_ms: 1000,
            max_delay_ms: 60000,
            jitter: true,
        };
        let record: RetryPolicyRecord = policy.into();
        let back: RetryPolicy = record.into();
        assert_eq!(back.max_attempts, 3);
        assert_eq!(back.backoff, crate::retry::Backoff::Exponential);
        assert!(back.jitter);
    }
}
