// internal/api/handlers_ws_events_test.go
//
// Real-WebSocket tests for the /ws/events handler.

package api_test

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/audit"
	"github.com/DyeAllPies/Helion-v2/internal/auth"
	"github.com/DyeAllPies/Helion-v2/internal/events"
	wauthn "github.com/DyeAllPies/Helion-v2/internal/webauthn"
)

// dialEvents serves srv and opens /ws/events with a read deadline.
func dialEvents(t *testing.T, srv *api.Server) *websocket.Conn {
	t.Helper()
	ts := httptest.NewServer(srv.Handler())
	t.Cleanup(ts.Close)
	conn, _, err := websocket.DefaultDialer.Dial(wsURL(ts.URL, "/ws/events"), nil)
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	_ = conn.SetReadDeadline(time.Now().Add(2 * time.Second))
	return conn
}

func writeText(t *testing.T, conn *websocket.Conn, msg string) {
	t.Helper()
	if err := conn.WriteMessage(websocket.TextMessage, []byte(msg)); err != nil {
		t.Fatalf("write: %v", err)
	}
}

func readFrame(t *testing.T, conn *websocket.Conn) map[string]any {
	t.Helper()
	var out map[string]any
	if err := conn.ReadJSON(&out); err != nil {
		t.Fatalf("read: %v", err)
	}
	return out
}

func TestWSEventStream_DeliversSubscribedEvent(t *testing.T) {
	srv := newServer(newMockJobStore(), nil, nil)
	bus := events.NewBus(10, nil)
	srv.SetEventBus(bus)
	conn := dialEvents(t, srv)

	writeText(t, conn, `{"subscribe":["job.*"]}`)
	if got := readFrame(t, conn); got["type"] != "subscribed" {
		t.Fatalf("want subscribed frame, got %v", got)
	}

	// The unmatched event goes first: it must not be the one delivered.
	bus.Publish(events.Event{ID: "ev-node", Type: "node.stale", Timestamp: time.Now()})
	bus.Publish(events.Event{ID: "ev-job", Type: "job.completed", Timestamp: time.Now(), Data: map[string]any{"job_id": "j1"}})

	got := readFrame(t, conn)
	data, _ := got["data"].(map[string]any)
	if got["id"] != "ev-job" || got["type"] != "job.completed" || data["job_id"] != "j1" {
		t.Errorf("event frame: %v", got)
	}
}

func TestWSEventStream_EmptySubscribe(t *testing.T) {
	srv := newServer(newMockJobStore(), nil, nil)
	srv.SetEventBus(events.NewBus(10, nil))
	conn := dialEvents(t, srv)

	writeText(t, conn, `{"subscribe":[]}`)
	if got := readFrame(t, conn); got["type"] != "error" {
		t.Errorf("want error frame, got %v", got)
	}
}

func TestWSEventStream_Auth(t *testing.T) {
	srv, tm := newAuthServer(t)
	srv.SetEventBus(events.NewBus(10, nil))

	cases := []struct {
		name, frame, want string
	}{
		{"bad frame", `{"type":"hello"}`, "auth_error"},
		{"bad token", `{"type":"auth","token":"not-a-jwt"}`, "auth_error"},
		{"valid token", `{"type":"auth","token":"` + adminToken(t, tm) + `"}`, "auth_ok"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			conn := dialEvents(t, srv)
			writeText(t, conn, c.frame)
			if got := readFrame(t, conn); got["type"] != c.want {
				t.Errorf("want %s, got %v", c.want, got)
			}
		})
	}
}

func authFrame(token string) string {
	return `{"type":"auth","token":"` + token + `"}`
}

