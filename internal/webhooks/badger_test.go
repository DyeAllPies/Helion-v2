package webhooks_test

import (
	"context"
	"errors"
	"reflect"
	"testing"
	"time"

	badger "github.com/dgraph-io/badger/v4"

	"github.com/DyeAllPies/Helion-v2/internal/webhooks"
)

func newBadgerStore(t *testing.T) *webhooks.BadgerStore {
	t.Helper()
	db, err := badger.Open(badger.DefaultOptions(t.TempDir()).WithLogger(nil))
	if err != nil {
		t.Fatalf("badger open: %v", err)
	}
	t.Cleanup(func() { _ = db.Close() })
	return webhooks.NewBadgerStore(db)
}

func TestBadgerStore_CreateGetListDelete(t *testing.T) {
	s := newBadgerStore(t)
	ctx := context.Background()
	base := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)

	// "a" sorts before "b" by key, so key order is oldest first here
	// and List has to reorder.
	older := webhooks.Webhook{ID: "wh-a", URL: "https://example.com/a", Topics: []string{"job.completed"}, Secret: "s1", Enabled: true, CreatedAt: base}
	newer := webhooks.Webhook{ID: "wh-b", URL: "https://example.com/b", Topics: []string{"node.*"}, Secret: "s2", Enabled: true, CreatedAt: base.Add(time.Hour)}
	for _, w := range []webhooks.Webhook{older, newer} {
		if err := s.Create(ctx, w); err != nil {
			t.Fatalf("Create %s: %v", w.ID, err)
		}
	}

	got, err := s.Get(ctx, "wh-a")
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	want := older
	want.UpdatedAt = older.CreatedAt
	if !reflect.DeepEqual(*got, want) {
		t.Errorf("Get = %+v, want %+v", *got, want)
	}

	list, err := s.List(ctx)
	if err != nil {
		t.Fatalf("List: %v", err)
	}
	if len(list) != 2 || list[0].ID != "wh-b" || list[1].ID != "wh-a" {
		t.Fatalf("List = %+v, want wh-b then wh-a", list)
	}

	if err := s.Delete(ctx, "wh-a"); err != nil {
		t.Fatalf("Delete: %v", err)
	}
	if _, err := s.Get(ctx, "wh-a"); !errors.Is(err, webhooks.ErrNotFound) {
		t.Errorf("Get after delete: got %v, want ErrNotFound", err)
	}
	if list, err = s.List(ctx); err != nil || len(list) != 1 || list[0].ID != "wh-b" {
		t.Errorf("List after delete: %+v, %v", list, err)
	}
}

func TestBadgerStore_RecordDelivery_AutoDisables(t *testing.T) {
	s := newBadgerStore(t)
	ctx := context.Background()
	if err := s.Create(ctx, webhooks.Webhook{ID: "wh", URL: "https://example.com", Topics: []string{"*"}, Secret: "x", Enabled: true}); err != nil {
		t.Fatalf("Create: %v", err)
	}
	at := time.Date(2026, 1, 2, 0, 0, 0, 0, time.UTC)
	fail := webhooks.DeliveryOutcome{Success: false, Err: errors.New("boom"), At: at}
	record := func(o webhooks.DeliveryOutcome) *webhooks.Webhook {
		t.Helper()
		if err := s.RecordDelivery(ctx, "wh", o); err != nil {
			t.Fatalf("RecordDelivery: %v", err)
		}
		w, err := s.Get(ctx, "wh")
		if err != nil {
			t.Fatalf("Get: %v", err)
		}
		return w
	}

	var w *webhooks.Webhook
	for i := 0; i < 49; i++ {
		w = record(fail)
	}
	if !w.Enabled {
		t.Fatal("should still be enabled at 49 consecutive failures")
	}

	w = record(fail)
	if w.Enabled {
		t.Error("should be auto-disabled at 50 consecutive failures")
	}
	if w.ConsecutiveFailures != 50 || w.LastError != "boom" {
		t.Errorf("failures=%d lastError=%q, want 50 and boom", w.ConsecutiveFailures, w.LastError)
	}
	if !w.LastDeliveryAt.Equal(at) || !w.UpdatedAt.Equal(at) {
		t.Errorf("timestamps: last=%v updated=%v, want %v", w.LastDeliveryAt, w.UpdatedAt, at)
	}

	w = record(webhooks.DeliveryOutcome{Success: true, At: at.Add(time.Minute)})
	if w.ConsecutiveFailures != 0 || w.LastError != "" {
		t.Errorf("after success: failures=%d lastError=%q", w.ConsecutiveFailures, w.LastError)
	}
}

func TestBadgerStore_MissingID(t *testing.T) {
	s := newBadgerStore(t)
	ctx := context.Background()

	if _, err := s.Get(ctx, "nope"); !errors.Is(err, webhooks.ErrNotFound) {
		t.Errorf("Get: got %v, want ErrNotFound", err)
	}
	if err := s.Delete(ctx, "nope"); !errors.Is(err, webhooks.ErrNotFound) {
		t.Errorf("Delete: got %v, want ErrNotFound", err)
	}
	err := s.RecordDelivery(ctx, "nope", webhooks.DeliveryOutcome{Success: true, At: time.Now()})
	if !errors.Is(err, webhooks.ErrNotFound) {
		t.Errorf("RecordDelivery: got %v, want ErrNotFound", err)
	}
}
