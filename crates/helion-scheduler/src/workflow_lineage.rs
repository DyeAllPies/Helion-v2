//! Coordinator-side lineage join.
//!
//! Ported from `internal/cluster/workflow_lineage.go`. Walks a workflow's
//! job spec, resolves each job's live status + resolved outputs via a job
//! lookup, joins outputs against the model registry by `source_job_id`,
//! and emits [`ArtifactEdge`]s for `from:` references.
//!
//! Doing the join here (rather than N+1 fan-out from a dashboard caller)
//! is the same rationale as the Go original's module doc comment.
//!
//! This module only shapes data. The `GET /workflows/{id}/lineage` handler,
//! with its access check and JSON shape, is in helion-api's
//! `workflow_handlers`.
//!
//! ## Why traits here, not concrete `&WorkflowStore`/`&JobStore` params
//!
//! Same rationale as [`crate::workflow_resolve::JobLookup`]: narrow,
//! genuinely-reused read capabilities that let tests drive
//! [`build_workflow_lineage`] with in-memory fakes instead of standing up
//! full persisted stores. [`LineageModelReader`] is additionally the seam
//! that lets this crate stay free of a hard dependency on `helion-registry`
//! — `helion-scheduler`'s `Cargo.toml` does not (and per the rewrite's
//! crate-layout plan should not) depend on `helion-registry`, so the
//! caller (`helion-api`, which already depends on both) is
//! responsible for handing in a `&dyn LineageModelReader` backed by a real
//! `helion_registry::RegistryStore`.

use crate::record::JobRecord;
use crate::workflow::Workflow;

// ── Response types ──────────────────────────────────────────────────────

/// The lineage response shape. Mirrors Go's `WorkflowLineage`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowLineage {
    pub workflow_id: String,
    pub name: String,
    pub status: String,
    pub jobs: Vec<LineageJob>,
    pub artifact_edges: Vec<ArtifactEdge>,
}

/// One job within the lineage view, plus its live status and the models
/// (if any) that point back at it via `source_job_id`. Mirrors Go's
/// `LineageJob`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LineageJob {
    pub name: String,
    /// Generated job ID; empty before `Start()` materializes it.
    pub job_id: Option<String>,
    pub status: String,
    pub command: Option<String>,
    pub depends_on: Vec<String>,
    pub outputs: Vec<LineageOutput>,
    pub models_produced: Vec<LineageModelRef>,
    pub node_id: Option<String>,
    /// `None` for a job that hasn't dispatched yet — mirrors Go's
    /// zero-`time.Time`-means-omit convention, expressed here as `Option`
    /// instead of a sentinel zero value.
    pub dispatched_at_nanos: Option<i64>,
    pub finished_at_nanos: Option<i64>,
    pub error: Option<String>,
    pub pending_diagnostic: Option<String>,
}

/// A trimmed [`crate::record::ArtifactOutputRecord`] for the lineage view.
#[derive(Debug, Clone, PartialEq)]
pub struct LineageOutput {
    pub name: String,
    pub uri: String,
    pub size: i64,
    pub sha256: Option<String>,
}

/// A pointer to a registered model produced by a job — bare (name,
/// version), matching Go's `LineageModelRef`.
#[derive(Debug, Clone, PartialEq)]
pub struct LineageModelRef {
    pub name: String,
    pub version: String,
}

/// One `from: upstream.OUTPUT` reference, distinct from the pure ordering
/// `depends_on` edge. Mirrors Go's `ArtifactEdge`.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactEdge {
    pub from_job: String,
    pub from_output: String,
    pub to_job: String,
    pub to_input: String,
}

// ── Errors ───────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LineageError {
    #[error("workflow lineage: not found: {0}")]
    NotFound(String),
    /// Kept apart from `NotFound`: a registry that cannot be read is a
    /// server fault, not a missing workflow.
    #[error("workflow lineage: model registry: {0}")]
    Models(String),
}

pub type Result<T> = std::result::Result<T, LineageError>;

// ── Read capabilities ────────────────────────────────────────────────────

/// Subset of `WorkflowStore` the builder needs — just `get`.
pub trait LineageWorkflowReader {
    fn get(&self, workflow_id: &str) -> Option<Workflow>;
}

/// Subset of `JobStore` the builder needs — just `get`.
pub trait LineageJobReader {
    fn get(&self, job_id: &str) -> Option<JobRecord>;
}

/// A produced model, narrowed to what the lineage view shows. Decouples
/// this crate from `helion-registry::Model`'s full shape (tags, shares,
/// dataset lineage, etc. aren't relevant here).
#[derive(Debug, Clone, PartialEq)]
pub struct ProducedModel {
    pub name: String,
    pub version: String,
}

