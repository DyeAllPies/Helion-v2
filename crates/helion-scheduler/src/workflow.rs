//! Workflow data model: `WorkflowJob`, `Workflow`, `WorkflowStatus`, errors.
//!
//! Ported from `internal/cluster/workflow.go`'s type/error declarations.
//! `WorkflowStatus` is a runtime-checked tag rather than a typestate, for
//! the same reason [`crate::record::JobRecord`] tags [`crate::status::JobStatus`]
//! instead of embedding [`crate::job`]'s typestate directly: `WorkflowStore`
//! holds workflows of arbitrary, differing lifecycle stages in one
//! `HashMap`, so the value type can't vary by stage at compile time.
//!
//! `Workflow`/`WorkflowJob` double as the persisted wire format (same
//! choice [`crate::record::JobRecord`] makes) — see that module's doc
//! comment for why this crate defines its own small `prost::Message`
//! structs rather than depending on a not-yet-generated `coordinatorpb`
//! crate.
//!
//! `WorkflowJob` carries a [`crate::record::JobSpec`] (the same type
//! [`crate::record::JobRecord`] embeds) for the materialization fields —
//! `Command`/`Args`/`Env`/`Inputs`/`Outputs`/`SecretKeys`/`Service`/
//! `Resources`/`NodeSelector`. `Workflow` itself carries `Tags`/`Params`,
//! which apply at the workflow level rather than per job. `Params`
//! substitution ([`crate::workflow_params`]), dispatch-time artifact
//! resolution ([`crate::workflow_resolve`]), and the lineage join
//! ([`crate::workflow_lineage`]) are ported as their own modules rather
//! than methods on `Workflow`/`WorkflowJob` here — see those modules' doc
//! comments (#76). This module still only holds the data model + errors,
//! same as before.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use helion_dag::DependencyCondition;

use crate::record::JobSpec;

/// Errors mirroring the Go sentinel errors in `workflow.go`/`workflow_retry.go`.
#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("workflow: not found: {0}")]
    NotFound(String),

    #[error("workflow: id already exists: {0}")]
    AlreadyExists(String),

    #[error("workflow: already in terminal state: {0} is {1:?}")]
    AlreadyTerminal(String, WorkflowStatus),

    #[error("workflow: must contain at least one job")]
    Empty,

    #[error("workflow {0}: invalid DAG: {1}")]
    InvalidDag(String, helion_dag::DagError),

    #[error("workflow {0}: cannot start from {1:?} state")]
    CannotStart(String, WorkflowStatus),

    #[error("workflow {workflow}: job {job:?}: {source}")]
    JobOperationFailed {
        workflow: String,
        job: String,
        source: crate::store::JobStoreError,
    },

    #[error("workflow: retry requires failed status: {0} is {1:?}")]
    NotFailed(String, WorkflowStatus),

    #[error("workflow: step not found: {0:?}")]
    StepNotFound(String),

    #[error(
        "workflow: step {step:?} cannot run: its dependency {dependency:?} is {status:?}, \
         which does not meet the step's condition; retry from an earlier step"
    )]
    StepCannotRun {
        step: String,
        dependency: String,
        status: crate::status::JobStatus,
    },

    #[error("persistence error: {0}")]
    Persistence(#[from] helion_persistence::Error),

    #[error("secret env: {0}")]
    SecretEnv(#[from] crate::secret_env::Error),
}

pub type Result<T> = std::result::Result<T, WorkflowError>;

/// Mirrors `coordinatorpb.WorkflowStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkflowStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl WorkflowStatus {
    /// Mirrors `WorkflowStatus.IsTerminal()`.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            WorkflowStatus::Completed | WorkflowStatus::Failed | WorkflowStatus::Cancelled
        )
    }
}

fn status_to_i32(s: WorkflowStatus) -> i32 {
    use WorkflowStatus::*;
    match s {
        Pending => 0,
        Running => 1,
        Completed => 2,
        Failed => 3,
        Cancelled => 4,
    }
}

