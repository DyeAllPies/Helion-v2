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

/// A node-resource ask: CPU/memory/GPU/slot counts. Mirrors
/// `coordinatorpb.ResourceRequest`; kept distinct from [`crate::usage::NodeUsage`]
/// (an *aggregate* of these across a node's non-terminal jobs) rather than
/// reusing one type for both — the architecture-doc rule against forcing a
/// 1:1 Go-type-to-Rust-type mapping applies here too.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ResourceRequestRecord {
    #[prost(uint32, tag = "1")]
    pub cpu_millicores: u32,
    #[prost(uint64, tag = "2")]
    pub memory_bytes: u64,
    #[prost(uint32, tag = "3")]
    pub slots: u32,
    #[prost(uint32, tag = "4")]
    pub gpus: u32,
}

/// An artifact reference attached to a job, either as an input to fetch
/// before dispatch or an output to publish after completion. Mirrors
/// `coordinatorpb.ArtifactBinding`. `from` carries an unresolved
/// `<upstream-job>.<output-name>` reference (workflow context only) that
/// dispatch-time resolution rewrites into a concrete `uri`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ArtifactBindingRecord {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, optional, tag = "2")]
    pub uri: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub from: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub local_path: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub sha256: Option<String>,
}

/// A resolved output, populated once a job completes and its declared
/// outputs are published — what downstream `from:` references resolve
/// against. Mirrors `coordinatorpb.ArtifactOutput`.
///
/// `size`/`sha256` were added for #76 (`ResolveJobInputs`/
/// `BuildWorkflowLineage`): the Go `ArtifactOutput` carries `Size` and
/// `SHA256` alongside `Name`/`URI`/`LocalPath` so a downstream job's
/// resolved input can carry the upstream's committed digest for the
/// node's stager to verify against (`artifacts.GetAndVerify`), and so
/// the lineage view can show output size/digest on edge tooltips.
/// `LocalPath` is deliberately not ported — Go's lineage/resolve paths
/// never read it (it's a node-local staging detail).
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ArtifactOutputRecord {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub uri: String,
    #[prost(int64, tag = "3")]
    pub size: i64,
    #[prost(string, optional, tag = "4")]
    pub sha256: Option<String>,
}

/// Marks a job as a long-running service rather than a run-to-completion
/// task, plus the readiness-probe parameters `helion-node`'s
/// `service_probe` polls against. Mirrors `coordinatorpb.ServiceSpec`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ServiceSpecRecord {
    #[prost(uint32, tag = "1")]
    pub port: u32,
    #[prost(string, tag = "2")]
    pub health_path: String,
    #[prost(uint32, tag = "3")]
    pub health_initial_ms: u32,
}

