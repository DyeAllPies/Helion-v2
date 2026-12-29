//! `Scheduler` selects a worker node for each incoming job dispatch
//! request. Ported from `internal/cluster/scheduler.go` plus the
//! round-robin/least-loaded policies in `policy.go` (the
//! resource-aware policy, `policy_resource.go`, needs job resource
//! requests — [`crate::record::JobRecord`] has none yet, see
//! [`crate::usage`]'s module doc comment for the same gap — and is left
//! for a Phase-4 follow-up).
//!
//! ## `NodeSource`: the one Go-interface seam kept as a trait
//!
//! Everywhere else in this crate a Go interface with one production
//! implementation collapsed to a concrete type (see `store.rs`'s doc
//! comment on `JobPersister`). `NodeSource` is the exception: the Go
//! doc comment for `Scheduler` calls out that keeping node-list
//! retrieval behind a narrow interface is what makes the scheduler
//! "fully testable with a hand-constructed `[]*cpb.Node` slice — no
//! registry, no database required." That is real, load-bearing
//! polymorphism (tests want a fixed node list without standing up a
//! [`crate::registry::NodeRegistry`] and its `redb` backing store), not
//! a reflexive trait-per-struct, so it is kept.
//!
//! `Scheduler` itself is deliberately thin: given a list of healthy
//! nodes, pick one. Everything else (persisting the job record, sending
//! the dispatch RPC) belongs to whatever Phase-4 layer wires a real
//! gRPC client in — there is no `node_dispatcher.go` port in this crate;
//! see [`crate::recovery`]'s `NodeDispatcher` trait for the seam that
//! layer plugs into.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::node_record::NodeRecord;
use crate::usage::{apply_usage, NodeUsage};

/// Mirrors `ErrNoHealthyNodes`/`ErrNoNodeMatchesSelector`.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SchedulerError {
    #[error("scheduler: no healthy nodes available")]
    NoHealthyNodes,

    #[error("scheduler: no healthy node satisfies the job's node_selector")]
    NoNodeMatchesSelector,
}

/// `HELION_SCHEDULER` named a real Go policy this crate hasn't ported yet
/// (#160) — currently only `"resource-aware"` (see this module's doc
/// comment). Kept separate from [`SchedulerError`], which describes
/// `Scheduler::pick_for_job` runtime outcomes and is matched exhaustively
/// at call sites (`helion-api`'s dispatch path) that have nothing to do
/// with startup env-var parsing.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "HELION_SCHEDULER={0:?} is not supported: this coordinator has no Rust port of that Go policy \
     yet. Unset HELION_SCHEDULER (round-robin) or use HELION_SCHEDULER=least."
)]
pub struct UnsupportedPolicyError(pub String);

pub type Result<T> = std::result::Result<T, SchedulerError>;

/// The narrow interface `Scheduler` uses to obtain the current node list.
/// [`crate::registry::NodeRegistry`] satisfies this; tests can inject a
/// fixed `Vec<NodeRecord>`. Mirrors `NodeSource`.
pub trait NodeSource {
    fn healthy_nodes(&self) -> Vec<NodeRecord>;

    /// Every registered node regardless of health — used to distinguish
    /// "selector has no match at all" from "selector matches a node that
    /// is currently stale".
    fn snapshot(&self) -> Vec<NodeRecord>;

    /// Whether a node absent from [`NodeSource::snapshot`] can still register
    /// under `node_id`: a restarted registry lacks a node whose record
    /// expired, which comes back only by registering again. By default only
    /// the nodes in the snapshot can.
    fn may_return(&self, node_id: &str) -> bool {
        self.snapshot().iter().any(|n| n.node_id == node_id)
    }

    /// A number that goes up each time `node_id` registers. A source that
    /// takes no registrations stays at 0.
    fn registration_count(&self, _node_id: &str) -> u64 {
        0
    }
}

impl NodeSource for crate::registry::NodeRegistry {
    fn healthy_nodes(&self) -> Vec<NodeRecord> {
        crate::registry::NodeRegistry::healthy_nodes(self)
    }

