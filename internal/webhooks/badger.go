// internal/webhooks/badger.go
//
// BadgerDB-backed Store implementation. Shares the coordinator's
// main BadgerDB instance — same call-out as internal/groups makes:
// webhook records are tiny and low-traffic compared to jobs.
//
// Key layout
// ──────────
//   webhooks/{id} → JSON(Webhook)

package webhooks

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"time"

	badger "github.com/dgraph-io/badger/v4"
)

const keyPrefixWebhook = "webhooks/"

func webhookKey(id string) []byte {
	return []byte(keyPrefixWebhook + id)
}

// BadgerStore satisfies Store against a shared *badger.DB.
type BadgerStore struct {
	db *badger.DB
}

// NewBadgerStore returns a Store backed by db.
func NewBadgerStore(db *badger.DB) *BadgerStore {
	return &BadgerStore{db: db}
}

func (s *BadgerStore) Create(_ context.Context, w Webhook) error {
	if w.CreatedAt.IsZero() {
		w.CreatedAt = time.Now().UTC()
	}
	w.UpdatedAt = w.CreatedAt
	raw, err := json.Marshal(w)
	if err != nil {
		return fmt.Errorf("Create: marshal: %w", err)
	}
	return s.db.Update(func(txn *badger.Txn) error {
		return txn.Set(webhookKey(w.ID), raw)
	})
}

func (s *BadgerStore) Get(_ context.Context, id string) (*Webhook, error) {
	var out *Webhook
	err := s.db.View(func(txn *badger.Txn) error {
		item, err := txn.Get(webhookKey(id))
		if errors.Is(err, badger.ErrKeyNotFound) {
			return ErrNotFound
		}
		if err != nil {
			return err
		}
		return item.Value(func(v []byte) error {
			var w Webhook
			if err := json.Unmarshal(v, &w); err != nil {
				return fmt.Errorf("Get: unmarshal: %w", err)
			}
			out = &w
			return nil
		})
	})
	return out, err
}

func (s *BadgerStore) List(_ context.Context) ([]Webhook, error) {
	var out []Webhook
	prefix := []byte(keyPrefixWebhook)
	err := s.db.View(func(txn *badger.Txn) error {
		opts := badger.DefaultIteratorOptions
		opts.Prefix = prefix
		it := txn.NewIterator(opts)
		defer it.Close()
		for it.Rewind(); it.Valid(); it.Next() {
			var w Webhook
			if err := it.Item().Value(func(v []byte) error {
				return json.Unmarshal(v, &w)
			}); err != nil {
				return fmt.Errorf("List: unmarshal %q: %w", it.Item().Key(), err)
			}
			out = append(out, w)
		}
		return nil
	})
	sort.Slice(out, func(i, j int) bool { return out[i].CreatedAt.After(out[j].CreatedAt) })
	return out, err
}

func (s *BadgerStore) Delete(_ context.Context, id string) error {
	return s.db.Update(func(txn *badger.Txn) error {
		if _, err := txn.Get(webhookKey(id)); errors.Is(err, badger.ErrKeyNotFound) {
			return ErrNotFound
		} else if err != nil {
			return fmt.Errorf("Delete: probe: %w", err)
		}
		return txn.Delete(webhookKey(id))
	})
}

func (s *BadgerStore) RecordDelivery(_ context.Context, id string, outcome DeliveryOutcome) error {
	return s.db.Update(func(txn *badger.Txn) error {
		item, err := txn.Get(webhookKey(id))
		if errors.Is(err, badger.ErrKeyNotFound) {
			return ErrNotFound
		}
		if err != nil {
			return fmt.Errorf("RecordDelivery: probe: %w", err)
		}
		var w Webhook
		if err := item.Value(func(v []byte) error {
			return json.Unmarshal(v, &w)
		}); err != nil {
			return fmt.Errorf("RecordDelivery: unmarshal: %w", err)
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
		raw, err := json.Marshal(w)
		if err != nil {
			return fmt.Errorf("RecordDelivery: marshal: %w", err)
		}
		return txn.Set(webhookKey(id), raw)
	})
}
