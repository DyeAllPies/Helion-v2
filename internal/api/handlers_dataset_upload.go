// internal/api/handlers_dataset_upload.go
//
// Issue #44 — signed-URL endpoint for dataset upload (part 1 of the #24
// browser-upload-modal breakdown). Gives a caller a one-shot URL to PUT
// dataset bytes to, without routing the bytes through this handler when
// the backend supports out-of-band signing.
//
//   POST /api/datasets/upload-url
//
// For the s3 backend, this is a real S3 presigned PUT URL (artifacts.S3Store
// implements artifacts.Presigner) — the caller PUTs straight to the bucket
// and the coordinator never sees the bytes.
//
// For the file backend there is no out-of-band signing mechanism, so the
// response instead carries a coordinator-proxied URL
// (PUT /api/datasets/upload-proxy?token=...). The token is single-use,
// short-lived, and stored in the same BadgerDB-backed TokenStore the
// coordinator already uses for JWT JTIs (under a distinct key prefix so
// the two namespaces cannot collide).
//
// Registering the uploaded bytes as a dataset (POST /api/datasets) is a
// separate, existing call the client makes once the PUT succeeds — this
// endpoint only hands out the primitive for getting bytes into the
// artifact store.
//
// No multipart support — single-shot PUT only (small files). See #45 for
// the multipart follow-up.

package api

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"net/http"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/artifacts"
	"github.com/DyeAllPies/Helion-v2/internal/registry"
)

// uploadURLTTL bounds how long a minted upload URL/token remains valid.
// Short enough to limit exposure if leaked (e.g. via a referrer header
// or proxy log), long enough for a normal browser upload to complete.
const uploadURLTTL = 15 * time.Minute

// uploadTokenPrefix namespaces local-proxy upload tokens within the
// shared TokenStore so they cannot collide with auth.JTIPrefix keys.
const uploadTokenPrefix = "upload:dataset:"

// DatasetUploadURLRequest names the dataset version the caller intends
// to upload bytes for. Name/version are validated with the same rules
// POST /api/datasets uses, since the artifact key embeds them directly.
type DatasetUploadURLRequest struct {
	Name    string `json:"name"`
	Version string `json:"version"`
}

// DatasetUploadURLResponse describes how to perform the upload.
type DatasetUploadURLResponse struct {
	Method    string    `json:"method"` // always "PUT"
	URL       string    `json:"url"`
	ExpiresAt time.Time `json:"expires_at"`
}

// uploadTokenRecord is the JSON payload stored under uploadTokenPrefix
// for the file-backend proxy flow. It carries just enough to resolve
// the artifact key on the redeeming PUT.
type uploadTokenRecord struct {
	Subject string `json:"subject"`
	Key     string `json:"key"`
}

// artifactStoreConfigured returns 404 when no artifact store was wired
// into this Server, keeping the endpoints invisible on a deployment
// that didn't opt in (mirrors registryConfigured).
func (s *Server) artifactStoreConfigured(w http.ResponseWriter) bool {
	if s.artifactStore == nil {
		writeError(w, http.StatusNotFound, "artifact store is not configured on this coordinator")
		return false
	}
	return true
}

// datasetUploadKey is the artifact-store key a given dataset version's
// upload occupies. Single-shot only: a second upload-url call for the
// same name+version overwrites whatever the first PUT lands.
func datasetUploadKey(name, version string) string {
	return "datasets/" + name + "/" + version + "/upload"
}

