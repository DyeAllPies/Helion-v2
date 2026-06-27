// internal/api/ratelimit_tiered_test.go
//
// Issue #56 — tiered HTTP rate limiting. These tests live in the
// package-internal api_test... no, package api (see internal_branch_test.go)
// because globalRateAllow / webauthnLoginAllow / clientIP are unexported.
// They exercise the underlying *rate.Limiter bookkeeping directly rather
// than going through the HTTP middleware, since the middleware itself is a
// no-op under `go test` (testing.Testing() == true) by design — see
// globalRateLimitMiddleware's comment in middleware.go.

package api

import (
	"net/http"
	"testing"
)

func TestClientIP_StripsPort(t *testing.T) {
	r := &http.Request{RemoteAddr: "203.0.113.5:54321"}
	if got := clientIP(r); got != "203.0.113.5" {
		t.Errorf("clientIP() = %q, want 203.0.113.5", got)
	}
}

func TestClientIP_FallsBackOnUnparseable(t *testing.T) {
	r := &http.Request{RemoteAddr: "not-a-host-port"}
	if got := clientIP(r); got != "not-a-host-port" {
		t.Errorf("clientIP() = %q, want raw fallback", got)
	}
}

func TestGlobalRateAllow_BurstThenLimited(t *testing.T) {
	s := NewServer(nil, nil, nil, nil, nil, nil, nil, nil)
	ip := "198.51.100.1"

	for i := 0; i < globalBurst; i++ {
		if !s.globalRateAllow(ip) {
			t.Fatalf("request %d within burst should be allowed", i)
		}
	}
	if s.globalRateAllow(ip) {
		t.Error("request past burst should be denied")
	}
}

func TestGlobalRateAllow_PerIPIsolation(t *testing.T) {
	s := NewServer(nil, nil, nil, nil, nil, nil, nil, nil)

	for i := 0; i < globalBurst; i++ {
		s.globalRateAllow("198.51.100.1")
	}
	if !s.globalRateAllow("198.51.100.2") {
		t.Error("a different client IP must get its own bucket")
	}
}

func TestWebauthnLoginAllow_BurstThenLimited(t *testing.T) {
	s := NewServer(nil, nil, nil, nil, nil, nil, nil, nil)
	ip := "198.51.100.9"

	for i := 0; i < webauthnLoginBurst; i++ {
		if !s.webauthnLoginAllow(ip) {
			t.Fatalf("attempt %d within burst should be allowed", i)
		}
	}
	if s.webauthnLoginAllow(ip) {
		t.Error("attempt past burst should be denied")
	}
}

func TestWebauthnLoginAllow_StricterThanGlobal(t *testing.T) {
	if webauthnLoginBurst >= globalBurst {
		t.Errorf("webauthn login burst (%d) should be tighter than the global burst (%d)",
			webauthnLoginBurst, globalBurst)
	}
	if webauthnLoginRate >= globalRate {
		t.Errorf("webauthn login rate (%v) should be tighter than the global rate (%v)",
			webauthnLoginRate, globalRate)
	}
}
