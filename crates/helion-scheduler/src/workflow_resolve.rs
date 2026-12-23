//! Step-3 artifact-reference resolution.
//!
//! Ported from `internal/cluster/workflow_resolve.go`. A workflow job's
//! input can declare `from: "<upstream_name>.<output_name>"` in place of a
//! concrete URI. [`resolve_job_inputs`] is the dispatch-time resolver that
//! rewrites each such reference into the actual URI (+ SHA256) the
//! upstream job published, read from its [`crate::record::JobSpec::resolved_outputs`].
//!
//! The resolver is the coordinator's trust boundary for cross-job data
//! flow: it refuses to build a dispatch request with an unresolved `from`,
//! so a workflow bug that skipped DAG validation cannot smuggle a
//! placeholder reference onto a node.
//!
//! ## Why a trait here, not a generic-only or closure-only signature
//!
//! [`JobLookup`] is a legitimate narrow-interface case per the rewrite's
//! "don't transliterate 1:1" rule: it lets unit tests drive
//! [`resolve_job_inputs`] with an in-memory `HashMap` fake instead of a
//! full [`crate::store::JobStore`] (which requires opening a real
//! `helion-persistence::Store` on disk), and production code can hand it
//! `&JobStore` directly via the blanket-style impl below — genuine
//! polymorphism, not a trait-for-one-impl.

use crate::record::{ArtifactBindingRecord, ArtifactOutputRecord, JobRecord};
use crate::status::JobStatus;

/// The narrow read capability [`resolve_job_inputs`] needs from a job
/// store. Defined as a trait (not a concrete `&JobStore` parameter) so
/// unit tests can drive it without standing up a full persisted store.
pub trait JobLookup {
    fn get(&self, job_id: &str) -> Option<JobRecord>;
}

/// Errors surfaced by [`resolve_job_inputs`]. All variants indicate a
/// workflow bug: the DAG validator (`helion_dag::validate_dag`) should
/// have ruled out a malformed `from` reference at submit time, and the
/// scheduler's dependency gate should prevent dispatch before an upstream
/// completes — so any of these firing at resolve time means something
/// upstream of this function let a bad state through.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ResolveError {
    /// A `from` reference exists on a job with no `workflow_id` — it
    /// should have been rejected by the submit validators.
    #[error("resolve: from on non-workflow job")]
    NotWorkflow,

    /// `from` is not shaped like `"<upstream>.<output>"` (empty, no dot,
    /// or a leading/trailing dot).
    #[error(r#"resolve: input {input:?}: from must be "<upstream>.<output>""#)]
    MalformedFrom { input: String },

    /// The coordinator cannot locate the upstream job by ID — possible on
    /// a partially recovered coordinator or a hand-edited store.
    #[error("resolve: upstream job not found: {upstream_id}")]
    UpstreamMissing { upstream_id: String },

    /// The upstream exists but has not reached `Completed`. A slip through
    /// here means the dependency condition was `on_failure`/`on_complete`
    /// and the upstream is not ready to attest its outputs.
    #[error("resolve: upstream not completed: {upstream_id} is {status:?}")]
    UpstreamNotCompleted {
        upstream_id: String,
        status: JobStatus,
    },

    /// The upstream completed but its `resolved_outputs` carries no entry
    /// with the requested name.
    #[error("resolve: upstream output not found: {upstream_id} has no output {output:?}")]
    OutputMissing { upstream_id: String, output: String },
}

pub type Result<T> = std::result::Result<T, ResolveError>;

/// Rewrites every input with a non-empty `from` into a concrete URI drawn
/// from the upstream job's `resolved_outputs`. Returns a **copy** of
/// `job`'s inputs — the caller is responsible for persisting the original
/// (unresolved) `from` on the stored [`JobRecord`] so the lineage stays
/// auditable across retries; this function never mutates `job` in place.
///
/// If no input carries a `from` reference, returns `job.inputs.clone()`
/// unchanged (still a copy, to keep the signature uniform — the early-exit
/// optimization is in not touching the persisted record, not in avoiding
/// this clone, which is cheap relative to the lookups below).
pub fn resolve_job_inputs(
    job: &JobRecord,
    jobs: &dyn JobLookup,
) -> Result<Vec<ArtifactBindingRecord>> {
    let spec = job.spec.as_ref();
    let inputs: &[ArtifactBindingRecord] = spec.map(|s| s.inputs.as_slice()).unwrap_or(&[]);

    if !has_any_from_ref(inputs) {
        return Ok(inputs.to_vec());
    }

    let workflow_id = spec.and_then(|s| s.workflow_id.as_deref());
    let Some(workflow_id) = workflow_id else {
        return Err(ResolveError::NotWorkflow);
    };

    let mut out: Vec<ArtifactBindingRecord> = inputs.to_vec();
    for binding in &mut out {
        let Some(from) = binding.from.as_deref() else {
            continue;
        };
        if from.is_empty() {
            continue;
        }

        let Some((upstream_name, output_name)) = helion_dag::split_dot_ref(from) else {
            return Err(ResolveError::MalformedFrom {
                input: binding.name.clone(),
            });
        };

        let upstream_id = format!("{workflow_id}/{upstream_name}");
        let upstream = jobs
            .get(&upstream_id)
            .ok_or_else(|| ResolveError::UpstreamMissing {
                upstream_id: upstream_id.clone(),
            })?;

        if upstream.status() != JobStatus::Completed {
            return Err(ResolveError::UpstreamNotCompleted {
                upstream_id,
                status: upstream.status(),
            });
        }

        let upstream_outputs: &[ArtifactOutputRecord] = upstream
            .spec
            .as_ref()
            .map(|s| s.resolved_outputs.as_slice())
            .unwrap_or(&[]);
        let found = find_resolved_output(upstream_outputs, output_name).ok_or_else(|| {
            ResolveError::OutputMissing {
                upstream_id: upstream_id.clone(),
                output: output_name.to_string(),
            }
        })?;

        // Copy the upstream's committed SHA-256 onto the downstream's
        // input so the node's stager can verify the download via
        // artifacts.GetAndVerify. `from` is kept on the returned copy too
        // (the dispatch-time request carries uri + sha256 + from; only
        // the *persisted* record's `from` matters for lineage, and this
        // function never touches that).
        binding.uri = Some(found.uri.clone());
        binding.sha256 = found.sha256.clone();
    }

    Ok(out)
}