/// Subset of `helion_registry::RegistryStore` the builder needs —
/// `list_by_source_job`, narrowed to just the (name, version) pairs the
/// lineage view shows.
pub trait LineageModelReader {
    fn list_by_source_job(
        &self,
        source_job_id: &str,
    ) -> std::result::Result<Vec<ProducedModel>, String>;
}

// ── Builder ──────────────────────────────────────────────────────────────

/// Joins a workflow's jobs against the job store and (optionally) the
/// model registry. Returns [`LineageError::NotFound`] when the workflow
/// does not exist.
///
/// `models: None` skips the produced-models join entirely — mirrors Go's
/// `if models != nil` guard, so a caller without the registry wired up
/// still gets a valid lineage response, just without `models_produced`.
///
/// Missing per-job data (job not yet created, or empty `resolved_outputs`
/// because the job hasn't completed) renders as a job with status
/// `"pending"` and no outputs — the lineage view is a snapshot; a running
/// workflow's mid-flight state is a valid render.
pub fn build_workflow_lineage(
    workflow_id: &str,
    workflows: &dyn LineageWorkflowReader,
    jobs: &dyn LineageJobReader,
    models: Option<&dyn LineageModelReader>,
) -> Result<WorkflowLineage> {
    let wf = workflows
        .get(workflow_id)
        .ok_or_else(|| LineageError::NotFound(workflow_id.to_string()))?;

    let mut lineage = WorkflowLineage {
        workflow_id: wf.id.clone(),
        name: wf.name.clone(),
        status: format!("{:?}", wf.status()).to_lowercase(),
        jobs: Vec::with_capacity(wf.jobs.len()),
        artifact_edges: Vec::new(),
    };

    // First pass: per-job records from the workflow spec, joined against
    // live job status where a JobID has been materialized.
    for wf_job in &wf.jobs {
        let mut lj = LineageJob {
            name: wf_job.name.clone(),
            job_id: wf_job.job_id.clone(),
            command: wf_job.spec.as_ref().map(|s| s.command.clone()),
            depends_on: wf_job.depends_on.clone(),
            status: "pending".to_string(),
            ..Default::default()
        };

        if let Some(job_id) = wf_job.job_id.as_deref() {
            if let Some(job) = jobs.get(job_id) {
                lj.status = job.status().as_str().to_string();
                lj.node_id = job.node_id.clone();
                lj.error = job.error.clone();
                lj.pending_diagnostic = job.unschedulable_reason.clone();
                lj.dispatched_at_nanos = job.dispatched_at_nanos;
                lj.finished_at_nanos = job.finished_at_nanos;

                if let Some(spec) = &job.spec {
                    lj.outputs = spec
                        .resolved_outputs
                        .iter()
                        .map(|out| LineageOutput {
                            name: out.name.clone(),
                            uri: out.uri.clone(),
                            size: out.size,
                            sha256: out.sha256.clone(),
                        })
                        .collect();
                }

                if let Some(models) = models {
                    let produced = models
                        .list_by_source_job(job_id)
                        .map_err(LineageError::Models)?;
                    lj.models_produced = produced
                        .into_iter()
                        .map(|m| LineageModelRef {
                            name: m.name,
                            version: m.version,
                        })
                        .collect();
                }
            }
        }

        lineage.jobs.push(lj);
    }

    // Second pass: artifact edges. Walk each job's declared inputs and
    // split any `from: "<upstream>.<name>"` reference into an edge — uses
    // the same `helion_dag::split_dot_ref` helper `workflow_resolve`
    // shares, so the two stay consistent by construction rather than by
    // convention.
    for wf_job in &wf.jobs {
        let Some(spec) = &wf_job.spec else { continue };
        for input in &spec.inputs {
            let Some(from) = input.from.as_deref() else {
                continue;
            };
            if from.is_empty() {
                continue;
            }
            let Some((upstream, output_name)) = helion_dag::split_dot_ref(from) else {
                continue;
            };
            lineage.artifact_edges.push(ArtifactEdge {
                from_job: upstream.to_string(),
                from_output: output_name.to_string(),
                to_job: wf_job.name.clone(),
                to_input: input.name.clone(),
            });
        }
    }

    Ok(lineage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{ArtifactBindingRecord, ArtifactOutputRecord, JobSpec};
    use crate::status::JobStatus;
    use crate::workflow::WorkflowJob;
    use std::collections::HashMap;

    struct FakeWorkflowReader(HashMap<String, Workflow>);
    impl LineageWorkflowReader for FakeWorkflowReader {
        fn get(&self, workflow_id: &str) -> Option<Workflow> {
            self.0.get(workflow_id).cloned()
        }
    }

    struct FakeJobReader(HashMap<String, JobRecord>);
    impl LineageJobReader for FakeJobReader {
        fn get(&self, job_id: &str) -> Option<JobRecord> {
            self.0.get(job_id).cloned()
        }
    }

    struct FakeModelReader(HashMap<String, Vec<ProducedModel>>);
    impl LineageModelReader for FakeModelReader {
        fn list_by_source_job(
            &self,
            source_job_id: &str,
        ) -> std::result::Result<Vec<ProducedModel>, String> {
            Ok(self.0.get(source_job_id).cloned().unwrap_or_default())
        }
    }

    #[test]
    fn unknown_workflow_returns_not_found() {
        let workflows = FakeWorkflowReader(HashMap::new());
        let jobs = FakeJobReader(HashMap::new());
        let err = build_workflow_lineage("nope", &workflows, &jobs, None).unwrap_err();
        assert_eq!(err, LineageError::NotFound("nope".to_string()));
    }

    #[test]
    fn pending_workflow_with_no_job_ids_renders_pending() {
        let wf = Workflow::new(
            "wf-1",
            "train-pipeline",
            "owner",
            50,
            vec![WorkflowJob::new("preprocess")],
        );
        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-1".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);
        let jobs = FakeJobReader(HashMap::new());

        let lineage = build_workflow_lineage("wf-1", &workflows, &jobs, None).unwrap();
        assert_eq!(lineage.jobs.len(), 1);
        assert_eq!(lineage.jobs[0].name, "preprocess");
        assert_eq!(lineage.jobs[0].status, "pending");
        assert!(lineage.jobs[0].job_id.is_none());
        assert!(lineage.jobs[0].outputs.is_empty());
    }

    #[test]
    fn materialized_job_joins_live_status_and_outputs() {
        let wf_job = WorkflowJob::new("preprocess").depends_on(Vec::<String>::new());
        let mut wf_job = wf_job;
        wf_job.job_id = Some("wf-1/preprocess".to_string());
        let wf = Workflow::new("wf-1", "pipeline", "owner", 50, vec![wf_job]);

        let spec = JobSpec {
            resolved_outputs: vec![ArtifactOutputRecord {
                name: "OUT".to_string(),
                uri: "s3://bucket/out".to_string(),
                size: 2048,
                sha256: Some("deadbeef".to_string()),
            }],
            ..Default::default()
        };
        let mut job = JobRecord::new("wf-1/preprocess").with_spec(spec);
        job.set_status(JobStatus::Completed);
        job.node_id = Some("node-1".to_string());

        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-1".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);

        let mut jobs_map = HashMap::new();
        jobs_map.insert("wf-1/preprocess".to_string(), job);
        let jobs = FakeJobReader(jobs_map);

        let lineage = build_workflow_lineage("wf-1", &workflows, &jobs, None).unwrap();
        assert_eq!(lineage.jobs[0].status, "completed");
        assert_eq!(lineage.jobs[0].node_id.as_deref(), Some("node-1"));
        assert_eq!(lineage.jobs[0].outputs.len(), 1);
        assert_eq!(lineage.jobs[0].outputs[0].uri, "s3://bucket/out");
        assert_eq!(
            lineage.jobs[0].outputs[0].sha256.as_deref(),
            Some("deadbeef")
        );
    }

    #[test]
    fn artifact_edges_derived_from_from_references() {
        let preprocess = WorkflowJob::new("preprocess").with_spec(JobSpec {
            outputs: vec![ArtifactBindingRecord {
                name: "TRAIN".to_string(),
                uri: None,
                from: None,
                local_path: None,
                sha256: None,
            }],
            ..Default::default()
        });
        let train = WorkflowJob::new("train")
            .depends_on(["preprocess"])
            .with_spec(JobSpec {
                inputs: vec![ArtifactBindingRecord {
                    name: "data".to_string(),
                    uri: None,
                    from: Some("preprocess.TRAIN".to_string()),
                    local_path: None,
                    sha256: None,
                }],
                ..Default::default()
            });
        let wf = Workflow::new("wf-edges", "pipeline", "owner", 50, vec![preprocess, train]);

        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-edges".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);
        let jobs = FakeJobReader(HashMap::new());

        let lineage = build_workflow_lineage("wf-edges", &workflows, &jobs, None).unwrap();
        assert_eq!(lineage.artifact_edges.len(), 1);
        let edge = &lineage.artifact_edges[0];
        assert_eq!(edge.from_job, "preprocess");
        assert_eq!(edge.from_output, "TRAIN");
        assert_eq!(edge.to_job, "train");
        assert_eq!(edge.to_input, "data");
    }

    #[test]
    fn malformed_from_ref_is_skipped_not_errored() {
        let train = WorkflowJob::new("train").with_spec(JobSpec {
            inputs: vec![ArtifactBindingRecord {
                name: "data".to_string(),
                uri: None,
                from: Some("no-dot".to_string()),
                local_path: None,
                sha256: None,
            }],
            ..Default::default()
        });
        let wf = Workflow::new("wf-bad", "pipeline", "owner", 50, vec![train]);
        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-bad".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);
        let jobs = FakeJobReader(HashMap::new());

        let lineage = build_workflow_lineage("wf-bad", &workflows, &jobs, None).unwrap();
        assert!(lineage.artifact_edges.is_empty());
    }

    #[test]
    fn models_none_skips_join() {
        let mut wf_job = WorkflowJob::new("train");
        wf_job.job_id = Some("wf-1/train".to_string());
        let wf = Workflow::new("wf-1", "pipeline", "owner", 50, vec![wf_job]);

        let mut job = JobRecord::new("wf-1/train");
        job.set_status(JobStatus::Completed);

        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-1".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);
        let mut jobs_map = HashMap::new();
        jobs_map.insert("wf-1/train".to_string(), job);
        let jobs = FakeJobReader(jobs_map);

        let lineage = build_workflow_lineage("wf-1", &workflows, &jobs, None).unwrap();
        assert!(lineage.jobs[0].models_produced.is_empty());
    }

    #[test]
    fn models_some_joins_produced_models() {
        let mut wf_job = WorkflowJob::new("train");
        wf_job.job_id = Some("wf-1/train".to_string());
        let wf = Workflow::new("wf-1", "pipeline", "owner", 50, vec![wf_job]);

        let mut job = JobRecord::new("wf-1/train");
        job.set_status(JobStatus::Completed);

        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-1".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);
        let mut jobs_map = HashMap::new();
        jobs_map.insert("wf-1/train".to_string(), job);
        let jobs = FakeJobReader(jobs_map);

        let mut models_map = HashMap::new();
        models_map.insert(
            "wf-1/train".to_string(),
            vec![ProducedModel {
                name: "resnet".to_string(),
                version: "v1".to_string(),
            }],
        );
        let models = FakeModelReader(models_map);

        let lineage = build_workflow_lineage("wf-1", &workflows, &jobs, Some(&models)).unwrap();
        assert_eq!(lineage.jobs[0].models_produced.len(), 1);
        assert_eq!(lineage.jobs[0].models_produced[0].name, "resnet");
    }

    struct FailingModelReader;
    impl LineageModelReader for FailingModelReader {
        fn list_by_source_job(
            &self,
            _source_job_id: &str,
        ) -> std::result::Result<Vec<ProducedModel>, String> {
            Err("boom".to_string())
        }
    }

    #[test]
    fn model_registry_error_is_not_not_found() {
        let mut wf_job = WorkflowJob::new("train");
        wf_job.job_id = Some("wf-1/train".to_string());
        let wf = Workflow::new("wf-1", "pipeline", "owner", 50, vec![wf_job]);
        let workflows = FakeWorkflowReader(HashMap::from([("wf-1".to_string(), wf)]));
        let jobs = FakeJobReader(HashMap::from([(
            "wf-1/train".to_string(),
            JobRecord::new("wf-1/train"),
        )]));

        let err = build_workflow_lineage("wf-1", &workflows, &jobs, Some(&FailingModelReader))
            .unwrap_err();
        assert_eq!(err, LineageError::Models("boom".into()));
    }

    #[test]
    fn job_id_set_but_job_missing_from_store_still_renders_pending() {
        // Mirrors a workflow whose Start() raced ahead of JobStore::submit
        // persisting — a snapshot read should never panic on this.
        let mut wf_job = WorkflowJob::new("train");
        wf_job.job_id = Some("wf-1/train".to_string());
        let wf = Workflow::new("wf-1", "pipeline", "owner", 50, vec![wf_job]);
        let mut workflows_map = HashMap::new();
        workflows_map.insert("wf-1".to_string(), wf);
        let workflows = FakeWorkflowReader(workflows_map);
        let jobs = FakeJobReader(HashMap::new());

        let lineage = build_workflow_lineage("wf-1", &workflows, &jobs, None).unwrap();
        assert_eq!(lineage.jobs[0].status, "pending");
    }
}
