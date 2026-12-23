//! Pure DAG validation for workflow job dependencies — no I/O, so this
//! crate can later target `wasm32-unknown-unknown` and be shared with the
//! dashboard (see `docs/architecture/rust-rewrite.md`'s "wasm" section).
//!
//! Ported from `internal/cluster/dag.go` (frozen on the `v2` branch).

use std::collections::{HashMap, HashSet};

/// When a downstream job runs relative to its upstream's outcome.
/// Mirrors `coordinatorpb.DependencyCondition`; default is `OnSuccess`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DependencyCondition {
    #[default]
    OnSuccess,
    OnFailure,
    OnComplete,
}

impl std::fmt::Display for DependencyCondition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            DependencyCondition::OnSuccess => "on_success",
            DependencyCondition::OnFailure => "on_failure",
            DependencyCondition::OnComplete => "on_complete",
        };
        f.write_str(s)
    }
}

/// One artifact input/output binding on a `WorkflowJob`.
/// Mirrors the subset of `coordinatorpb.ArtifactBinding` the DAG cares about.
#[derive(Debug, Clone, Default)]
pub struct ArtifactBinding {
    pub name: String,
    /// Set on inputs that resolve from an upstream job's output, in the
    /// form `"<upstream>.<output>"`. Mutually exclusive with a concrete URI.
    pub from: String,
}

impl ArtifactBinding {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            from: String::new(),
        }
    }

    pub fn with_from(name: impl Into<String>, from: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            from: from.into(),
        }
    }
}

/// One job within a workflow DAG. Mirrors the DAG-relevant subset of
/// `coordinatorpb.WorkflowJob` — fields with no bearing on graph shape
/// (command, env, secrets, etc.) are not modeled here.
#[derive(Debug, Clone, Default)]
pub struct WorkflowJob {
    pub name: String,
    pub depends_on: Vec<String>,
    pub condition: DependencyCondition,
    pub inputs: Vec<ArtifactBinding>,
    pub outputs: Vec<ArtifactBinding>,
}

impl WorkflowJob {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn depends_on(mut self, deps: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    pub fn condition(mut self, c: DependencyCondition) -> Self {
        self.condition = c;
        self
    }

    pub fn inputs(mut self, inputs: impl IntoIterator<Item = ArtifactBinding>) -> Self {
        self.inputs = inputs.into_iter().collect();
        self
    }

    pub fn outputs(mut self, outputs: impl IntoIterator<Item = ArtifactBinding>) -> Self {
        self.outputs = outputs.into_iter().collect();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DagError {
    #[error("dag: job name must not be empty")]
    EmptyName,

    #[error("dag: duplicate job name: {0:?}")]
    DuplicateName(String),

    #[error("dag: job {job:?} references unknown dependency {dep:?}")]
    UnknownDep { job: String, dep: String },

    #[error("dag: job depends on itself: {0:?}")]
    SelfDep(String),

    #[error("dag: cycle detected: involves {}", .0.join(", "))]
    Cycle(Vec<String>),

    #[error("dag: job {job:?} input {input:?} → {upstream:?} references unknown upstream job")]
    UnknownFrom {
        job: String,
        input: String,
        upstream: String,
    },

    #[error(
        "dag: job {job:?} input {input:?} → {upstream:?} (add it to depends_on): not an ancestor"
    )]
    FromNotAncestor {
        job: String,
        input: String,
        upstream: String,
    },

    #[error("dag: job {job:?} input {input:?} → {upstream:?}.{output:?}: unknown output")]
    FromUnknownOutput {
        job: String,
        input: String,
        upstream: String,
        output: String,
    },

    #[error(
        "dag: job {job:?} input {input:?} → {upstream:?}: job's condition is {condition}, but from-references need on_success so the upstream's outputs exist"
    )]
    FromConditionUnreachable {
        job: String,
        input: String,
        upstream: String,
        condition: DependencyCondition,
    },

    #[error(r#"dag: job {job:?}: input {input:?}: from must be "<upstream>.<output>""#)]
    FromMalformed { job: String, input: String },
}

