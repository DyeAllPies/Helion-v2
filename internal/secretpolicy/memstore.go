// internal/secretpolicy/memstore.go
//
// In-memory Store implementation. Used by unit tests and by
// dev-mode servers that haven't wired a BadgerStore. Behaviour
// matches BadgerStore's contract 1:1.

package secretpolicy

import (
	"context"
	"sort"
	"sync"
	"time"
)

// MemStore is an in-memory Store. Safe for concurrent use.
type MemStore struct {
	mu    sync.RWMutex
	rules map[string]Rule
}

// NewMemStore returns an empty MemStore.
func NewMemStore() *MemStore {
	return &MemStore{rules: make(map[string]Rule)}
}

func (s *MemStore) Create(_ context.Context, r Rule) (Rule, error) {
	if err := validateRule(r); err != nil {
		return Rule{}, err
	}
	id, err := newRuleID()
	if err != nil {
		return Rule{}, err
	}
	r.ID = id
	if r.CreatedAt.IsZero() {
		r.CreatedAt = time.Now().UTC()
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.rules[r.ID] = r
	return r, nil
}

func (s *MemStore) Get(_ context.Context, id string) (*Rule, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	r, ok := s.rules[id]
	if !ok {
		return nil, ErrRuleNotFound
	}
	return &r, nil
}

func (s *MemStore) List(_ context.Context) ([]Rule, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]Rule, 0, len(s.rules))
	for _, r := range s.rules {
		out = append(out, r)
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].CreatedAt.After(out[j].CreatedAt)
	})
	return out, nil
}

func (s *MemStore) Delete(_ context.Context, id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.rules[id]; !ok {
		return ErrRuleNotFound
	}
	delete(s.rules, id)
	return nil
}

func (s *MemStore) RulesFor(_ context.Context, action Action, key string) ([]Rule, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	var out []Rule
	for _, r := range s.rules {
		if r.Action == action && MatchKey(r.KeyPattern, key) {
			out = append(out, r)
		}
	}
	sort.Slice(out, func(i, j int) bool {
		return len(out[i].KeyPattern) > len(out[j].KeyPattern)
	})
	return out, nil
}