func (s *Server) handleDatasetUploadURL(w http.ResponseWriter, r *http.Request) {
	if !s.artifactStoreConfigured(w) {
		return
	}
	actor, ok := s.registryPreflight(w, r)
	if !ok {
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, maxSubmitBodyBytes)
	var req DatasetUploadURLRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid request format")
		return
	}
	if err := registry.ValidateName(req.Name); err != nil {
		writeError(w, http.StatusBadRequest, "name: "+err.Error())
		return
	}
	if err := registry.ValidateVersion(req.Version); err != nil {
		writeError(w, http.StatusBadRequest, "version: "+err.Error())
		return
	}

	key := datasetUploadKey(req.Name, req.Version)
	expiresAt := time.Now().Add(uploadURLTTL)

	var resp DatasetUploadURLResponse
	if signer, ok := s.artifactStore.(artifacts.Presigner); ok {
		url, err := signer.PresignPut(r.Context(), key, uploadURLTTL)
		if err != nil {
			writeError(w, http.StatusInternalServerError, "presign failed")
			return
		}
		resp = DatasetUploadURLResponse{Method: "PUT", URL: url, ExpiresAt: expiresAt}
	} else {
		token, err := s.issueUploadToken(r.Context(), actor, key)
		if err != nil {
			writeError(w, http.StatusInternalServerError, "issue upload token failed")
			return
		}
		resp = DatasetUploadURLResponse{
			Method:    "PUT",
			URL:       "/api/datasets/upload-proxy?token=" + token,
			ExpiresAt: expiresAt,
		}
	}

	if s.audit != nil {
		if aerr := s.audit.Log(r.Context(), "datasets.upload_url_issued", actor, map[string]interface{}{
			"name":    req.Name,
			"version": req.Version,
		}); aerr != nil {
			logAuditErr(false, "datasets.upload_url_issued", aerr)
		}
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleDatasetUploadURL", resp)
}

// issueUploadToken mints a random single-use token and stores its
// record (subject + artifact key) in s.uploadTokens with a TTL matching
// uploadURLTTL. The token itself never appears in BadgerDB — only its
// hex encoding does, as the lookup key — so a BadgerDB read alone
// cannot retroactively forge a valid token.
func (s *Server) issueUploadToken(ctx context.Context, subject, key string) (string, error) {
	buf := make([]byte, 32)
	if _, err := rand.Read(buf); err != nil {
		return "", err
	}
	token := hex.EncodeToString(buf)

	rec := uploadTokenRecord{Subject: subject, Key: key}
	data, err := json.Marshal(rec)
	if err != nil {
		return "", err
	}
	if err := s.uploadTokens.Put(ctx, uploadTokenPrefix+token, data, uploadURLTTL); err != nil {
		return "", err
	}
	return token, nil
}

// handleDatasetUploadProxy redeems a single-use upload token minted by
// handleDatasetUploadURL and streams the PUT body straight into the
// artifact store at the key the token was bound to. Used only for
// backends without out-of-band presigning (the file backend); S3
// callers PUT straight to the presigned URL and never hit this handler.
//
// Token-gated rather than JWT-gated: the token already encodes "this
// caller may upload to this exact key, once, before this time," which
// is the same authorization a presigned S3 URL carries.
func (s *Server) handleDatasetUploadProxy(w http.ResponseWriter, r *http.Request) {
	if !s.artifactStoreConfigured(w) {
		return
	}
	if s.uploadTokens == nil {
		writeError(w, http.StatusNotFound, "upload proxy is not configured on this coordinator")
		return
	}

	token := r.URL.Query().Get("token")
	if token == "" {
		writeError(w, http.StatusBadRequest, "missing token")
		return
	}

	storeKey := uploadTokenPrefix + token
	data, err := s.uploadTokens.Get(r.Context(), storeKey)
	if err != nil {
		writeError(w, http.StatusUnauthorized, "invalid or expired upload token")
		return
	}
	// Single-use: redeem before doing the (potentially slow) Put so a
	// racing second PUT with the same token cannot also succeed.
	_ = s.uploadTokens.Delete(r.Context(), storeKey)

	var rec uploadTokenRecord
	if err := json.Unmarshal(data, &rec); err != nil {
		writeError(w, http.StatusInternalServerError, "corrupt upload token record")
		return
	}

	defer r.Body.Close()
	uri, err := s.artifactStore.Put(r.Context(), rec.Key, r.Body, r.ContentLength)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "upload failed")
		return
	}

	if s.audit != nil {
		if aerr := s.audit.Log(r.Context(), "datasets.upload_proxy_put", rec.Subject, map[string]interface{}{
			"key": rec.Key,
			"uri": string(uri),
		}); aerr != nil {
			logAuditErr(false, "datasets.upload_proxy_put", aerr)
		}
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleDatasetUploadProxy", map[string]string{"uri": string(uri)})
}
