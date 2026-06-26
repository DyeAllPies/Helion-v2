// internal/cluster/workflow_retry.go
//
// WorkflowStore.RetryFromStep — re-run a failed workflow starting at a
// given step, skipping jobs that already completed successfully.

package cluster

import (
	"context"
	"fmt"
	"log/slog"
	"time"

	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// RetryFromStep re-runs a failed workflow starting at the named step.
//
// The named step and everything transitively downstream of it (per the DAG)
// are reset to pending and re-dispatched; everything else keeps its prior
// terminal state untouched, so a downstream job's `from:` artifact
// references against an upstream job outside the rerun set still resolve
// against that job's earlier successful output.
//
// Only workflows in the failed state are eligible — there is nothing
// meaningful to "retry from a step" for a workflow that is still running,
// already completed, or was cancelled.
func (s *WorkflowStore) RetryFromStep(ctx context.Context, workflowID, fromStep string, jobs *JobStore) error {
	s.mu.Lock()
	w, ok := s.workflows[workflowID]
	if !ok {
		s.mu.Unlock()
		return ErrWorkflowNotFound
	}
	if w.Status != cpb.WorkflowStatusFailed {
		s.mu.Unlock()
		return fmt.Errorf("%w: %s is %s", ErrWorkflowNotFailed, workflowID, w.Status)
	}

	found := false
	for _, wj := range w.Jobs {
		if wj.Name == fromStep {
			found = true
			break
		}
	}
	if !found {
		s.mu.Unlock()
		return fmt.Errorf("%w: %q", ErrWorkflowStepNotFound, fromStep)
	}

	// Rerun set: the named step plus everything transitively downstream
	// of it. Everything else stays as-is.
	rerun := make(map[string]bool)
	rerun[fromStep] = true
	for _, name := range Descendants(w.Jobs, fromStep) {
		rerun[name] = true
	}

	var jobIDs []string
	for _, wj := range w.Jobs {
		if rerun[wj.Name] && wj.JobID != "" {
			jobIDs = append(jobIDs, wj.JobID)
		}
	}
	s.mu.Unlock()

	for _, jobID := range jobIDs {
		if err := jobs.ResetForRerun(ctx, jobID); err != nil {
			return fmt.Errorf("workflow %s: retry from %q: reset job %s: %w", workflowID, fromStep, jobID, err)
		}
	}

	s.mu.Lock()
	w.Status = cpb.WorkflowStatusRunning
	w.FinishedAt = time.Time{}
	w.Error = ""
	if err := s.persister.SaveWorkflow(ctx, w); err != nil {
		s.mu.Unlock()
		return fmt.Errorf("WorkflowStore.RetryFromStep persist: %w", err)
	}
	s.mu.Unlock()

	s.log.Info("workflow retried from step",
		slog.String("workflow_id", workflowID),
		slog.String("from_step", fromStep),
		slog.Int("reset_jobs", len(jobIDs)),
	)

	return nil
}