fn status_from_i32(v: i32) -> WorkflowStatus {
    use WorkflowStatus::*;
    match v {
        1 => Running,
        2 => Completed,
        3 => Failed,
        4 => Cancelled,
        _ => Pending,
    }
}

fn condition_to_i32(c: DependencyCondition) -> i32 {
    match c {
        DependencyCondition::OnSuccess => 0,
        DependencyCondition::OnFailure => 1,
        DependencyCondition::OnComplete => 2,
    }
}

fn condition_from_i32(v: i32) -> DependencyCondition {
    match v {
        1 => DependencyCondition::OnFailure,
        2 => DependencyCondition::OnComplete,
        _ => DependencyCondition::OnSuccess,
    }
}

/// One job within a workflow's DAG template. Carries only the fields the
/// DAG/lifecycle machinery needs — see the module doc comment for what's
/// deferred.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct WorkflowJob {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, repeated, tag = "2")]
    pub depends_on: Vec<String>,
    #[prost(int32, tag = "3")]
    condition: i32,
    /// Per-job priority override. `None` falls back to the workflow's
    /// default priority at `Start()` time, mirroring Go's
    /// `if wj.Priority > 0 { priority = wj.Priority }`.
    #[prost(uint32, optional, tag = "4")]
    pub priority: Option<u32>,
    /// Set once `Start()` materializes a real job in the `JobStore`.
    /// Empty before that — mirrors Go's `WorkflowJob.JobID` zero value.
    #[prost(string, optional, tag = "5")]
    pub job_id: Option<String>,
    /// What this job runs and with what resources/artifacts — `None` until
    /// the template author sets one via [`Self::with_spec`]. Materialized
    /// jobs ([`crate::record::JobRecord::spec`]) copy this in at `Start()`
    /// time alongside the workflow-level `Params` substitution.
    #[prost(message, optional, tag = "6")]
    pub spec: Option<JobSpec>,
}

