// internal/api/handlers_ws_events_test.go
//
// Real-WebSocket tests for the /ws/events handler.

package api_test

import (
	"net/http/httptest"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/events"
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