    fn snapshot(&self) -> Vec<NodeRecord> {
        crate::registry::NodeRegistry::snapshot(self)
    }

    /// The enrolled set has no TTL, unlike the node records.
    fn may_return(&self, node_id: &str) -> bool {
        self.is_enrolled(node_id) && !self.is_revoked(node_id)
    }

    fn registration_count(&self, node_id: &str) -> u64 {
        self.register_count(node_id)
    }
}

/// A fixed node list — the test double the `NodeSource` doc comment
/// above describes.
impl NodeSource for Vec<NodeRecord> {
    fn healthy_nodes(&self) -> Vec<NodeRecord> {
        self.clone()
    }

    fn snapshot(&self) -> Vec<NodeRecord> {
        self.clone()
    }
}

/// Selects one node from a non-empty slice of healthy candidates.
/// Implementations must be safe for concurrent use. Mirrors `Policy`.
pub trait Policy {
    fn name(&self) -> &'static str;

    /// `nodes` is guaranteed non-empty — `Scheduler` does not call this
    /// otherwise.
    fn pick(&self, nodes: &[NodeRecord]) -> NodeRecord;
}

// ── Round-robin ──────────────────────────────────────────────────────

/// Cycles through the candidate set in rotation. Each distinct candidate
/// *set* (identified by its sorted node-ID list) gets its own counter, so
/// rotation within a selector- or GPU-filtered subset is fair rather than
/// biased by a single shared counter. Mirrors `RoundRobinPolicy`.
#[derive(Default)]
pub struct RoundRobinPolicy {
    counters: Mutex<HashMap<String, Arc<AtomicI64>>>,
}

impl RoundRobinPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    fn counter_for(&self, nodes: &[NodeRecord]) -> Arc<AtomicI64> {
        let key = candidate_set_key(nodes);
        let mut counters = self.counters.lock().expect("counters lock poisoned");
        counters
            .entry(key)
            .or_insert_with(|| Arc::new(AtomicI64::new(0)))
            .clone()
    }
}

impl Policy for RoundRobinPolicy {
    fn name(&self) -> &'static str {
        "round-robin"
    }

    fn pick(&self, nodes: &[NodeRecord]) -> NodeRecord {
        let counter = self.counter_for(nodes);
        let idx = (counter.fetch_add(1, Ordering::Relaxed) as usize) % nodes.len();
        nodes[idx].clone()
    }
}

/// Sorted, `|`-joined node-ID list — a stable identifier for a candidate
/// set so two calls with the same set (in any order) share a counter.
/// Mirrors `candidateSetKey`.
fn candidate_set_key(nodes: &[NodeRecord]) -> String {
    if nodes.len() == 1 {
        return nodes[0].node_id.clone();
    }
    let mut ids: Vec<&str> = nodes.iter().map(|n| n.node_id.as_str()).collect();
    ids.sort_unstable();
    ids.join("|")
}

// ── Least-loaded ─────────────────────────────────────────────────────

/// Picks the node with the fewest running jobs. Stateless — each call
/// scans the provided list. Mirrors `LeastLoadedPolicy`.
#[derive(Default)]
pub struct LeastLoadedPolicy;

impl LeastLoadedPolicy {
    pub fn new() -> Self {
        Self
    }
}

impl Policy for LeastLoadedPolicy {
    fn name(&self) -> &'static str {
        "least-loaded"
    }

    fn pick(&self, nodes: &[NodeRecord]) -> NodeRecord {
        nodes
            .iter()
            .min_by_key(|n| n.running_jobs)
            .expect("nodes is non-empty")
            .clone()
    }
}

// ── Policy factory ───────────────────────────────────────────────────

