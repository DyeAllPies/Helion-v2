package runtime

import (
	"context"
	"strings"
	"testing"
)

// runWithLimits sets HELION_RUNTIME_LIMITS before the runtime is built, since
// the value is read once at construction, then runs one echo job.
func runWithLimits(t *testing.T, env string, limits ResourceLimits) RunResult {
	t.Helper()
	t.Setenv("HELION_RUNTIME_LIMITS", env)
	rt := NewGoRuntime()
	defer rt.Close()

	cmd, args := echoArgs("ran")
	res, err := rt.Run(context.Background(), RunRequest{
		JobID:          "limits-job",
		Command:        cmd,
		Args:           args,
		TimeoutSeconds: 5,
		Limits:         limits,
	})
	if err != nil {
		t.Fatalf("Run: %v", err)
	}
	return res
}

func assertRan(t *testing.T, res RunResult) {
	t.Helper()
	if res.ExitCode != 0 {
		t.Errorf("ExitCode = %d, want 0 (error %q)", res.ExitCode, res.Error)
	}
	if !strings.Contains(string(res.Stdout), "ran") {
		t.Errorf("Stdout = %q, want it to contain %q", res.Stdout, "ran")
	}
}

// TestGoRuntime_Limits_RefusedByDefault verifies a job that asks for a limit is
// not started unless the operator set best-effort.
func TestGoRuntime_Limits_RefusedByDefault(t *testing.T) {
	memory := ResourceLimits{MemoryBytes: 64 << 20}
	cases := []struct {
		name   string
		env    string
		limits ResourceLimits
	}{
		{"memory", "", memory},
		{"cpu", "", ResourceLimits{CPUQuotaUS: 50000}},
		{"required", "required", memory},
		{"unknown", "besteffort", memory},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			res := runWithLimits(t, tc.env, tc.limits)
			if res.ExitCode != -1 {
				t.Errorf("ExitCode = %d, want -1", res.ExitCode)
			}
			if !strings.Contains(res.Error, "HELION_RUNTIME_LIMITS=best-effort") {
				t.Errorf("Error = %q, want it to name HELION_RUNTIME_LIMITS=best-effort", res.Error)
			}
			if len(res.Stdout) != 0 {
				t.Errorf("Stdout = %q, want empty: the job must not start", res.Stdout)
			}
		})
	}
}

// TestGoRuntime_Limits_BestEffortRuns verifies best-effort runs a job that asks
// for limits, ignoring ASCII case and surrounding whitespace in the value.
func TestGoRuntime_Limits_BestEffortRuns(t *testing.T) {
	cases := []struct {
		name string
		env  string
	}{
		{"exact", "best-effort"},
		{"mixedcase", " Best-Effort\n"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			assertRan(t, runWithLimits(t, tc.env, ResourceLimits{MemoryBytes: 64 << 20, CPUQuotaUS: 50000}))
		})
	}
}

// TestGoRuntime_Limits_NoneAskedRuns verifies a job asking for no limits runs
// under the default; a period alone asks for none.
func TestGoRuntime_Limits_NoneAskedRuns(t *testing.T) {
	cases := []struct {
		name   string
		limits ResourceLimits
	}{
		{"zero", ResourceLimits{}},
		{"periodonly", ResourceLimits{CPUPeriodUS: 100000}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			assertRan(t, runWithLimits(t, "", tc.limits))
		})
	}
}
