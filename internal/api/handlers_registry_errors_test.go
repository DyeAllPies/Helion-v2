// internal/api/handlers_registry_errors_test.go
//
// Failure and refusal paths of the dataset + model registry handlers.

package api_test

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"testing"
	"time"

	badger "github.com/dgraph-io/badger/v4"

	"github.com/DyeAllPies/Helion-v2/internal/api"
	"github.com/DyeAllPies/Helion-v2/internal/registry"
)

var errRegistryBackend = errors.New("backend down")

// failingRegistryStore fails every call the handlers make. getOK lets
// the pre-delete lookup succeed; deleteErr is what the delete returns.
type failingRegistryStore struct {
	registry.Store
	getOK     bool
	deleteErr error
}

func (f failingRegistryStore) RegisterDataset(context.Context, *registry.Dataset) error {
	return errRegistryBackend
}

func (f failingRegistryStore) GetDataset(name, version string) (*registry.Dataset, error) {
	if f.getOK {
		return &registry.Dataset{Name: name, Version: version}, nil
	}
	return nil, errRegistryBackend
}

func (f failingRegistryStore) ListDatasets(context.Context, int, int) ([]*registry.Dataset, int, error) {
	return nil, 0, errRegistryBackend
}

func (f failingRegistryStore) DeleteDataset(context.Context, string, string) error {
	return f.deleteErr
}

func (f failingRegistryStore) RegisterModel(context.Context, *registry.Model) error {
	return errRegistryBackend
}

func (f failingRegistryStore) GetModel(name, version string) (*registry.Model, error) {
	if f.getOK {
		return &registry.Model{Name: name, Version: version}, nil
	}
	return nil, errRegistryBackend
}

func (f failingRegistryStore) LatestModel(string) (*registry.Model, error) {
	return nil, errRegistryBackend
}

func (f failingRegistryStore) ListModels(context.Context, int, int) ([]*registry.Model, int, error) {
	return nil, 0, errRegistryBackend
}

func (f failingRegistryStore) DeleteModel(context.Context, string, string) error {
	return f.deleteErr
}

const registryBody = `{"name":"d","version":"v1","uri":"s3://b/k"}`

func TestRegistry_StoreErrors_Return500(t *testing.T) {
	down := failingRegistryStore{}
	deleteDown := failingRegistryStore{getOK: true, deleteErr: errRegistryBackend}
	deleteGone := failingRegistryStore{getOK: true, deleteErr: registry.ErrNotFound}

	cases := []struct {
		name         string
		store        registry.Store
		method, path string
		body         string
		want         int
	}{
		{"register dataset", down, "POST", "/api/datasets", registryBody, 500},
		{"get dataset", down, "GET", "/api/datasets/d/v1", "", 500},
		{"list datasets", down, "GET", "/api/datasets", "", 500},
		{"delete dataset lookup", down, "DELETE", "/api/datasets/d/v1", "", 500},
		{"delete dataset", deleteDown, "DELETE", "/api/datasets/d/v1", "", 500},
		{"delete dataset raced", deleteGone, "DELETE", "/api/datasets/d/v1", "", 404},
		{"register model", down, "POST", "/api/models", registryBody, 500},
		{"get model", down, "GET", "/api/models/d/v1", "", 500},
		{"latest model", down, "GET", "/api/models/d/latest", "", 500},
		{"list models", down, "GET", "/api/models", "", 500},
		{"delete model lookup", down, "DELETE", "/api/models/d/v1", "", 500},
		{"delete model", deleteDown, "DELETE", "/api/models/d/v1", "", 500},
		{"delete model raced", deleteGone, "DELETE", "/api/models/d/v1", "", 404},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			srv := newServer(newMockJobStore(), nil, nil)
			srv.SetRegistryStore(c.store)
			rr := do(srv, c.method, c.path, c.body)
			if rr.Code != c.want {
				t.Errorf("%s %s = %d, want %d: %s", c.method, c.path, rr.Code, c.want, rr.Body.String())
			}
		})
	}
}