/// The materialization-time spec of a job: what to run, with what
/// resources, against which artifacts — as opposed to [`JobRecord`]'s
/// lifecycle bookkeeping (status, timestamps, attempt count). Shared
/// verbatim between [`JobRecord`] and [`crate::workflow::WorkflowJob`],
/// since a workflow job template and a dispatched job need the identical
/// shape; `workflow_id`/`resolved_outputs` simply stay unset on a template
/// until `Workflow::start` materializes a concrete job from it. Closes the
/// gap the module doc comments in `record.rs`/`workflow.rs` previously
/// deferred to "Phase 4" / "a follow-up issue".
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct JobSpec {
    #[prost(string, tag = "1")]
    pub command: String,
    #[prost(string, repeated, tag = "2")]
    pub args: Vec<String>,
    #[prost(map = "string, string", tag = "3")]
    pub env: std::collections::HashMap<String, String>,
    /// Names of secrets (resolved against `helion-secretstore`) to inject
    /// alongside `env` at dispatch time — kept separate from `env` itself
    /// so the plaintext values never round-trip through this record.
    #[prost(string, repeated, tag = "4")]
    pub secret_keys: Vec<String>,
    #[prost(message, optional, tag = "5")]
    pub service: Option<ServiceSpecRecord>,
    #[prost(message, repeated, tag = "6")]
    pub inputs: Vec<ArtifactBindingRecord>,
    #[prost(message, repeated, tag = "7")]
    pub outputs: Vec<ArtifactBindingRecord>,
    #[prost(message, repeated, tag = "8")]
    pub resolved_outputs: Vec<ArtifactOutputRecord>,
    #[prost(message, optional, tag = "9")]
    pub resources: Option<ResourceRequestRecord>,
    #[prost(map = "string, string", tag = "10")]
    pub node_selector: std::collections::HashMap<String, String>,
    /// Set only on a job materialized from a workflow template; `None` for
    /// a directly submitted job.
    #[prost(string, optional, tag = "11")]
    pub workflow_id: Option<String>,
    /// Seconds the runtime allows the job to run before killing it; `0`
    /// means no timeout. Mirrors Go's `Job.TimeoutSeconds`.
    #[prost(uint32, tag = "12")]
    pub timeout_seconds: u32,
    /// Working directory the runtime `chdir`s into before exec; empty
    /// means the runtime's default. Mirrors Go's `Job.WorkingDir`.
    #[prost(string, tag = "13")]
    pub working_dir: String,
    /// cgroup resource limits enforced by the runtime — distinct from
    /// `resources` (the scheduling *request* used for bin-packing).
    /// Mirrors Go's `Job.Limits` (`cpb.ResourceLimits`).
    #[prost(message, optional, tag = "14")]
    pub limits: Option<ResourceLimitsRecord>,
    /// On-disk-only envelope encryption for `secret_keys` values (feature
    /// 30, #148). Empty in the in-memory/API-facing form — populated only
    /// on the shallow copy written to `helion_persistence::Store`, and
    /// cleared again immediately after a load. See
    /// `crate::secret_env::{on_disk_copy, in_memory_form}`.
    #[prost(map = "string, message", tag = "15")]
    pub encrypted_env: std::collections::HashMap<String, helion_secretstore::EncryptedEnvValue>,
    /// Name of a configured compute backend (#61); empty means a Helion node.
    #[prost(string, tag = "16")]
    pub backend: String,
}

/// cgroup-v2 resource limits enforced on the job's process by the node
/// runtime. Mirrors Go's `coordinatorpb.ResourceLimits`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ResourceLimitsRecord {
    /// Memory ceiling in bytes; `0` means unset (no limit enforced).
    #[prost(uint64, tag = "1")]
    pub memory_bytes: u64,
    /// CPU quota in microseconds per period; `0` means unset.
    #[prost(uint64, tag = "2")]
    pub cpu_quota_us: u64,
    /// CPU accounting period in microseconds; `0` means unset.
    #[prost(uint64, tag = "3")]
    pub cpu_period_us: u64,
}