/// Cheap early-exit: most jobs don't carry any `from` references, so avoid
/// the defensive `Vec` copy when none are present.
fn has_any_from_ref(bindings: &[ArtifactBindingRecord]) -> bool {
    bindings
        .iter()
        .any(|b| b.from.as_deref().is_some_and(|f| !f.is_empty()))
}

/// Returns the first `resolved_outputs` entry whose name matches, or
/// `None` if no such entry exists. Order matters only if a job somehow
/// reported two outputs with the same name (allowed upstream of this
/// function) — first-wins is the conservative choice, matching the Go
/// original's `findResolvedOutput`.
fn find_resolved_output<'a>(
    outs: &'a [ArtifactOutputRecord],
    name: &str,
) -> Option<&'a ArtifactOutputRecord> {
    outs.iter().find(|o| o.name == name)
}

/// In-memory [`JobLookup`] fake for tests — mirrors the role Go's table of
/// `*cpb.Job` plays in `workflow_resolve_test.go`.
#[cfg(test)]
pub(crate) struct FakeJobLookup(pub std::collections::HashMap<String, JobRecord>);

#[cfg(test)]
impl JobLookup for FakeJobLookup {
    fn get(&self, job_id: &str) -> Option<JobRecord> {
        self.0.get(job_id).cloned()
    }
}