func TestRegistry_Refusals(t *testing.T) {
	t.Run("rate limit", func(t *testing.T) {
		endpoints := []struct{ method, path string }{
			{"POST", "/api/datasets"},
			{"GET", "/api/datasets"},
			{"GET", "/api/datasets/d/v1"},
			{"DELETE", "/api/datasets/d/v1"},
			{"POST", "/api/models"},
			{"GET", "/api/models"},
			{"GET", "/api/models/d/v1"},
			{"GET", "/api/models/d/latest"},
			{"DELETE", "/api/models/d/v1"},
		}
		srv := newRegistryServer(t)
		spent := false
		for i := 0; i < 100 && !spent; i++ {
			spent = do(srv, "GET", "/api/datasets", "").Code == http.StatusTooManyRequests
		}
		if !spent {
			t.Fatal("rate limit never answered 429")
		}
		// The bucket refills at a few requests a second, so allow the
		// odd request through but require each endpoint to refuse.
		for _, e := range endpoints {
			refused := false
			for i := 0; i < 10 && !refused; i++ {
				refused = do(srv, e.method, e.path, "").Code == http.StatusTooManyRequests
			}
			if !refused {
				t.Errorf("%s %s never answered 429", e.method, e.path)
			}
		}
	})

	t.Run("bad input", func(t *testing.T) {
		cases := []struct{ path, body string }{
			{"/api/datasets", "{"},
			{"/api/models", "{"},
			{"/api/datasets?dry_run=maybe", registryBody},
			{"/api/models?dry_run=maybe", registryBody},
		}
		for _, c := range cases {
			rr := do(newRegistryServer(t), "POST", c.path, c.body)
			if rr.Code != http.StatusBadRequest {
				t.Errorf("POST %s %q = %d, want 400", c.path, c.body, rr.Code)
			}
		}
	})

	t.Run("page past the end", func(t *testing.T) {
		srv := newRegistryServer(t)
		for _, path := range []string{"/api/datasets", "/api/models"} {
			if rr := do(srv, "POST", path, registryBody); rr.Code != http.StatusCreated {
				t.Fatalf("seed %s: %d", path, rr.Code)
			}
			rr := do(srv, "GET", path+"?page=5&size=10", "")
			var got struct {
				Datasets []api.DatasetResponse `json:"datasets"`
				Models   []api.ModelResponse   `json:"models"`
				Total    int                   `json:"total"`
			}
			if err := json.NewDecoder(rr.Body).Decode(&got); err != nil {
				t.Fatalf("decode %s: %v", path, err)
			}
			if rr.Code != http.StatusOK || got.Total != 1 || len(got.Datasets)+len(got.Models) != 0 {
				t.Errorf("%s page 5: code=%d %+v", path, rr.Code, got)
			}
		}
	})

	t.Run("not the owner", func(t *testing.T) {
		srv, tm := newAuthServer(t)
		db, err := badger.Open(badger.DefaultOptions(t.TempDir()).WithLogger(nil))
		if err != nil {
			t.Fatalf("badger open: %v", err)
		}
		t.Cleanup(func() { _ = db.Close() })
		srv.SetRegistryStore(registry.NewBadgerStore(db))
		token := func(subject string) string {
			tok, err := tm.GenerateToken(context.Background(), subject, "user", time.Hour)
			if err != nil {
				t.Fatalf("GenerateToken %s: %v", subject, err)
			}
			return tok
		}
		alice, bob := token("alice"), token("bob")

		for _, path := range []string{"/api/datasets", "/api/models"} {
			if rr := doWithToken(srv, "POST", path, registryBody, alice); rr.Code != http.StatusCreated {
				t.Fatalf("seed %s: %d %s", path, rr.Code, rr.Body.String())
			}
		}
		denied := []struct{ method, path string }{
			{"GET", "/api/datasets/d/v1"},
			{"DELETE", "/api/datasets/d/v1"},
			{"GET", "/api/models/d/v1"},
			{"GET", "/api/models/d/latest"},
			{"DELETE", "/api/models/d/v1"},
		}
		for _, c := range denied {
			if rr := doWithToken(srv, c.method, c.path, "", bob); rr.Code != http.StatusForbidden {
				t.Errorf("bob %s %s = %d, want 403", c.method, c.path, rr.Code)
			}
		}
		for _, path := range []string{"/api/datasets", "/api/models"} {
			rr := doWithToken(srv, "GET", path, "", bob)
			var got struct {
				Total int `json:"total"`
			}
			got.Total = -1
			if err := json.NewDecoder(rr.Body).Decode(&got); err != nil {
				t.Fatalf("decode %s: %v", path, err)
			}
			if rr.Code != http.StatusOK || got.Total != 0 {
				t.Errorf("bob list %s: code=%d total=%d, want 200 and 0", path, rr.Code, got.Total)
			}
			if rr := doWithToken(srv, "GET", path+"/d/v1", "", alice); rr.Code != http.StatusOK {
				t.Errorf("alice lost %s/d/v1: %d", path, rr.Code)
			}
		}
	})
}
