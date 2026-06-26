// internal/cluster/retry.go
//
// Retry policy evaluation and backoff delay calculation.
//
// Pure functions — no side effects, no I/O. All randomness is injected
// via the jitter parameter so tests are deterministic.

package cluster

import (
	"math/rand"
	"time"

	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
)

// permanentExitCodes are POSIX exit codes that signal the command itself is
// broken (not found, not executable) rather than a transient runtime fault.
// Retrying with the same command and the same node-agnostic dispatch can
// never turn these into success, so they're excluded from retry regardless
// of remaining attempts.
var permanentExitCodes = map[int32]bool{
	126: true, // found but not executable (permission denied)
	127: true, // command not found
}

// IsPermanentFailure returns true if exitCode indicates a failure that
// retrying cannot fix — see permanentExitCodes.
func IsPermanentFailure(exitCode int32) bool {
	return permanentExitCodes[exitCode]
}

// ShouldRetry returns true if the job has a retry policy with remaining
// attempts and its failure isn't classified as permanent. Permanent
// classification only applies to jobs that actually ran and exited
// (JobStatusFailed); JobStatusTimeout never carries a meaningful exit code
// and is always treated as transient.
func ShouldRetry(job *cpb.Job) bool {
	if job.RetryPolicy == nil {
		return false
	}
	if job.Status == cpb.JobStatusFailed && IsPermanentFailure(job.ExitCode) {
		return false
	}
	return job.Attempt < job.RetryPolicy.MaxAttempts
}

// NextRetryDelay calculates the backoff delay for the next retry attempt.
// attempt is the attempt number that just failed (1-indexed).
func NextRetryDelay(policy *cpb.RetryPolicy, attempt uint32) time.Duration {
	if policy == nil {
		return 0
	}

	initialDelay := policy.InitialDelayMs
	if initialDelay == 0 {
		initialDelay = 1000 // default 1s
	}
	maxDelay := policy.MaxDelayMs
	if maxDelay == 0 {
		maxDelay = 60000 // default 60s
	}

	base := time.Duration(initialDelay) * time.Millisecond
	var delay time.Duration

	switch policy.Backoff {
	case cpb.BackoffLinear:
		delay = base * time.Duration(attempt)
	case cpb.BackoffExponential:
		delay = base * time.Duration(uint64(1)<<(attempt-1))
	default: // BackoffNone or unknown
		delay = base
	}

	cap := time.Duration(maxDelay) * time.Millisecond
	if delay > cap {
		delay = cap
	}

	if policy.Jitter && delay > 0 {
		// Add 0-25% jitter to prevent thundering herd.
		jitter := time.Duration(rand.Int63n(int64(delay) / 4))
		delay += jitter
	}

	return delay
}

// DefaultRetryPolicy returns a sensible default retry policy for workflows
// that don't specify one per-job.
func DefaultRetryPolicy() *cpb.RetryPolicy {
	return &cpb.RetryPolicy{
		MaxAttempts:    1,
		Backoff:        cpb.BackoffExponential,
		InitialDelayMs: 1000,
		MaxDelayMs:     60000,
		Jitter:         true,
	}
}