impl WorkflowJob {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            depends_on: Vec::new(),
            condition: condition_to_i32(DependencyCondition::OnSuccess),
            priority: None,
            job_id: None,
            spec: None,
        }
    }

    pub fn with_spec(mut self, spec: JobSpec) -> Self {
        self.spec = Some(spec);
        self
    }

    pub fn depends_on(mut self, deps: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    pub fn condition(mut self, c: DependencyCondition) -> Self {
        self.condition = condition_to_i32(c);
        self
    }

    pub fn with_priority(mut self, p: u32) -> Self {
        self.priority = Some(p);
        self
    }

    pub fn condition_value(&self) -> DependencyCondition {
        condition_from_i32(self.condition)
    }

    /// Projects onto [`helion_dag::WorkflowJob`] — the DAG validator's
    /// even-narrower view (no `priority`/`job_id`, which don't affect
    /// graph shape).
    ///
    /// The spec's input and output bindings are carried too, so the DAG
    /// validator sees each input's `from` reference and rejects an unknown,
    /// non-ancestor or undeclared one at submit rather than at dispatch.
    pub(crate) fn to_dag(&self) -> helion_dag::WorkflowJob {
        let (inputs, outputs): (Vec<_>, Vec<_>) = match &self.spec {
            Some(spec) => (
                spec.inputs
                    .iter()
                    .map(|b| {
                        helion_dag::ArtifactBinding::with_from(
                            b.name.clone(),
                            b.from.clone().unwrap_or_default(),
                        )
                    })
                    .collect(),
                spec.outputs
                    .iter()
                    .map(|b| helion_dag::ArtifactBinding::new(b.name.clone()))
                    .collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        helion_dag::WorkflowJob::new(self.name.clone())
            .depends_on(self.depends_on.clone())
            .condition(self.condition_value())
            .inputs(inputs)
            .outputs(outputs)
    }
}

/// A workflow: a named DAG template plus its live lifecycle state.
/// Mirrors `coordinatorpb.Workflow`.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Workflow {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub owner_principal: String,
    #[prost(uint32, tag = "4")]
    pub priority: u32,
    #[prost(message, repeated, tag = "5")]
    pub jobs: Vec<WorkflowJob>,
    #[prost(int32, tag = "6")]
    status: i32,
    #[prost(string, optional, tag = "7")]
    pub error: Option<String>,
    #[prost(int64, tag = "8")]
    pub created_at_nanos: i64,
    #[prost(int64, optional, tag = "9")]
    pub started_at_nanos: Option<i64>,
    #[prost(int64, optional, tag = "10")]
    pub finished_at_nanos: Option<i64>,
    /// Grantee list widening this workflow's default owner-or-admin access
    /// policy. Mutated only via [`crate::workflow_store::WorkflowStore::update_shares`].
    #[prost(message, repeated, tag = "11")]
    pub shares: Vec<crate::record::ShareRecord>,
    /// Free-form labels (≤16 pairs, key/value ≤128 bytes each, per the Go
    /// reference's `feature 40`) — not enforced here, callers validate at
    /// the API boundary the same way Go's `Submit` does.
    #[prost(map = "string, string", tag = "12")]
    pub tags: HashMap<String, String>,
    /// Substituted into each job's `JobSpec::command`/`args`/`env` via
    /// `{{key}}` templating at `Start()` time (`feature 1`). The
    /// substitution pass itself is still a follow-up — see the module doc
    /// comment.
    #[prost(map = "string, string", tag = "13")]
    pub params: HashMap<String, String>,
}

impl Workflow {
    /// Mirrors workflow construction just before `Submit`: status is set to
    /// `Pending` and `created_at` stamped, matching `Submit`'s own
    /// `w.Status = ...; w.CreatedAt = time.Now()` (done here instead, since
    /// Rust has no equivalent of mutating a caller-owned struct in place
    /// from inside `Submit` without an extra round-trip).
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        owner_principal: impl Into<String>,
        priority: u32,
        jobs: Vec<WorkflowJob>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            owner_principal: owner_principal.into(),
            priority,
            jobs,
            status: status_to_i32(WorkflowStatus::Pending),
            error: None,
            created_at_nanos: now_nanos(),
            started_at_nanos: None,
            finished_at_nanos: None,
            shares: Vec::new(),
            tags: HashMap::new(),
            params: HashMap::new(),
        }
    }

    /// Sets `tags`, builder-style.
    pub fn with_tags(mut self, tags: HashMap<String, String>) -> Self {
        self.tags = tags;
        self
    }

    /// Sets `params`, builder-style.
    pub fn with_params(mut self, params: HashMap<String, String>) -> Self {
        self.params = params;
        self
    }

    pub fn status(&self) -> WorkflowStatus {
        status_from_i32(self.status)
    }

    pub fn set_status(&mut self, status: WorkflowStatus) {
        self.status = status_to_i32(status);
    }

    pub(crate) fn dag_jobs(&self) -> Vec<helion_dag::WorkflowJob> {
        self.jobs.iter().map(WorkflowJob::to_dag).collect()
    }

    /// Runs the same DAG validation [`crate::workflow_store::WorkflowStore::submit`]
    /// performs internally (cycles, unknown `depends_on` names), without
    /// persisting anything. Exposed publicly (unlike [`Self::dag_jobs`])
    /// for the `?dry_run=` preflight (#170, `helion-api::workflow_handlers`),
    /// which needs to confirm a workflow would be accepted without ever
    /// calling `submit`.
    pub fn validate_dag(&self) -> std::result::Result<(), helion_dag::DagError> {
        helion_dag::validate_dag(&self.dag_jobs())
    }

    /// Decodes [`Self::shares`] back into [`helion_authz::Share`]s.
    pub fn shares(&self) -> Vec<helion_authz::Share> {
        self.shares.iter().map(helion_authz::Share::from).collect()
    }

    /// Replaces [`Self::shares`] wholesale — mirrors Go's
    /// `wf.Shares = append([]authz.Share(nil), shares...)` copy-in.
    pub fn set_shares(&mut self, shares: &[helion_authz::Share]) {
        self.shares = shares
            .iter()
            .map(crate::record::ShareRecord::from)
            .collect();
    }
}