/// Builds a [`Policy`] from the `HELION_SCHEDULER` env var's raw value,
/// mirroring Go's `PolicyFromEnv`/`policy.go`. `None`/`""` and any value
/// Go doesn't itself recognize fall back to round-robin, matching Go's
/// "safe default" behavior for unrecognized strings. `"resource-aware"`
/// is a real Go policy (`NewResourceAwarePolicy`) with no Rust port yet —
/// unlike a truly unrecognized string, silently downgrading a named,
/// known policy to round-robin would surprise an operator carrying a Go
/// deployment's env over, so that one value is rejected instead (#160).
pub fn policy_from_env_value(
    value: Option<&str>,
) -> std::result::Result<Box<dyn Policy + Send + Sync>, UnsupportedPolicyError> {
    match value {
        Some("least") => Ok(Box::new(LeastLoadedPolicy::new())),
        Some("resource-aware") => Err(UnsupportedPolicyError("resource-aware".to_string())),
        _ => Ok(Box::new(RoundRobinPolicy::new())),
    }
}

// ── Scheduler ────────────────────────────────────────────────────────

/// Wraps a [`NodeSource`] and a [`Policy`] to select a dispatch target.
/// Mirrors `Scheduler`.
pub struct Scheduler {
    source: Arc<dyn NodeSource + Send + Sync>,
    policy: Box<dyn Policy + Send + Sync>,
    usage: RwLock<Option<HashMap<String, NodeUsage>>>,
}

impl Scheduler {
    pub fn new(
        source: Arc<dyn NodeSource + Send + Sync>,
        policy: Box<dyn Policy + Send + Sync>,
    ) -> Self {
        Self {
            source,
            policy,
            usage: RwLock::new(None),
        }
    }

    /// Updates the per-node resource usage subtracted from reported node
    /// totals before delegating to the policy. Intended to be called once
    /// per dispatch tick rather than per job. Mirrors `SetNodeUsage`.
    pub fn set_node_usage(&self, usage: HashMap<String, NodeUsage>) {
        *self.usage.write().expect("usage lock poisoned") = Some(usage);
    }

    fn node_usage(&self) -> Option<HashMap<String, NodeUsage>> {
        self.usage.read().expect("usage lock poisoned").clone()
    }

    /// Picks a node with no selector or GPU filtering. Mirrors `Pick`.
    pub fn pick(&self) -> Result<NodeRecord> {
        let nodes = self.source.healthy_nodes();
        if nodes.is_empty() {
            return Err(SchedulerError::NoHealthyNodes);
        }
        let usage = self.node_usage();
        Ok(self.policy.pick(&apply_usage(&nodes, usage.as_ref())))
    }

    /// Mirrors `PickForSelector`.
    pub fn pick_for_selector(&self, selector: &HashMap<String, String>) -> Result<NodeRecord> {
        self.pick_for_job(selector, 0)
    }

    /// Applies label-selector and GPU-capacity filtering before
    /// delegating to the policy. `gpus_requested == 0` disables the GPU
    /// filter. Mirrors `PickForJob`.
    pub fn pick_for_job(
        &self,
        selector: &HashMap<String, String>,
        gpus_requested: u32,
    ) -> Result<NodeRecord> {
        let nodes = self.source.healthy_nodes();
        if nodes.is_empty() {
            return Err(SchedulerError::NoHealthyNodes);
        }
        let usage = self.node_usage();
        let mut candidates = apply_usage(&nodes, usage.as_ref());
        if !selector.is_empty() {
            candidates = filter_by_selector(&candidates, selector);
        }
        if gpus_requested > 0 {
            candidates = filter_by_gpu(&candidates, gpus_requested);
        }
        if candidates.is_empty() {
            return Err(SchedulerError::NoNodeMatchesSelector);
        }
        Ok(self.policy.pick(&candidates))
    }

