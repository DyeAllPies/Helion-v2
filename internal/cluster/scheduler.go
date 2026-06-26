// internal/cluster/scheduler.go
//
// Scheduler selects a worker node for each incoming job dispatch request.
//
// Design
// ──────
// The scheduler is deliberately thin.  It has exactly one job: given a list of
// healthy nodes, pick one.  Everything else — fetching the healthy node list,
// persisting the job record, sending the dispatch RPC — is the job lifecycle's
// responsibility (job.go, Phase 2 step 4).
//
// This separation means the scheduler is fully testable with a hand-constructed
// []*cpb.Node slice.  No registry, no database, no gRPC required.
//
// v1 race fix: lastIndex
// ──────────────────────
// In v1 the round-robin index was a plain int field on the coordinator struct,
// written while only holding RLock().  That is a data race: RLock permits
// concurrent reads but not concurrent writes.
//
// Fix: the index is now an atomic.Int64 on the RoundRobinPolicy struct.
// Reads and writes are linearisable without any mutex.
//
// Policy interface
// ────────────────
// New policies (priority queue, resource-aware, etc.) implement Policy and
// are wired in at construction time.  The scheduler never switches policy
// mid-run; the coordinator's main() chooses a policy from the
// HELION_SCHEDULER environment variable.

package cluster

