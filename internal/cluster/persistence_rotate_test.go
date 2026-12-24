// internal/cluster/persistence_rotate_test.go
//
// Feature 30 — KEK rotation sweep (RewrapAll).

package cluster_test

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"testing"

	badger "github.com/dgraph-io/badger/v4"

	cpb "github.com/DyeAllPies/Helion-v2/internal/proto/coordinatorpb"
	"github.com/DyeAllPies/Helion-v2/internal/secretstore"
)

// saveSecretRecords persists one job and one workflow, each carrying
// one secret env value, under the ring's current active KEK.
func saveSecretRecords(t *testing.T, save func(context.Context, *cpb.Job) error,
	saveWF func(context.Context, *cpb.Workflow) error) {
	t.Helper()
	ctx := context.Background()
	if err := save(ctx, &cpb.Job{
		ID:             "j-rw",
		Command:        "echo",
		Env:            map[string]string{"HF_TOKEN": "job-secret", "PUBLIC": "ok"},
		SecretKeys:     []string{"HF_TOKEN"},
		OwnerPrincipal: "user:alice",
	}); err != nil {
		t.Fatalf("SaveJob: %v", err)
	}
	if err := saveWF(ctx, &cpb.Workflow{
		ID:             "wf-rw",
		OwnerPrincipal: "user:alice",
		Jobs: []cpb.WorkflowJob{
			{
				Name:       "train",
				Command:    "python",
				Env:        map[string]string{"HF_TOKEN": "wf-secret"},
				SecretKeys: []string{"HF_TOKEN"},
			},
			{Name: "report", Command: "cat"},
		},
	}); err != nil {
		t.Fatalf("SaveWorkflow: %v", err)
	}
}

func activateKEK2(t *testing.T, ring *secretstore.KeyRing) {
	t.Helper()
	key := make([]byte, secretstore.KEKSize)
	if _, err := io.ReadFull(rand.Reader, key); err != nil {
		t.Fatalf("rand: %v", err)
	}
	if err := ring.AddKEK(2, key); err != nil {
		t.Fatalf("AddKEK: %v", err)
	}
	if err := ring.SetActive(2); err != nil {
		t.Fatalf("SetActive: %v", err)
	}
}

func setRaw(t *testing.T, db *badger.DB, key, value string) {
	t.Helper()
	if err := db.Update(func(txn *badger.Txn) error {
		return txn.Set([]byte(key), []byte(value))
	}); err != nil {
		t.Fatalf("raw set %s: %v", key, err)
	}
}

func TestRewrapAll_JobsAndWorkflows(t *testing.T) {
	p, db, ring := newEncryptedPersister(t)
	ctx := context.Background()
	saveSecretRecords(t, p.SaveJob, p.SaveWorkflow)
	activateKEK2(t, ring)

	rewrapped, scanned, err := p.RewrapAll(ctx)
	if err != nil || rewrapped != 2 || scanned != 2 {
		t.Fatalf("RewrapAll = (%d, %d, %v), want (2, 2, nil)", rewrapped, scanned, err)
	}

	var j cpb.Job
	if err := json.Unmarshal(rawRecord(t, db, "jobs/j-rw"), &j); err != nil {
		t.Fatalf("decode job: %v", err)
	}
	if got := j.EncryptedEnv["HF_TOKEN"].KEKVersion; got != 2 {
		t.Errorf("job KEKVersion = %d, want 2", got)
	}
	var w cpb.Workflow
	if err := json.Unmarshal(rawRecord(t, db, "workflows/wf-rw"), &w); err != nil {
		t.Fatalf("decode workflow: %v", err)
	}
	if got := w.Jobs[0].EncryptedEnv["HF_TOKEN"].KEKVersion; got != 2 {
		t.Errorf("workflow KEKVersion = %d, want 2", got)
	}

	rewrapped, scanned, err = p.RewrapAll(ctx)
	if err != nil || rewrapped != 0 || scanned != 0 {
		t.Errorf("second RewrapAll = (%d, %d, %v), want (0, 0, nil)", rewrapped, scanned, err)
	}

	// The old KEK is no longer needed once the sweep has run.
	if err := ring.RemoveKEK(1); err != nil {
		t.Fatalf("RemoveKEK: %v", err)
	}
	jobs, err := p.LoadAllJobs(ctx)
	if err != nil || len(jobs) != 1 || jobs[0].Env["HF_TOKEN"] != "job-secret" {
		t.Fatalf("LoadAllJobs after sweep: %v, %+v", err, jobs)
	}
	wfs, err := p.LoadAllWorkflows(ctx)
	if err != nil || len(wfs) != 1 || wfs[0].Jobs[0].Env["HF_TOKEN"] != "wf-secret" {
		t.Fatalf("LoadAllWorkflows after sweep: %v, %+v", err, wfs)
	}
}

func TestRewrapAll_NoKeyring_NoOp(t *testing.T) {
	p, db, _ := newEncryptedPersister(t)
	p.SetKeyRing(nil)
	// Would fail to decode if the sweep read it.
	setRaw(t, db, "jobs/bad", "not json")

	rewrapped, scanned, err := p.RewrapAll(context.Background())
	if err != nil || rewrapped != 0 || scanned != 0 {
		t.Errorf("RewrapAll = (%d, %d, %v), want (0, 0, nil)", rewrapped, scanned, err)
	}
}

func TestRewrapAll_CancelledContext(t *testing.T) {
	p, _, ring := newEncryptedPersister(t)
	saveSecretRecords(t, p.SaveJob, p.SaveWorkflow)
	activateKEK2(t, ring)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()

	if _, _, err := p.RewrapAll(ctx); !errors.Is(err, context.Canceled) {
		t.Errorf("RewrapAll: got %v, want context.Canceled", err)
	}
}

func TestRewrapAll_CorruptRecord_NamesKey(t *testing.T) {
	for _, key := range []string{"jobs/bad", "workflows/bad"} {
		t.Run(strings.ReplaceAll(key, "/", "_"), func(t *testing.T) {
			p, db, _ := newEncryptedPersister(t)
			setRaw(t, db, key, "not json")

			_, _, err := p.RewrapAll(context.Background())
			if err == nil || !strings.Contains(err.Error(), key) {
				t.Errorf("RewrapAll: got %v, want an error naming %s", err, key)
			}
		})
	}
}

// A record whose KEK has left the ring cannot be rewrapped; the sweep
// must say so instead of reporting success.
func TestRewrapAll_MissingOldKEK_Errors(t *testing.T) {
	for _, key := range []string{"jobs/j-rw", "workflows/wf-rw"} {
		t.Run(strings.ReplaceAll(key, "/", "_"), func(t *testing.T) {
			p, db, ring := newEncryptedPersister(t)
			saveSecretRecords(t, p.SaveJob, p.SaveWorkflow)
			other := "jobs/j-rw"
			if key == other {
				other = "workflows/wf-rw"
			}
			if err := db.Update(func(txn *badger.Txn) error {
				return txn.Delete([]byte(other))
			}); err != nil {
				t.Fatalf("delete %s: %v", other, err)
			}
			activateKEK2(t, ring)
			if err := ring.RemoveKEK(1); err != nil {
				t.Fatalf("RemoveKEK: %v", err)
			}

			rewrapped, _, err := p.RewrapAll(context.Background())
			if err == nil || rewrapped != 0 {
				t.Fatalf("RewrapAll = (%d, %v), want (0, error)", rewrapped, err)
			}
			if !strings.Contains(err.Error(), key) || !strings.Contains(err.Error(), "HF_TOKEN") {
				t.Errorf("error should name %s and the env key: %v", key, err)
			}
		})
	}
}