    pub fn policy_name(&self) -> &'static str {
        self.policy.name()
    }

    /// Exposes the configured `NodeSource` for the dispatch loop's
    /// unschedulable-reason classification (distinguishing "no node
    /// advertises these labels" from "matching nodes exist but are all
    /// stale"). Mirrors callers reaching `Scheduler.source.Snapshot()`.
    pub fn snapshot_all_nodes(&self) -> Vec<NodeRecord> {
        self.source.snapshot()
    }

    /// [`NodeSource::may_return`] of the configured source.
    pub fn node_may_return(&self, node_id: &str) -> bool {
        self.source.may_return(node_id)
    }

    /// [`NodeSource::registration_count`] of the configured source.
    pub fn node_registration_count(&self, node_id: &str) -> u64 {
        self.source.registration_count(node_id)
    }

    /// Whether `node_id` is among the source's healthy nodes.
    pub fn node_healthy(&self, node_id: &str) -> bool {
        self.source
            .healthy_nodes()
            .iter()
            .any(|n| n.node_id == node_id)
    }
}

/// Mirrors `filterByGPU`. `candidates` are assumed already passed through
/// `apply_usage`, so `total_gpus` reflects devices free right now.
fn filter_by_gpu(nodes: &[NodeRecord], gpus_requested: u32) -> Vec<NodeRecord> {
    nodes
        .iter()
        .filter(|n| n.total_gpus >= gpus_requested)
        .cloned()
        .collect()
}

/// Mirrors `filterBySelector`.
fn filter_by_selector(nodes: &[NodeRecord], selector: &HashMap<String, String>) -> Vec<NodeRecord> {
    nodes
        .iter()
        .filter(|n| node_matches_selector(n, selector))
        .cloned()
        .collect()
}