func TestWSEventStream_RefusesNonAdmin(t *testing.T) {
	ctx := context.Background()
	tm, err := auth.NewTokenManager(ctx, newTokenStore(), nil)
	if err != nil {
		t.Fatalf("NewTokenManager: %v", err)
	}

	for _, role := range []string{"user", "job", "node"} {
		t.Run(role, func(t *testing.T) {
			store := newAuditStore()
			srv := api.NewServer(newMockJobStore(), nil, nil, audit.NewLogger(store, 0), tm, nil, nil, nil)
			bus := events.NewBus(10, nil)
			srv.SetEventBus(bus)
			tok, err := tm.GenerateToken(ctx, "caller-"+role, role, time.Minute)
			if err != nil {
				t.Fatalf("GenerateToken: %v", err)
			}
			conn := dialEvents(t, srv)
			// Reply to nothing: a write before the close is read can make the
			// server's close reset the connection and lose its frames.
			conn.SetCloseHandler(func(int, string) error { return nil })

			writeText(t, conn, authFrame(tok))
			if got := readFrame(t, conn); got["type"] != "auth_error" || got["message"] != "forbidden" || got["code"] != "admin_required" {
				t.Fatalf("want auth_error forbidden, got %v", got)
			}
			_, _, err = conn.ReadMessage()
			var closeErr *websocket.CloseError
			if !errors.As(err, &closeErr) || closeErr.Code != 4003 {
				t.Fatalf("want close 4003, got %v", err)
			}

			_ = conn.WriteMessage(websocket.TextMessage, []byte(`{"subscribe":["*"]}`))
			bus.Publish(events.Event{ID: "ev-1", Type: "job.completed", Timestamp: time.Now()})
			if _, msg, err := conn.ReadMessage(); err == nil {
				t.Errorf("read after refusal: %s", msg)
			}
			if n := bus.SubscriberCount(); n != 0 {
				t.Errorf("subscribers: %d", n)
			}
			if !hasAuditEvent(t, store, audit.EventAuthzDeny) {
				t.Error("no authz_deny row")
			}
		})
	}

	t.Run("admin", func(t *testing.T) {
		srv := api.NewServer(newMockJobStore(), nil, nil, nil, tm, nil, nil, nil)
		bus := events.NewBus(10, nil)
		srv.SetEventBus(bus)
		conn := dialEvents(t, srv)

		writeText(t, conn, authFrame(adminToken(t, tm)))
		if got := readFrame(t, conn); got["type"] != "auth_ok" {
			t.Fatalf("want auth_ok, got %v", got)
		}
		writeText(t, conn, `{"subscribe":["*"]}`)
		if got := readFrame(t, conn); got["type"] != "subscribed" {
			t.Fatalf("want subscribed, got %v", got)
		}
		bus.Publish(events.Event{ID: "ev-1", Type: "job.completed", Timestamp: time.Now()})
		if got := readFrame(t, conn); got["id"] != "ev-1" {
			t.Errorf("event frame: %v", got)
		}
	})
}

func TestWSEventStream_WebAuthnTierOn(t *testing.T) {
	srv, tm := newAuthServer(t)
	srv.SetWebAuthnTier(wauthn.TierOn)
	srv.SetEventBus(events.NewBus(10, nil))
	conn := dialEvents(t, srv)

	writeText(t, conn, authFrame(adminToken(t, tm)))
	if got := readFrame(t, conn); got["type"] != "auth_error" || got["message"] != "WebAuthn-backed JWT required" {
		t.Errorf("want auth_error, got %v", got)
	}
}

func TestWSEventStream_ClientCertAdmin(t *testing.T) {
	srv, tm, _, _ := newOpCertServer(t)
	srv.SetClientCertTier(api.ClientCertOn)
	srv.SetEventBus(events.NewBus(10, nil))
	ts := httptest.NewServer(srv.Handler())
	t.Cleanup(ts.Close)

	header := http.Header{}
	for k, v := range proxyCertHeaders {
		header.Set(k, v)
	}
	conn, _, err := websocket.DefaultDialer.Dial(wsURL(ts.URL, "/ws/events"), header)
	if err != nil {
		t.Fatalf("Dial: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })
	_ = conn.SetReadDeadline(time.Now().Add(2 * time.Second))

	writeText(t, conn, authFrame(adminToken(t, tm)))
	if got := readFrame(t, conn); got["type"] != "auth_ok" {
		t.Errorf("want auth_ok, got %v", got)
	}
}