import (
	"sync/atomic"

	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// ── Policy interface ──────────────────────────────────────────────────────────

// NodeSource is the narrow interface the Scheduler uses to obtain the current
// list of healthy nodes.  The Registry satisfies this interface; tests inject
// a simple stub.
type NodeSource interface {
	HealthyNodes() []*cpb.Node

	// Snapshot returns every registered node regardless of health.
	// Used by the dispatcher to distinguish "selector has no match at
	// all" from "selector matches a node that is currently stale" —
	// the two failure modes show up as different reasons on the
	// feature-18 job.unschedulable event.
	Snapshot() []*cpb.Node
}

// Policy selects a single node from a non-empty slice of healthy candidates.
//
// Implementations must be safe for concurrent use: Pick may be called from
// multiple goroutines simultaneously.
//
// Pick receives only healthy nodes (Healthy == true, RunningJobs reflects the
// current load).  It must never return nil when nodes is non-empty.  It may
// return nil only when nodes is empty, which the Scheduler translates into
// ErrNoHealthyNodes.
type Policy interface {
	// Name returns a human-readable identifier used in logs and metrics.
	Name() string

	// Pick selects one node from nodes.  nodes is guaranteed non-nil; may be
	// empty (in which case the Scheduler does not call Pick at all).
	Pick(nodes []*cpb.Node) *cpb.Node
}

// ── Scheduler ────────────────────────────────────────────────────────────────

// Scheduler wraps a NodeSource and a Policy to select a dispatch target.
type Scheduler struct {
	source NodeSource
	policy Policy

	// usage holds the most recently computed map[string]NodeUsage, set by
	// SetNodeUsage. Stored in an atomic.Value so concurrent Pick calls
	// (see the Policy interface contract) never race with the dispatch
	// loop's per-tick update. nil until the first SetNodeUsage call.
	usage atomic.Value
}

// NewScheduler creates a Scheduler.
//
// source is typically *Registry.
// policy is one of RoundRobinPolicy or LeastLoadedPolicy, or a custom
// implementation for tests.
func NewScheduler(source NodeSource, policy Policy) *Scheduler {
	return &Scheduler{source: source, policy: policy}
}

// SetNodeUsage updates the per-node resource usage the Scheduler subtracts
// from reported node totals before delegating to the Policy. Intended to
// be called once per dispatch tick with the output of ComputeNodeUsage —
// recomputing on every Pick call would cost O(jobs) per job dispatched in
// the same tick.
func (s *Scheduler) SetNodeUsage(usage map[string]NodeUsage) {
	s.usage.Store(usage)
}

// nodeUsage returns the last usage map set via SetNodeUsage, or nil if
// none has been set yet (e.g. in tests that exercise Pick directly).
func (s *Scheduler) nodeUsage() map[string]NodeUsage {
	v := s.usage.Load()
	if v == nil {
		return nil
	}
	return v.(map[string]NodeUsage)
}

// Pick returns the next node to dispatch a job to.
//
// It fetches the current healthy node list from the NodeSource and delegates
// the selection to the configured Policy.
//
// Returns ErrNoHealthyNodes if the cluster has no healthy nodes at the moment
// of the call.  The caller (job lifecycle) should surface this as a retriable
// error — nodes may recover between attempts.
func (s *Scheduler) Pick() (*cpb.Node, error) {
	nodes := s.source.HealthyNodes()
	if len(nodes) == 0 {
		return nil, ErrNoHealthyNodes
	}
	chosen := s.policy.Pick(applyUsage(nodes, s.nodeUsage()))
	if chosen == nil {
		// Defensive: a correctly implemented Policy never returns nil for a
		// non-empty slice, but guard against buggy implementations.
		return nil, ErrNoHealthyNodes
	}
	return chosen, nil
}

// PickForSelector applies a node_selector filter before delegating to the
// configured Policy. Keys in selector must be present in the candidate's
// Labels map with exact-equal values (no In / NotIn / glob — k8s-lite).
// An empty or nil selector matches every healthy node, preserving the
// behaviour of Pick().
//
// Returns ErrNoHealthyNodes when there are no healthy nodes at all, and
// ErrNoNodeMatchesSelector when at least one node is healthy but none of
// them satisfy the selector. The dispatch loop distinguishes these two
// so a selector mismatch surfaces as a distinct `job.unschedulable` event
// instead of the retriable "no healthy nodes" path.
func (s *Scheduler) PickForSelector(selector map[string]string) (*cpb.Node, error) {
	return s.PickForJob(selector, 0)
}

// PickForJob applies both label-selector filtering and GPU-capacity
// filtering in one pass before delegating to the configured Policy.
// A node with TotalGpus < gpusRequested is invisible to the job, same
// semantics as a missing-label mismatch: ErrNoNodeMatchesSelector
// surfaces to the dispatch loop as an unschedulable event rather
// than as a retriable "no healthy nodes" backoff.
//
// Passing gpusRequested == 0 disables the GPU filter entirely; every
// healthy node (CPU-only or GPU-equipped) is eligible regardless of
// its TotalGpus. This preserves the existing CPU-job scheduling path
// with zero behaviour change.
func (s *Scheduler) PickForJob(selector map[string]string, gpusRequested uint32) (*cpb.Node, error) {
	nodes := s.source.HealthyNodes()
	if len(nodes) == 0 {
		return nil, ErrNoHealthyNodes
	}
	candidates := applyUsage(nodes, s.nodeUsage())
	if len(selector) > 0 {
		candidates = filterBySelector(candidates, selector)
	}
	if gpusRequested > 0 {
		candidates = filterByGPU(candidates, gpusRequested)
	}
	// Keep the cheap short-circuit: when no filters apply, call the
	// policy on the whole healthy set so the one-off "every node
	// eligible" case doesn't allocate a copy.
	if len(candidates) == 0 {
		return nil, ErrNoNodeMatchesSelector
	}
	chosen := s.policy.Pick(candidates)
	if chosen == nil {
		return nil, ErrNoNodeMatchesSelector
	}
	return chosen, nil
}

// filterByGPU returns the subset of nodes whose TotalGpus is at least
// gpusRequested. Used by PickForJob so a job needing whole-GPUs is
// never considered against a CPU-only or under-provisioned node.
// candidates have already passed through applyUsage by the time this
// runs, so TotalGpus here reflects devices free right now (heartbeat
// total minus GPUs claimed by non-terminal dispatched jobs), not just
// the node's raw advertised capacity — see issue #15.

func filterByGPU(nodes []*cpb.Node, gpusRequested uint32) []*cpb.Node {
	out := make([]*cpb.Node, 0, len(nodes))
	for _, n := range nodes {
		if n != nil && n.TotalGpus >= gpusRequested {
			out = append(out, n)
		}
	}
	return out
}

// filterBySelector returns the subset of nodes whose Labels satisfy every
// key-value pair in selector. Selector semantics are exact-match equality
// only — this is the minimal cut and matches the spec in feature-10.
// A node whose Labels map is nil / empty matches only an empty selector
// (which this function is never called with — the caller short-circuits).
func filterBySelector(nodes []*cpb.Node, selector map[string]string) []*cpb.Node {
	out := make([]*cpb.Node, 0, len(nodes))
	for _, n := range nodes {
		if nodeMatchesSelector(n, selector) {
			out = append(out, n)
		}
	}
	return out
}

// nodeMatchesSelector is true iff every selector key is present in the
// node's Labels with the same value.
func nodeMatchesSelector(n *cpb.Node, selector map[string]string) bool {
	if n == nil {
		return false
	}
	for k, v := range selector {
		if got, ok := n.Labels[k]; !ok || got != v {
			return false
		}
	}
	return true
}

// PolicyName returns the name of the active scheduling policy.
func (s *Scheduler) PolicyName() string {
	return s.policy.Name()
}
