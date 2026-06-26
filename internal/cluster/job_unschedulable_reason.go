// internal/cluster/job_unschedulable_reason.go
//
// Deferred/25 — persist the dispatch loop's job.unschedulable reason
// onto the Job record itself, so a snapshot read (the workflow
// lineage view) can show why a still-pending job hasn't dispatched
// without needing to watch the event bus live. Mirrors
// UpdateResolvedInputs' lock/persist/rollback shape.

package cluster

import (
	"context"
	"fmt"
)

// SetUnschedulableReason persists reason onto jobID's UnschedulableReason
// field. Passing "" clears it — used by dispatchPending when a
// previously-stuck job successfully picks a node.
//
// Best-effort by design: the caller (DispatchLoop) already debounces
// these writes via unschedulableLastEmit, and a failure here only
// costs the lineage view's diagnostic display, not dispatch
// correctness — callers log but don't abort on error.
func (s *JobStore) SetUnschedulableReason(ctx context.Context, jobID, reason string) error {
	s.mu.Lock()
	j, ok := s.jobs[jobID]
	if !ok {
		s.mu.Unlock()
		return ErrJobNotFound
	}
	if j.UnschedulableReason == reason {
		s.mu.Unlock()
		return nil
	}
	previous := j.UnschedulableReason
	j.UnschedulableReason = reason

	if err := s.persister.SaveJob(ctx, j); err != nil {
		j.UnschedulableReason = previous
		s.mu.Unlock()
		return fmt.Errorf("JobStore.SetUnschedulableReason persist: %w", err)
	}
	s.mu.Unlock()
	return nil
}