/// Checks that `jobs` form a valid directed acyclic graph: unique
/// non-empty names, dependency references that resolve, no self-deps, no
/// cycles, and (run last, once acyclicity is established) that every
/// `from` reference names a reachable ancestor output.
pub fn validate_dag(jobs: &[WorkflowJob]) -> Result<(), DagError> {
    if jobs.is_empty() {
        return Ok(());
    }

    let mut names: HashSet<&str> = HashSet::with_capacity(jobs.len());
    for j in jobs {
        if j.name.is_empty() {
            return Err(DagError::EmptyName);
        }
        if !names.insert(j.name.as_str()) {
            return Err(DagError::DuplicateName(j.name.clone()));
        }
    }

    for j in jobs {
        for dep in &j.depends_on {
            if dep == &j.name {
                return Err(DagError::SelfDep(j.name.clone()));
            }
            if !names.contains(dep.as_str()) {
                return Err(DagError::UnknownDep {
                    job: j.name.clone(),
                    dep: dep.clone(),
                });
            }
        }
    }

    topological_sort(jobs)?;

    validate_from_references(jobs)
}

/// Splits `"<upstream>.<output>"` at the **last** `.`. Returns `None` for
/// malformed input so the caller can surface a shape error.
///
/// `pub` (not crate-private) so `helion-scheduler`'s `workflow_resolve` and
/// `workflow_lineage` modules (#76) can share this exact rule instead of
/// each reimplementing it — the Go reference duplicates this same split
/// across `dispatch.go`/`workflow_resolve.go`/`workflow_lineage.go`
/// (`splitDotRef`/`splitFromRef`/`firstFromRef`); the Rust port
/// deliberately keeps one implementation instead of mirroring that
/// duplication.
pub fn split_dot_ref(reference: &str) -> Option<(&str, &str)> {
    let dot = reference.rfind('.')?;
    if dot == 0 || dot == reference.len() - 1 {
        return None;
    }
    Some((&reference[..dot], &reference[dot + 1..]))
}