/// True iff every selector key is present in the node's labels with the
/// same value — exact-match only, no glob/In/NotIn. Mirrors
/// `nodeMatchesSelector`.
pub fn node_matches_selector(n: &NodeRecord, selector: &HashMap<String, String>) -> bool {
    selector.iter().all(|(k, v)| n.labels.get(k) == Some(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> NodeRecord {
        let mut n = NodeRecord::new(id, "10.0.0.1:9090");
        n.last_seen_nanos = Some(crate::node_record::now_nanos());
        n
    }

    fn scheduler_with(nodes: Vec<NodeRecord>, policy: Box<dyn Policy + Send + Sync>) -> Scheduler {
        Scheduler::new(Arc::new(nodes), policy)
    }

    // ── policy_from_env_value ───────────────────────────────────────

    #[test]
    fn policy_from_env_value_least_is_least_loaded() {
        let policy = policy_from_env_value(Some("least")).unwrap();
        assert_eq!(policy.name(), "least-loaded");
    }

    #[test]
    fn policy_from_env_value_unset_is_round_robin() {
        let policy = policy_from_env_value(None).unwrap();
        assert_eq!(policy.name(), "round-robin");
    }

    #[test]
    fn policy_from_env_value_unrecognized_is_round_robin() {
        let policy = policy_from_env_value(Some("unknown-policy")).unwrap();
        assert_eq!(policy.name(), "round-robin");
    }

    #[test]
    fn policy_from_env_value_resource_aware_is_rejected() {
        let err = match policy_from_env_value(Some("resource-aware")) {
            Err(err) => err,
            Ok(_) => panic!("resource-aware must be rejected, not silently downgraded"),
        };
        assert_eq!(err, UnsupportedPolicyError("resource-aware".to_string()));
    }

    // ── round-robin ──────────────────────────────────────────────────

    #[test]
    fn round_robin_cycles_through_nodes() {
        let nodes = vec![node("n1"), node("n2"), node("n3")];
        let sched = scheduler_with(nodes, Box::new(RoundRobinPolicy::new()));
        let picks: Vec<String> = (0..6).map(|_| sched.pick().unwrap().node_id).collect();
        assert_eq!(picks, vec!["n1", "n2", "n3", "n1", "n2", "n3"]);
    }

    #[test]
    fn round_robin_uses_separate_counters_per_candidate_set() {
        let policy = RoundRobinPolicy::new();
        let full = vec![node("n1"), node("n2")];
        let subset = vec![node("n1")];
        // Exhausting the full set's counter shouldn't perturb the
        // single-node subset's counter.
        assert_eq!(policy.pick(&full).node_id, "n1");
        assert_eq!(policy.pick(&full).node_id, "n2");
        assert_eq!(policy.pick(&subset).node_id, "n1");
        assert_eq!(policy.pick(&subset).node_id, "n1");
    }

    // ── least-loaded ─────────────────────────────────────────────────

    #[test]
    fn least_loaded_picks_fewest_running_jobs() {
        let mut n1 = node("n1");
        n1.running_jobs = 5;
        let mut n2 = node("n2");
        n2.running_jobs = 1;
        let n3 = node("n3"); // 0 running jobs

        let sched = scheduler_with(vec![n1, n2, n3], Box::new(LeastLoadedPolicy::new()));
        assert_eq!(sched.pick().unwrap().node_id, "n3");
    }

    // ── pick / no healthy nodes ──────────────────────────────────────

    #[test]
    fn pick_with_no_nodes_errors() {
        let sched = scheduler_with(vec![], Box::new(RoundRobinPolicy::new()));
        assert_eq!(sched.pick().unwrap_err(), SchedulerError::NoHealthyNodes);
    }

    // ── selector filtering ───────────────────────────────────────────

    #[test]
    fn pick_for_selector_filters_by_label() {
        let mut gpu_node = node("gpu-1");
        gpu_node
            .labels
            .insert("gpu".to_string(), "true".to_string());
        let cpu_node = node("cpu-1");

        let sched = scheduler_with(vec![gpu_node, cpu_node], Box::new(RoundRobinPolicy::new()));
        let mut selector = HashMap::new();
        selector.insert("gpu".to_string(), "true".to_string());

        let picked = sched.pick_for_selector(&selector).unwrap();
        assert_eq!(picked.node_id, "gpu-1");
    }

    #[test]
    fn pick_for_selector_no_match_returns_selector_error() {
        let cpu_node = node("cpu-1");
        let sched = scheduler_with(vec![cpu_node], Box::new(RoundRobinPolicy::new()));
        let mut selector = HashMap::new();
        selector.insert("gpu".to_string(), "true".to_string());

        assert_eq!(
            sched.pick_for_selector(&selector).unwrap_err(),
            SchedulerError::NoNodeMatchesSelector
        );
    }

    #[test]
    fn empty_selector_matches_every_node() {
        let sched = scheduler_with(vec![node("n1")], Box::new(RoundRobinPolicy::new()));
        assert!(sched.pick_for_selector(&HashMap::new()).is_ok());
    }

    // ── GPU filtering ────────────────────────────────────────────────

    #[test]
    fn pick_for_job_filters_by_gpu_capacity() {
        let mut gpu_node = node("gpu-1");
        gpu_node.total_gpus = 4;
        let cpu_node = node("cpu-1"); // total_gpus = 0

        let sched = scheduler_with(vec![gpu_node, cpu_node], Box::new(RoundRobinPolicy::new()));
        let picked = sched.pick_for_job(&HashMap::new(), 2).unwrap();
        assert_eq!(picked.node_id, "gpu-1");
    }

    #[test]
    fn zero_gpus_requested_disables_gpu_filter() {
        let cpu_node = node("cpu-1");
        let sched = scheduler_with(vec![cpu_node], Box::new(RoundRobinPolicy::new()));
        assert!(sched.pick_for_job(&HashMap::new(), 0).is_ok());
    }

    // ── usage-adjusted capacity ──────────────────────────────────────

    #[test]
    fn set_node_usage_is_subtracted_before_gpu_filter() {
        let mut n1 = node("n1");
        n1.total_gpus = 2;
        let sched = scheduler_with(vec![n1], Box::new(RoundRobinPolicy::new()));

        let mut usage = HashMap::new();
        usage.insert(
            "n1".to_string(),
            NodeUsage {
                gpus: 2,
                ..Default::default()
            },
        );
        sched.set_node_usage(usage);

        // n1's 2 GPUs are fully claimed, so a 1-GPU job no longer fits.
        assert_eq!(
            sched.pick_for_job(&HashMap::new(), 1).unwrap_err(),
            SchedulerError::NoNodeMatchesSelector
        );
    }
}
