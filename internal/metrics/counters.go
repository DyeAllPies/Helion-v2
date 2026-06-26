// internal/metrics/counters.go
//
// Standalone Prometheus counters for feature-28 analytics events
// (issue #30's "alternative path" — expose the high-signal counters
// directly so Alertmanager can page on them without a bespoke
// in-dashboard alerting system).
//
// Unlike Collector, these are push-based: callers increment them at
// the point an event occurs (auth failure, submission rejection)
// rather than computing a value on each scrape. They're package-level
// so callers in internal/api don't need a reference to the Collector
// or registry — RegisterEventCounters wires them into a *prometheus.Registry.

package metrics

import "github.com/prometheus/client_golang/prometheus"

var (
	// AuthFailTotal counts auth.fail events by reason (missing_token,
	// invalid_signature, expired, etc. — see events.AuthFailReason*).
	AuthFailTotal = prometheus.NewCounterVec(prometheus.CounterOpts{
		Name: "helion_auth_fail_total",
		Help: "Total number of failed authentication attempts by reason.",
	}, []string{"reason"})

	// SubmissionRejectedTotal counts rejected job/workflow submissions
	// by resource kind ("job", "workflow").
	SubmissionRejectedTotal = prometheus.NewCounterVec(prometheus.CounterOpts{
		Name: "helion_submission_rejected_total",
		Help: "Total number of rejected job/workflow submissions by kind.",
	}, []string{"kind"})
)

// IncAuthFail increments helion_auth_fail_total for the given reason.
func IncAuthFail(reason string) {
	AuthFailTotal.WithLabelValues(reason).Inc()
}

// IncSubmissionRejected increments helion_submission_rejected_total for the given kind.
func IncSubmissionRejected(kind string) {
	SubmissionRejectedTotal.WithLabelValues(kind).Inc()
}

// RegisterEventCounters registers the push-based event counters on reg.
// Called once alongside NewRegistry so /metrics exposes them.
func RegisterEventCounters(reg *prometheus.Registry) {
	reg.MustRegister(AuthFailTotal, SubmissionRejectedTotal)
}