pub(crate) fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_through_i32() {
        for s in [
            WorkflowStatus::Pending,
            WorkflowStatus::Running,
            WorkflowStatus::Completed,
            WorkflowStatus::Failed,
            WorkflowStatus::Cancelled,
        ] {
            assert_eq!(status_from_i32(status_to_i32(s)), s);
        }
    }

    #[test]
    fn is_terminal_matches_go() {
        assert!(!WorkflowStatus::Pending.is_terminal());
        assert!(!WorkflowStatus::Running.is_terminal());
        assert!(WorkflowStatus::Completed.is_terminal());
        assert!(WorkflowStatus::Failed.is_terminal());
        assert!(WorkflowStatus::Cancelled.is_terminal());
    }

    #[test]
    fn condition_round_trips_through_i32() {
        for c in [
            DependencyCondition::OnSuccess,
            DependencyCondition::OnFailure,
            DependencyCondition::OnComplete,
        ] {
            assert_eq!(condition_from_i32(condition_to_i32(c)), c);
        }
    }

    #[test]
    fn new_workflow_starts_pending() {
        let w = Workflow::new("wf-1", "name", "owner", 50, vec![WorkflowJob::new("a")]);
        assert_eq!(w.status(), WorkflowStatus::Pending);
        assert!(w.created_at_nanos > 0);
    }

    #[test]
    fn workflow_job_round_trips_through_encode_decode() {
        use prost::Message;

        let wj = WorkflowJob::new("train")
            .depends_on(["preprocess"])
            .condition(DependencyCondition::OnFailure)
            .with_priority(90);
        let bytes = wj.encode_to_vec();
        let decoded = WorkflowJob::decode(bytes.as_slice()).expect("decode");
        assert_eq!(decoded.name, "train");
        assert_eq!(decoded.depends_on, vec!["preprocess".to_string()]);
        assert_eq!(decoded.condition_value(), DependencyCondition::OnFailure);
        assert_eq!(decoded.priority, Some(90));
    }

    #[test]
    fn workflow_job_spec_round_trips_through_encode_decode() {
        use prost::Message;

        let spec = crate::record::JobSpec {
            command: "preprocess.py".to_string(),
            args: vec!["--input".to_string(), "{{dataset}}".to_string()],
            ..Default::default()
        };
        let wj = WorkflowJob::new("preprocess").with_spec(spec);
        let bytes = wj.encode_to_vec();
        let decoded = WorkflowJob::decode(bytes.as_slice()).expect("decode");
        let decoded_spec = decoded.spec.expect("spec present");
        assert_eq!(decoded_spec.command, "preprocess.py");
        assert_eq!(decoded_spec.args, vec!["--input", "{{dataset}}"]);
    }

    #[test]
    fn workflow_tags_and_params_round_trip() {
        use prost::Message;

        let mut tags = HashMap::new();
        tags.insert("team".to_string(), "ml".to_string());
        let mut params = HashMap::new();
        params.insert("dataset".to_string(), "s3://bucket/data".to_string());

        let w = Workflow::new("wf-tags", "name", "owner", 50, vec![WorkflowJob::new("a")])
            .with_tags(tags)
            .with_params(params);
        let bytes = w.encode_to_vec();
        let decoded = Workflow::decode(bytes.as_slice()).expect("decode");

        assert_eq!(decoded.tags.get("team"), Some(&"ml".to_string()));
        assert_eq!(
            decoded.params.get("dataset"),
            Some(&"s3://bucket/data".to_string())
        );
    }
}