fn validate_from_references(jobs: &[WorkflowJob]) -> Result<(), DagError> {
    let by_name: HashMap<&str, &WorkflowJob> = jobs.iter().map(|j| (j.name.as_str(), j)).collect();

    let ancestors_of = |target: &str| -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut stack: Vec<String> = by_name
            .get(target)
            .map(|j| j.depends_on.clone())
            .unwrap_or_default();
        while let Some(n) = stack.pop() {
            if !seen.insert(n.clone()) {
                continue;
            }
            if let Some(up) = by_name.get(n.as_str()) {
                stack.extend(up.depends_on.iter().cloned());
            }
        }
        seen
    };

    for j in jobs {
        let mut ancestors: Option<HashSet<String>> = None;
        for input in &j.inputs {
            if input.from.is_empty() {
                continue;
            }

            if j.condition != DependencyCondition::OnSuccess {
                return Err(DagError::FromConditionUnreachable {
                    job: j.name.clone(),
                    input: input.name.clone(),
                    upstream: input.from.clone(),
                    condition: j.condition,
                });
            }

            let Some((upstream, out_name)) = split_dot_ref(&input.from) else {
                return Err(DagError::FromMalformed {
                    job: j.name.clone(),
                    input: input.name.clone(),
                });
            };

            let up_job = *by_name.get(upstream).ok_or_else(|| DagError::UnknownFrom {
                job: j.name.clone(),
                input: input.name.clone(),
                upstream: upstream.to_string(),
            })?;

            let anc = ancestors.get_or_insert_with(|| ancestors_of(&j.name));
            if !anc.contains(upstream) {
                return Err(DagError::FromNotAncestor {
                    job: j.name.clone(),
                    input: input.name.clone(),
                    upstream: upstream.to_string(),
                });
            }

            if !up_job.outputs.iter().any(|o| o.name == out_name) {
                return Err(DagError::FromUnknownOutput {
                    job: j.name.clone(),
                    input: input.name.clone(),
                    upstream: upstream.to_string(),
                    output: out_name.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Returns job names ordered so every job appears after all of its
/// dependencies (Kahn's algorithm). `Err(DagError::Cycle)` if the graph
/// contains one, naming the jobs still stuck with nonzero in-degree.
pub fn topological_sort(jobs: &[WorkflowJob]) -> Result<Vec<String>, DagError> {
    let mut in_degree: HashMap<&str, usize> = HashMap::with_capacity(jobs.len());
    let mut downstream: HashMap<&str, Vec<&str>> = HashMap::with_capacity(jobs.len());

    for j in jobs {
        in_degree.entry(j.name.as_str()).or_insert(0);
        for dep in &j.depends_on {
            downstream
                .entry(dep.as_str())
                .or_default()
                .push(j.name.as_str());
            *in_degree.entry(j.name.as_str()).or_insert(0) += 1;
        }
    }

    let mut queue: Vec<&str> = jobs
        .iter()
        .filter(|j| in_degree[j.name.as_str()] == 0)
        .map(|j| j.name.as_str())
        .collect();

    let mut sorted: Vec<String> = Vec::with_capacity(jobs.len());
    let mut i = 0;
    while i < queue.len() {
        let name = queue[i];
        i += 1;
        sorted.push(name.to_string());
        if let Some(children) = downstream.get(name) {
            for &child in children {
                let deg = in_degree.get_mut(child).unwrap();
                *deg -= 1;
                if *deg == 0 {
                    queue.push(child);
                }
            }
        }
    }

    if sorted.len() != jobs.len() {
        let mut cycle_nodes: Vec<String> = in_degree
            .iter()
            .filter(|(_, &deg)| deg > 0)
            .map(|(name, _)| name.to_string())
            .collect();
        cycle_nodes.sort();
        return Err(DagError::Cycle(cycle_nodes));
    }

    Ok(sorted)
}

/// All job names transitively downstream of `name` (not including `name`
/// itself). Used for cascading skip/cancel.
pub fn descendants(jobs: &[WorkflowJob], name: &str) -> Vec<String> {
    let mut downstream: HashMap<&str, Vec<&str>> = HashMap::with_capacity(jobs.len());
    for j in jobs {
        for dep in &j.depends_on {
            downstream
                .entry(dep.as_str())
                .or_default()
                .push(j.name.as_str());
        }
    }

    let mut visited: HashSet<&str> = HashSet::new();
    let mut queue: Vec<&str> = vec![name];
    let mut result = Vec::new();

    let mut i = 0;
    while i < queue.len() {
        let curr = queue[i];
        i += 1;
        if let Some(children) = downstream.get(curr) {
            for &child in children {
                if visited.insert(child) {
                    result.push(child.to_string());
                    queue.push(child);
                }
            }
        }
    }

    result
}

/// Names of jobs with no dependencies — eligible for immediate dispatch
/// when a workflow starts.
pub fn root_jobs(jobs: &[WorkflowJob]) -> Vec<String> {
    jobs.iter()
        .filter(|j| j.depends_on.is_empty())
        .map(|j| j.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str) -> WorkflowJob {
        WorkflowJob::new(name)
    }

    // ── validate_dag ─────────────────────────────────────────────────

    #[test]
    fn validate_dag_empty_jobs() {
        assert_eq!(validate_dag(&[]), Ok(()));
    }

    #[test]
    fn validate_dag_single_job() {
        assert_eq!(validate_dag(&[job("build")]), Ok(()));
    }

    #[test]
    fn validate_dag_linear_chain() {
        let jobs = [
            job("a"),
            job("b").depends_on(["a"]),
            job("c").depends_on(["b"]),
        ];
        assert_eq!(validate_dag(&jobs), Ok(()));
    }

    #[test]
    fn validate_dag_diamond_shape() {
        let jobs = [
            job("build"),
            job("test").depends_on(["build"]),
            job("lint").depends_on(["build"]),
            job("deploy").depends_on(["test", "lint"]),
        ];
        assert_eq!(validate_dag(&jobs), Ok(()));
    }

    #[test]
    fn validate_dag_empty_name() {
        assert_eq!(validate_dag(&[job("")]), Err(DagError::EmptyName));
    }

    #[test]
    fn validate_dag_duplicate_name() {
        let jobs = [job("build"), job("build")];
        assert_eq!(
            validate_dag(&jobs),
            Err(DagError::DuplicateName("build".into()))
        );
    }

    #[test]
    fn validate_dag_unknown_dependency() {
        let jobs = [job("build"), job("test").depends_on(["nonexistent"])];
        assert_eq!(
            validate_dag(&jobs),
            Err(DagError::UnknownDep {
                job: "test".into(),
                dep: "nonexistent".into()
            })
        );
    }

    #[test]
    fn validate_dag_self_dependency() {
        let jobs = [job("build").depends_on(["build"])];
        assert_eq!(validate_dag(&jobs), Err(DagError::SelfDep("build".into())));
    }

    #[test]
    fn validate_dag_direct_cycle() {
        let jobs = [job("a").depends_on(["b"]), job("b").depends_on(["a"])];
        assert!(matches!(validate_dag(&jobs), Err(DagError::Cycle(_))));
    }

    #[test]
    fn validate_dag_indirect_cycle() {
        let jobs = [
            job("a").depends_on(["c"]),
            job("b").depends_on(["a"]),
            job("c").depends_on(["b"]),
        ];
        assert!(matches!(validate_dag(&jobs), Err(DagError::Cycle(_))));
    }

    // ── topological_sort ─────────────────────────────────────────────

    #[test]
    fn topological_sort_linear_chain() {
        let jobs = [
            job("a"),
            job("b").depends_on(["a"]),
            job("c").depends_on(["b"]),
        ];
        let order = topological_sort(&jobs).unwrap();
        let idx = |n: &str| order.iter().position(|x| x == n).unwrap();
        assert!(idx("a") < idx("b") && idx("b") < idx("c"));
    }

    #[test]
    fn topological_sort_diamond() {
        let jobs = [
            job("build"),
            job("test").depends_on(["build"]),
            job("lint").depends_on(["build"]),
            job("deploy").depends_on(["test", "lint"]),
        ];
        let order = topological_sort(&jobs).unwrap();
        let idx = |n: &str| order.iter().position(|x| x == n).unwrap();
        assert!(idx("build") < idx("test") && idx("build") < idx("lint"));
        assert!(idx("test") < idx("deploy") && idx("lint") < idx("deploy"));
    }

    // ── descendants ──────────────────────────────────────────────────

    #[test]
    fn descendants_root() {
        let jobs = [
            job("build"),
            job("test").depends_on(["build"]),
            job("lint").depends_on(["build"]),
            job("deploy").depends_on(["test", "lint"]),
        ];
        let desc: HashSet<_> = descendants(&jobs, "build").into_iter().collect();
        assert!(desc.contains("test") && desc.contains("lint") && desc.contains("deploy"));
    }

    #[test]
    fn descendants_leaf() {
        let jobs = [job("build"), job("deploy").depends_on(["build"])];
        assert!(descendants(&jobs, "deploy").is_empty());
    }

    // ── root_jobs ────────────────────────────────────────────────────

    #[test]
    fn root_jobs_basic() {
        let jobs = [
            job("build"),
            job("setup"),
            job("test").depends_on(["build", "setup"]),
        ];
        let roots: HashSet<_> = root_jobs(&jobs).into_iter().collect();
        assert!(roots.contains("build") && roots.contains("setup") && !roots.contains("test"));
    }

    // ── from-reference validation ────────────────────────────────────

    #[test]
    fn from_ref_happy_path() {
        let jobs = [
            job("preprocess").outputs([ArtifactBinding::new("TRAIN")]),
            job("train")
                .depends_on(["preprocess"])
                .inputs([ArtifactBinding::with_from("DATA", "preprocess.TRAIN")]),
        ];
        assert_eq!(validate_dag(&jobs), Ok(()));
    }

    #[test]
    fn from_ref_transitive_ancestor() {
        let jobs = [
            job("ingest").outputs([ArtifactBinding::new("RAW")]),
            job("preprocess").depends_on(["ingest"]),
            job("train")
                .depends_on(["preprocess"])
                .inputs([ArtifactBinding::with_from("DATA", "ingest.RAW")]),
        ];
        assert_eq!(validate_dag(&jobs), Ok(()));
    }

    #[test]
    fn from_ref_unknown_upstream() {
        let jobs = [job("train").inputs([ArtifactBinding::with_from("DATA", "nonexistent.OUT")])];
        assert!(matches!(
            validate_dag(&jobs),
            Err(DagError::UnknownFrom { .. })
        ));
    }

    #[test]
    fn from_ref_non_ancestor() {
        let jobs = [
            job("preprocess").outputs([ArtifactBinding::new("TRAIN")]),
            job("train").inputs([ArtifactBinding::with_from("DATA", "preprocess.TRAIN")]),
        ];
        assert!(matches!(
            validate_dag(&jobs),
            Err(DagError::FromNotAncestor { .. })
        ));
    }

    #[test]
    fn from_ref_unknown_output_name() {
        let jobs = [
            job("preprocess").outputs([ArtifactBinding::new("TRAIN")]),
            job("train")
                .depends_on(["preprocess"])
                .inputs([ArtifactBinding::with_from("DATA", "preprocess.VAL")]),
        ];
        assert!(matches!(
            validate_dag(&jobs),
            Err(DagError::FromUnknownOutput { .. })
        ));
    }

    #[test]
    fn from_ref_rejects_malformed_shape() {
        let jobs = [
            job("a"),
            job("b")
                .depends_on(["a"])
                .inputs([ArtifactBinding::with_from("X", "no-dot")]),
        ];
        assert!(validate_dag(&jobs).is_err());
    }

    #[test]
    fn from_ref_cycle_still_detected() {
        let jobs = [job("a").depends_on(["b"]), job("b").depends_on(["a"])];
        assert!(matches!(validate_dag(&jobs), Err(DagError::Cycle(_))));
    }

    #[test]
    fn from_ref_rejected_under_on_failure() {
        let jobs = [
            job("train").outputs([ArtifactBinding::new("MODEL")]),
            job("cleanup")
                .depends_on(["train"])
                .condition(DependencyCondition::OnFailure)
                .inputs([ArtifactBinding::with_from("M", "train.MODEL")]),
        ];
        assert!(matches!(
            validate_dag(&jobs),
            Err(DagError::FromConditionUnreachable { .. })
        ));
    }

    #[test]
    fn from_ref_rejected_under_on_complete() {
        let jobs = [
            job("train").outputs([ArtifactBinding::new("MODEL")]),
            job("audit")
                .depends_on(["train"])
                .condition(DependencyCondition::OnComplete)
                .inputs([ArtifactBinding::with_from("M", "train.MODEL")]),
        ];
        assert!(matches!(
            validate_dag(&jobs),
            Err(DagError::FromConditionUnreachable { .. })
        ));
    }

    #[test]
    fn from_ref_on_success_still_allowed() {
        let jobs = [
            job("train").outputs([ArtifactBinding::new("MODEL")]),
            job("eval")
                .depends_on(["train"])
                .inputs([ArtifactBinding::with_from("M", "train.MODEL")]),
        ];
        assert_eq!(validate_dag(&jobs), Ok(()));
    }

    #[test]
    fn on_failure_without_from_ref_allowed() {
        let jobs = [
            job("train"),
            job("cleanup")
                .depends_on(["train"])
                .condition(DependencyCondition::OnFailure),
        ];
        assert_eq!(validate_dag(&jobs), Ok(()));
    }

    // ── property tests ───────────────────────────────────────────────

    proptest::proptest! {
        #[test]
        fn topo_sort_respects_linear_chain_of_any_length(n in 1usize..30) {
            let jobs: Vec<WorkflowJob> = (0..n)
                .map(|i| {
                    let name = format!("j{i}");
                    if i == 0 { WorkflowJob::new(name) } else { WorkflowJob::new(name).depends_on([format!("j{}", i - 1)]) }
                })
                .collect();
            let order = topological_sort(&jobs).unwrap();
            let idx = |name: &str| order.iter().position(|x| x == name).unwrap();
            for i in 1..n {
                let prev = format!("j{}", i - 1);
                let cur = format!("j{i}");
                proptest::prop_assert!(idx(&prev) < idx(&cur));
            }
        }

        #[test]
        fn validate_dag_never_panics_on_arbitrary_self_loops(n in 1usize..10) {
            let jobs: Vec<WorkflowJob> = (0..n)
                .map(|i| WorkflowJob::new(format!("j{i}")).depends_on([format!("j{i}")]))
                .collect();
            // Self-deps must always be rejected, never panic.
            let _ = validate_dag(&jobs);
        }
    }
}
