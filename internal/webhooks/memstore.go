// internal/webhooks/memstore.go
//
// In-memory Store used by tests (and any embedder that doesn't want
// a BadgerDB dependency). Not safe to use across process restarts.

package webhooks

import (
	"context"
	"sort"
	"sync"
	"time"
)

// MemStore is an in-memory Store implementation.
type MemStore struct {
	mu   sync.Mutex
	data map[string]Webhook
}

// NewMemStore returns an empty in-memory Store.
func NewMemStore() *MemStore {
	return &MemStore{data: make(map[string]Webhook)}
}

func (s *MemStore) Create(_ context.Context, w Webhook) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if w.CreatedAt.IsZero() {
		w.CreatedAt = time.Now().UTC()
	}
	w.UpdatedAt = w.CreatedAt
	s.data[w.ID] = w
	return nil
}

func (s *MemStore) Get(_ context.Context, id string) (*Webhook, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	w, ok := s.data[id]
	if !ok {
		return nil, ErrNotFound
	}
	out := w
	return &out, nil
}

func (s *MemStore) List(_ context.Context) ([]Webhook, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]Webhook, 0, len(s.data))
	for _, w := range s.data {
		out = append(out, w)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].CreatedAt.After(out[j].CreatedAt) })
	return out, nil
}

func (s *MemStore) Delete(_ context.Context, id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.data[id]; !ok {
		return ErrNotFound
	}
	delete(s.data, id)
	return nil
}

func (s *MemStore) RecordDelivery(_ context.Context, id string, outcome DeliveryOutcome) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	w, ok := s.data[id]
	if !ok {
		return ErrNotFound
	}
	w.LastDeliveryAt = outcome.At
	if outcome.Success {
		w.ConsecutiveFailures = 0
		w.LastError = ""
	} else {
		w.ConsecutiveFailures++
		if outcome.Err != nil {
			w.LastError = outcome.Err.Error()
		}
		if w.ConsecutiveFailures >= maxConsecutiveFailures {
			w.Enabled = false
		}
	}
	w.UpdatedAt = outcome.At
	s.data[id] = w
	return nil
}
