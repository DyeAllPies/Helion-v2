// internal/cluster/job_update_priority.go
//
// JobStore.UpdatePriority lets a caller change a job's scheduling priority
// after submission, as long as the job hasn't been dispatched yet.

package cluster

import (
	"context"
	"fmt"

	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// ErrJobNotMutable is returned when a priority change is requested on a job
// that has already left the pending/scheduled states — once dispatch has
// claimed a node, changing priority can no longer affect placement.
var ErrJobNotMutable = fmt.Errorf("job: priority can only be changed while pending or scheduled")

// UpdatePriority sets the persisted priority of jobID to priority. Only
// permitted while the job is Pending or Scheduled — anything past that
// point has already been (or is being) placed on a node, so a priority
// change can no longer influence scheduling.
//
// Failure modes:
//   - ErrJobNotFound if jobID is unknown
//   - ErrJobNotMutable if the job is no longer pending/scheduled
//   - Any persister.SaveJob error is wrapped and returned; the in-memory
//     state is rolled back so the store and persister never disagree.
func (s *JobStore) UpdatePriority(ctx context.Context, jobID string, priority uint32) error {
	s.mu.Lock()
	j, ok := s.jobs[jobID]
	if !ok {
		s.mu.Unlock()
		return ErrJobNotFound
	}
	if j.Status != cpb.JobStatusPending && j.Status != cpb.JobStatusScheduled {
		s.mu.Unlock()
		return ErrJobNotMutable
	}

	previous := j.Priority
	j.Priority = priority

	if err := s.persister.SaveJob(ctx, j); err != nil {
		j.Priority = previous
		s.mu.Unlock()
		return fmt.Errorf("JobStore.UpdatePriority persist: %w", err)
	}
	s.mu.Unlock()
	return nil
}