/// Identity (device and inode) of the directory the coordinator made for a
/// compute-backend job's inputs and outputs. Persisted so that an upload
/// retried after a restart can still tell that directory from another one at
/// the same path.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct StageDirRecord {
    #[prost(uint64, tag = "1")]
    pub dev: u64,
    #[prost(uint64, tag = "2")]
    pub ino: u64,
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
    /// What to run and with what resources/artifacts. `None` for jobs
    /// created before this field existed or in tests that don't need it —
    /// callers that care should treat a missing spec as "no command,
    /// default resources", not as an error.
    #[prost(message, optional, tag = "14")]
    pub spec: Option<JobSpec>,
    /// Fully-qualified feature-35 principal ID of whoever submitted this
    /// job (feature 36) — mirrors `coordinatorpb.Job.OwnerPrincipal`.
    /// Empty for jobs created before this field existed; `helion_authz`
    /// resolves an empty owner the same way the Go original resolves a
    /// legacy/empty `OwnerPrincipal`: admin-only access.
    #[prost(string, tag = "15")]
    pub owner_principal: String,

    /// Opaque handle `ComputeBackend::submit` returned (#61); empty until
    /// stored and for every node job; cleared when the job goes back to
    /// Pending.
    #[prost(string, tag = "16")]
    pub backend_handle: String,

    /// Peak memory of the job's cgroup in bytes. `None` means not reported
    /// (no cgroup v2, older agent, Go node, or a record written before this
    /// field existed), which is not the same as zero. Set only from a node's
    /// terminal report; cleared when the job goes back to Pending.
    #[prost(uint64, optional, tag = "17")]
    pub peak_memory_bytes: Option<u64>,
    /// CPU time the job used in microseconds (cgroup `usage_usec`). `None`
    /// means not reported; same rules as `peak_memory_bytes`.
    #[prost(uint64, optional, tag = "18")]
    pub cpu_time_us: Option<u64>,
    /// The backend reported the run Succeeded and the job's outputs are
    /// still to be uploaded; false otherwise. Cleared when the job goes back
    /// to Pending.
    #[prost(bool, tag = "19")]
    pub backend_finished: bool,
    /// The job directory of the latest attempt that staged bindings; `None`
    /// for other jobs and for records written before this field existed.
    #[prost(message, optional, tag = "20")]
    pub stage_dir: Option<StageDirRecord>,
    /// Identifies one attempt of the job to the node it is sent to, which
    /// refuses another attempt while it still runs one. A re-send and a
    /// coordinator requeue keep it, since the node may hold the same run; a
    /// re-run and a retry get a new one. `None` until the job is first
    /// `Dispatching`; an older record gets one at its next `Dispatching`.
    #[prost(int64, optional, tag = "21")]
    pub run_id: Option<i64>,
    /// When a retried job may be dispatched again, in Unix nanoseconds: set by
    /// the retry from the policy's delay, stored so the wait survives a restart,
    /// cleared by a re-run. `None` for a job that never retried and for records
    /// written before this field existed.
    #[prost(int64, optional, tag = "22")]
    pub retry_after_nanos: Option<i64>,
    /// Nodes an earlier attempt was pinned to, each once. Kept across retry,
    /// re-run and requeue so that late traffic from one is told apart from a
    /// false claim. Older records decode it empty.
    #[prost(string, repeated, tag = "23")]
    pub past_nodes: Vec<String>,
    /// The run of a `Lost` backend job is known ended (or never existed), so
    /// the job no longer takes an in-flight slot. Cleared when the job goes
    /// back to Pending. Older records decode false.
    #[prost(bool, tag = "24")]
    pub backend_slot_released: bool,
    /// When the coordinator took a `serve_ready` service to have ended;
    /// `None` while it may still run. Older records decode `None`, so they
    /// count as running.
    #[prost(int64, optional, tag = "25")]
    pub service_ended_at_nanos: Option<i64>,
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
            spec: None,
            owner_principal: String::new(),
            backend_handle: String::new(),
            peak_memory_bytes: None,
            cpu_time_us: None,
            backend_finished: false,
            stage_dir: None,
            run_id: None,
            retry_after_nanos: None,
            past_nodes: Vec::new(),
            backend_slot_released: false,
            service_ended_at_nanos: None,
        }
    }

    /// Whether the job is a `serve_ready` service not yet taken to have ended.
    pub fn service_running(&self) -> bool {
        self.status() == JobStatus::ServeReady && self.service_ended_at_nanos.is_none()
    }

    /// Whether the job is terminal and no process of it is still counted on.
    pub fn process_ended(&self) -> bool {
        self.status().is_terminal() && !self.service_running()
    }

    /// Attaches a [`JobSpec`], builder-style — mirrors the other
    /// `with_*`/builder methods on [`crate::workflow::WorkflowJob`].
    pub fn with_spec(mut self, spec: JobSpec) -> Self {
        self.spec = Some(spec);
        self
    }

    /// Stamps the submitting principal, builder-style — mirrors `Submit`
    /// setting `OwnerPrincipal` from the authenticated caller.
    pub fn with_owner(mut self, owner_principal: impl Into<String>) -> Self {
        self.owner_principal = owner_principal.into();
        self
    }

    /// Clears the node pin, keeping the node in `past_nodes`.
    pub fn unpin(&mut self) {
        if let Some(node) = self.node_id.take() {
            if !self.past_nodes.contains(&node) {
                self.past_nodes.push(node);
            }
        }
    }

    pub fn ran_on_earlier_attempt(&self, node_id: &str) -> bool {
        self.past_nodes.iter().any(|n| n == node_id)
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

    /// Whether the retry wait, if there is one, is over at `now`.
    pub fn retry_due(&self, now: std::time::SystemTime) -> bool {
        !matches!(self.retry_after_nanos, Some(t) if t > system_time_to_nanos(now))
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

pub(crate) fn system_time_to_nanos(t: std::time::SystemTime) -> i64 {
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
        assert_eq!(
            back.actions,
            vec![helion_authz::Action::Read, helion_authz::Action::Cancel]
        );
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
    fn owner_principal_round_trips_through_record() {
        let r = JobRecord::new("job-owned").with_owner("user:alice");
        assert_eq!(r.owner_principal, "user:alice");

        let bytes = r.encode_to_vec();
        let decoded = JobRecord::decode(bytes.as_slice()).expect("decode");
        assert_eq!(decoded.owner_principal, "user:alice");
    }

    #[test]
    fn record_without_retry_after_is_due_at_once() {
        // An unset optional field is not on the wire, which is the shape of a
        // record written before the field existed.
        let bytes = JobRecord::new("job-old").encode_to_vec();
        let decoded = JobRecord::decode(bytes.as_slice()).expect("decode");

        assert_eq!(decoded.retry_after_nanos, None);
        assert!(decoded.retry_due(std::time::SystemTime::now()));
    }

    #[test]
    fn owner_principal_defaults_to_empty() {
        let r = JobRecord::new("job-no-owner");
        assert_eq!(r.owner_principal, "");
    }

    #[test]
    fn job_spec_round_trips_through_record() {
        let mut env = std::collections::HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());

        let spec = JobSpec {
            command: "train.py".to_string(),
            args: vec!["--epochs".to_string(), "10".to_string()],
            env,
            secret_keys: vec!["wandb-api-key".to_string()],
            service: Some(ServiceSpecRecord {
                port: 8080,
                health_path: "/healthz".to_string(),
                health_initial_ms: 500,
            }),
            inputs: vec![ArtifactBindingRecord {
                name: "dataset".to_string(),
                uri: Some("s3://bucket/data".to_string()),
                from: None,
                local_path: None,
                sha256: None,
            }],
            outputs: vec![ArtifactBindingRecord {
                name: "model".to_string(),
                uri: None,
                from: None,
                local_path: Some("/out/model.bin".to_string()),
                sha256: None,
            }],
            resolved_outputs: vec![ArtifactOutputRecord {
                name: "model".to_string(),
                uri: "s3://bucket/model.bin".to_string(),
                size: 1024,
                sha256: Some("deadbeef".to_string()),
            }],
            resources: Some(ResourceRequestRecord {
                cpu_millicores: 2000,
                memory_bytes: 4_000_000_000,
                slots: 1,
                gpus: 1,
            }),
            node_selector: std::collections::HashMap::new(),
            workflow_id: Some("wf-1".to_string()),
            timeout_seconds: 600,
            working_dir: "/work/train".to_string(),
            limits: Some(ResourceLimitsRecord {
                memory_bytes: 8_000_000_000,
                cpu_quota_us: 50_000,
                cpu_period_us: 100_000,
            }),
            encrypted_env: std::collections::HashMap::new(),
            backend: String::new(),
        };

        let r = JobRecord::new("job-spec").with_spec(spec);
        let bytes = r.encode_to_vec();
        let decoded = JobRecord::decode(bytes.as_slice()).expect("decode");

        let decoded_spec = decoded.spec.expect("spec present");
        assert_eq!(decoded_spec.command, "train.py");
        assert_eq!(decoded_spec.args, vec!["--epochs", "10"]);
        assert_eq!(decoded_spec.env.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(decoded_spec.secret_keys, vec!["wandb-api-key"]);
        assert_eq!(decoded_spec.service.unwrap().port, 8080);
        assert_eq!(decoded_spec.inputs[0].name, "dataset");
        assert_eq!(
            decoded_spec.outputs[0].local_path.as_deref(),
            Some("/out/model.bin")
        );
        assert_eq!(
            decoded_spec.resolved_outputs[0].uri,
            "s3://bucket/model.bin"
        );
        assert_eq!(decoded_spec.resolved_outputs[0].size, 1024);
        assert_eq!(
            decoded_spec.resolved_outputs[0].sha256.as_deref(),
            Some("deadbeef")
        );
        assert_eq!(decoded_spec.resources.unwrap().gpus, 1);
        assert_eq!(decoded_spec.workflow_id.as_deref(), Some("wf-1"));
        assert_eq!(decoded_spec.timeout_seconds, 600);
        assert_eq!(decoded_spec.working_dir, "/work/train");
        let limits = decoded_spec.limits.unwrap();
        assert_eq!(limits.memory_bytes, 8_000_000_000);
        assert_eq!(limits.cpu_quota_us, 50_000);
        assert_eq!(limits.cpu_period_us, 100_000);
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