/// Production [`JobLookup`] impl over the real store — `get` already
/// returns `Result<JobRecord>`; a lookup miss collapses to `None` here so
/// [`resolve_job_inputs`] can surface its own `UpstreamMissing` variant
/// instead of leaking `JobStoreError`.
impl JobLookup for crate::store::JobStore {
    fn get(&self, job_id: &str) -> Option<JobRecord> {
        crate::store::JobStore::get(self, job_id).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::JobSpec;
    use std::collections::HashMap;

    fn binding(name: &str, from: Option<&str>) -> ArtifactBindingRecord {
        ArtifactBindingRecord {
            name: name.to_string(),
            uri: None,
            from: from.map(str::to_string),
            local_path: None,
            sha256: None,
        }
    }

    fn job_with_inputs(
        id: &str,
        workflow_id: Option<&str>,
        inputs: Vec<ArtifactBindingRecord>,
    ) -> JobRecord {
        let spec = JobSpec {
            inputs,
            workflow_id: workflow_id.map(str::to_string),
            ..Default::default()
        };
        JobRecord::new(id).with_spec(spec)
    }

    fn completed_upstream(id: &str, outputs: Vec<ArtifactOutputRecord>) -> JobRecord {
        let spec = JobSpec {
            resolved_outputs: outputs,
            ..Default::default()
        };
        let mut j = JobRecord::new(id).with_spec(spec);
        j.set_status(JobStatus::Completed);
        j
    }

    #[test]
    fn no_from_refs_returns_inputs_unchanged() {
        let job = job_with_inputs("wf-1/train", Some("wf-1"), vec![binding("data", Some(""))]);
        let jobs = FakeJobLookup(HashMap::new());
        let out = resolve_job_inputs(&job, &jobs).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].uri, None);
    }

    #[test]
    fn job_with_no_spec_returns_empty() {
        let job = JobRecord::new("no-spec");
        let jobs = FakeJobLookup(HashMap::new());
        assert_eq!(resolve_job_inputs(&job, &jobs).unwrap(), vec![]);
    }

    #[test]
    fn from_ref_on_non_workflow_job_errors() {
        let job = job_with_inputs("job-1", None, vec![binding("data", Some("preprocess.OUT"))]);
        let jobs = FakeJobLookup(HashMap::new());
        let err = resolve_job_inputs(&job, &jobs).unwrap_err();
        assert_eq!(err, ResolveError::NotWorkflow);
    }

    #[test]
    fn malformed_from_ref_errors() {
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding("data", Some("no-dot"))],
        );
        let jobs = FakeJobLookup(HashMap::new());
        let err = resolve_job_inputs(&job, &jobs).unwrap_err();
        assert_eq!(
            err,
            ResolveError::MalformedFrom {
                input: "data".to_string()
            }
        );
    }

    #[test]
    fn missing_upstream_errors() {
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding("data", Some("preprocess.OUT"))],
        );
        let jobs = FakeJobLookup(HashMap::new());
        let err = resolve_job_inputs(&job, &jobs).unwrap_err();
        assert_eq!(
            err,
            ResolveError::UpstreamMissing {
                upstream_id: "wf-1/preprocess".to_string()
            }
        );
    }

    #[test]
    fn upstream_not_completed_errors() {
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding("data", Some("preprocess.OUT"))],
        );
        let mut upstream = job_with_inputs("wf-1/preprocess", Some("wf-1"), vec![]);
        upstream.set_status(JobStatus::Running);
        let mut map = HashMap::new();
        map.insert("wf-1/preprocess".to_string(), upstream);
        let jobs = FakeJobLookup(map);

        let err = resolve_job_inputs(&job, &jobs).unwrap_err();
        assert_eq!(
            err,
            ResolveError::UpstreamNotCompleted {
                upstream_id: "wf-1/preprocess".to_string(),
                status: JobStatus::Running
            }
        );
    }

    #[test]
    fn output_missing_errors() {
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding("data", Some("preprocess.OUT"))],
        );
        let upstream = completed_upstream("wf-1/preprocess", vec![]);
        let mut map = HashMap::new();
        map.insert("wf-1/preprocess".to_string(), upstream);
        let jobs = FakeJobLookup(map);

        let err = resolve_job_inputs(&job, &jobs).unwrap_err();
        assert_eq!(
            err,
            ResolveError::OutputMissing {
                upstream_id: "wf-1/preprocess".to_string(),
                output: "OUT".to_string()
            }
        );
    }

    #[test]
    fn successful_resolution_copies_uri_and_sha256_and_keeps_from() {
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding("data", Some("preprocess.OUT"))],
        );
        let upstream = completed_upstream(
            "wf-1/preprocess",
            vec![ArtifactOutputRecord {
                name: "OUT".to_string(),
                uri: "s3://bucket/preprocessed".to_string(),
                size: 4096,
                sha256: Some("abc123".to_string()),
            }],
        );
        let mut map = HashMap::new();
        map.insert("wf-1/preprocess".to_string(), upstream);
        let jobs = FakeJobLookup(map);

        let out = resolve_job_inputs(&job, &jobs).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].uri.as_deref(), Some("s3://bucket/preprocessed"));
        assert_eq!(out[0].sha256.as_deref(), Some("abc123"));
        assert_eq!(out[0].from.as_deref(), Some("preprocess.OUT"));
    }

    #[test]
    fn plain_uri_inputs_without_from_are_left_alone() {
        let mut binding_with_uri = binding("data", None);
        binding_with_uri.uri = Some("s3://bucket/plain".to_string());
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding_with_uri, binding("model", Some("preprocess.OUT"))],
        );
        let upstream = completed_upstream(
            "wf-1/preprocess",
            vec![ArtifactOutputRecord {
                name: "OUT".to_string(),
                uri: "s3://bucket/out".to_string(),
                size: 0,
                sha256: None,
            }],
        );
        let mut map = HashMap::new();
        map.insert("wf-1/preprocess".to_string(), upstream);
        let jobs = FakeJobLookup(map);

        let out = resolve_job_inputs(&job, &jobs).unwrap();
        assert_eq!(out[0].uri.as_deref(), Some("s3://bucket/plain"));
        assert_eq!(out[1].uri.as_deref(), Some("s3://bucket/out"));
    }

    #[test]
    fn does_not_mutate_original_job() {
        let job = job_with_inputs(
            "wf-1/train",
            Some("wf-1"),
            vec![binding("data", Some("preprocess.OUT"))],
        );
        let upstream = completed_upstream(
            "wf-1/preprocess",
            vec![ArtifactOutputRecord {
                name: "OUT".to_string(),
                uri: "s3://bucket/out".to_string(),
                size: 0,
                sha256: None,
            }],
        );
        let mut map = HashMap::new();
        map.insert("wf-1/preprocess".to_string(), upstream);
        let jobs = FakeJobLookup(map);

        let _ = resolve_job_inputs(&job, &jobs).unwrap();
        // The original job's spec.inputs[0].uri is still unresolved —
        // resolve_job_inputs returned a copy, never wrote through `job`.
        assert_eq!(job.spec.as_ref().unwrap().inputs[0].uri, None);
    }

    #[test]
    fn workflow_store_job_store_satisfies_job_lookup() {
        // Compile-time check that the production JobStore impl exists and
        // type-checks against the trait object signature used above.
        fn assert_impl<T: JobLookup>() {}
        assert_impl::<crate::store::JobStore>();
    }
}
