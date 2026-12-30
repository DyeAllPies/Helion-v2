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
// This file's endpoints are single-shot PUT only (small files). For
// datasets too large for one PUT, see the multipart-init/-part/-complete/
// -abort endpoints below (issue #45), which follow the same
// presign-vs-proxy split per backend.
//
// The two routes that issue a link or session token require ActionWrite on
// a dataset the caller would own, the rule POST /api/datasets applies, so
// job and node tokens are refused before anything is minted (#288). The
// proxy and part routes are gated by the token those two issue.

package api

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"strconv"
	"time"

	"github.com/DyeAllPies/Helion-v2/internal/artifacts"
	"github.com/DyeAllPies/Helion-v2/internal/authz"
	"github.com/DyeAllPies/Helion-v2/internal/principal"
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
//
// URI is the final artifact-store URI the upload will resolve to once
// the PUT succeeds. For backends that implement artifacts.KeyURIer
// (currently S3Store) it is computed server-side and always populated;
// for the file-backend proxy flow it is empty here since the coordinator
// only learns the URI once the proxied PUT actually completes, and that
// response already carries it directly (see handleDatasetUploadProxy).
type DatasetUploadURLResponse struct {
	Method    string    `json:"method"` // always "PUT"
	URL       string    `json:"url"`
	URI       string    `json:"uri,omitempty"`
	ExpiresAt time.Time `json:"expires_at"`
}

// uploadTokenRecord is the JSON payload stored under uploadTokenPrefix
// for the file-backend proxy flow. It carries just enough to resolve
// the artifact key on the redeeming PUT.
type uploadTokenRecord struct {
	Subject string `json:"subject"`
	Key     string `json:"key"`
}

// multipartUploadTTL bounds a multipart session: longer than the
// single-shot uploadURLTTL since a multipart upload is, by definition,
// for files large enough that the whole sequence of part PUTs plus the
// completion call may take a while.
const multipartUploadTTL = 24 * time.Hour

// multipartTokenPrefix namespaces multipart session tokens within the
// shared TokenStore, distinct from uploadTokenPrefix's single-shot
// tokens and auth.JTIPrefix's JWT JTIs.
const multipartTokenPrefix = "upload:multipart:"

// multipartTokenRecord is the JSON payload stored under
// multipartTokenPrefix. Unlike uploadTokenRecord it is not deleted after
// a single redemption — handleDatasetMultipartPart reads it on every
// part PUT — only handleDatasetMultipartComplete and
// handleDatasetMultipartAbort delete it, once the upload is finished.
type multipartTokenRecord struct {
	Subject  string `json:"subject"`
	Key      string `json:"key"`
	UploadID string `json:"upload_id"`
}

// DatasetMultipartInitRequest names the dataset version and how many
// parts the caller intends to upload it in.
type DatasetMultipartInitRequest struct {
	Name    string `json:"name"`
	Version string `json:"version"`
	Parts   int    `json:"parts"`
}

// DatasetMultipartPart describes how to upload one part.
type DatasetMultipartPart struct {
	PartNumber int       `json:"part_number"`
	Method     string    `json:"method"` // always "PUT"
	URL        string    `json:"url"`
	ExpiresAt  time.Time `json:"expires_at"`
}

// DatasetMultipartInitResponse describes how to perform a multipart
// upload: a session token to use for the complete/abort calls, plus one
// entry per part (either a real S3 presigned part URL, or a
// coordinator-proxied URL for backends without out-of-band signing).
type DatasetMultipartInitResponse struct {
	Token string                 `json:"token"`
	Parts []DatasetMultipartPart `json:"parts"`
}

// DatasetMultipartCompleteRequest finishes a multipart upload.
type DatasetMultipartCompleteRequest struct {
	Token string                    `json:"token"`
	Parts []DatasetMultipartPartTag `json:"parts"`
}

// DatasetMultipartPartTag is one entry of the caller-supplied parts list
// on completion — the ETag returned by each part's PUT.
type DatasetMultipartPartTag struct {
	PartNumber int    `json:"part_number"`
	ETag       string `json:"etag"`
}

// DatasetMultipartAbortRequest cancels a multipart upload.
type DatasetMultipartAbortRequest struct {
	Token string `json:"token"`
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

	// #288: the rule dataset registration uses, so job and node tokens get no link.
	uploadRes := authz.DatasetResource(req.Name+"/"+req.Version, principal.FromContext(r.Context()).ID)
	if !s.authzCheck(w, r, authz.ActionWrite, uploadRes) {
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
		if urier, ok := s.artifactStore.(artifacts.KeyURIer); ok {
			uri, err := urier.URIForKey(key)
			if err != nil {
				writeError(w, http.StatusInternalServerError, "uri compute failed")
				return
			}
			resp.URI = string(uri)
		}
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

// handleDatasetMultipartInit starts a multipart upload (issue #45 — the
// large-dataset follow-up to #44's single-shot upload-url). The
// response carries one URL per part: a real S3 presigned part PUT when
// the configured store implements artifacts.PartPresigner, or a
// coordinator-proxied URL (handleDatasetMultipartPart) for backends
// without out-of-band signing.
func (s *Server) handleDatasetMultipartInit(w http.ResponseWriter, r *http.Request) {
	if !s.artifactStoreConfigured(w) {
		return
	}
	multiparter, ok := s.artifactStore.(artifacts.Multiparter)
	if !ok {
		writeError(w, http.StatusNotFound, "multipart upload is not supported by this coordinator's artifact backend")
		return
	}
	actor, ok := s.registryPreflight(w, r)
	if !ok {
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, maxSubmitBodyBytes)
	var req DatasetMultipartInitRequest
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
	// A single part should use POST /api/datasets/upload-url instead;
	// requiring at least 2 here keeps the two endpoints from overlapping.
	if req.Parts < 2 || req.Parts > artifacts.MaxMultipartParts {
		writeError(w, http.StatusBadRequest, fmt.Sprintf("parts: must be between 2 and %d", artifacts.MaxMultipartParts))
		return
	}

	// #288: the rule dataset registration uses, so job and node tokens get no link.
	initRes := authz.DatasetResource(req.Name+"/"+req.Version, principal.FromContext(r.Context()).ID)
	if !s.authzCheck(w, r, authz.ActionWrite, initRes) {
		return
	}

	key := datasetUploadKey(req.Name, req.Version)
	uploadID, err := multiparter.CreateMultipartUpload(r.Context(), key)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "multipart init failed")
		return
	}

	token, err := s.issueMultipartToken(r.Context(), actor, key, uploadID)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "issue multipart token failed")
		return
	}

	expiresAt := time.Now().Add(multipartUploadTTL)
	parts := make([]DatasetMultipartPart, req.Parts)
	if presigner, ok := s.artifactStore.(artifacts.PartPresigner); ok {
		for i := 0; i < req.Parts; i++ {
			partNumber := i + 1
			url, err := presigner.PresignUploadPart(r.Context(), key, uploadID, partNumber, multipartUploadTTL)
			if err != nil {
				writeError(w, http.StatusInternalServerError, "presign part failed")
				return
			}
			parts[i] = DatasetMultipartPart{PartNumber: partNumber, Method: "PUT", URL: url, ExpiresAt: expiresAt}
		}
	} else {
		for i := 0; i < req.Parts; i++ {
			partNumber := i + 1
			parts[i] = DatasetMultipartPart{
				PartNumber: partNumber,
				Method:     "PUT",
				URL:        fmt.Sprintf("/api/datasets/multipart-part?token=%s&part=%d", token, partNumber),
				ExpiresAt:  expiresAt,
			}
		}
	}

	if s.audit != nil {
		if aerr := s.audit.Log(r.Context(), "datasets.multipart_init", actor, map[string]interface{}{
			"name":    req.Name,
			"version": req.Version,
			"parts":   req.Parts,
		}); aerr != nil {
			logAuditErr(false, "datasets.multipart_init", aerr)
		}
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleDatasetMultipartInit", DatasetMultipartInitResponse{Token: token, Parts: parts})
}

// issueMultipartToken mints a random session token bound to a key +
// upload ID and stores it with multipartUploadTTL. Unlike
// issueUploadToken's single-shot tokens, this one is read (not deleted)
// by every part PUT — only complete/abort delete it.
func (s *Server) issueMultipartToken(ctx context.Context, subject, key, uploadID string) (string, error) {
	buf := make([]byte, 32)
	if _, err := rand.Read(buf); err != nil {
		return "", err
	}
	token := hex.EncodeToString(buf)

	rec := multipartTokenRecord{Subject: subject, Key: key, UploadID: uploadID}
	data, err := json.Marshal(rec)
	if err != nil {
		return "", err
	}
	if err := s.uploadTokens.Put(ctx, multipartTokenPrefix+token, data, multipartUploadTTL); err != nil {
		return "", err
	}
	return token, nil
}

// resolveMultipartToken looks up a multipart session token and reports
// 401/404 the same way handleDatasetUploadProxy does for single-shot
// tokens.
func (s *Server) resolveMultipartToken(w http.ResponseWriter, r *http.Request, token string) (multipartTokenRecord, bool) {
	var rec multipartTokenRecord
	if token == "" {
		writeError(w, http.StatusBadRequest, "missing token")
		return rec, false
	}
	data, err := s.uploadTokens.Get(r.Context(), multipartTokenPrefix+token)
	if err != nil {
		writeError(w, http.StatusUnauthorized, "invalid or expired multipart token")
		return rec, false
	}
	if err := json.Unmarshal(data, &rec); err != nil {
		writeError(w, http.StatusInternalServerError, "corrupt multipart token record")
		return rec, false
	}
	return rec, true
}

// handleDatasetMultipartPart proxies one part's bytes into the artifact
// store for backends without out-of-band part signing (the file
// backend) — S3 callers PUT parts straight to their presigned URLs and
// never hit this handler. Token-gated, not single-use: the same session
// token is reused across every part of an upload.
func (s *Server) handleDatasetMultipartPart(w http.ResponseWriter, r *http.Request) {
	if !s.artifactStoreConfigured(w) {
		return
	}
	putter, ok := s.artifactStore.(artifacts.PartPutter)
	if !ok {
		writeError(w, http.StatusNotFound, "multipart part proxy is not supported by this coordinator's artifact backend")
		return
	}
	if s.uploadTokens == nil {
		writeError(w, http.StatusNotFound, "upload proxy is not configured on this coordinator")
		return
	}

	rec, ok := s.resolveMultipartToken(w, r, r.URL.Query().Get("token"))
	if !ok {
		return
	}
	partNumber, err := strconv.Atoi(r.URL.Query().Get("part"))
	if err != nil || partNumber < 1 {
		writeError(w, http.StatusBadRequest, "missing or invalid part number")
		return
	}

	defer r.Body.Close()
	etag, err := putter.PutPart(r.Context(), rec.Key, rec.UploadID, partNumber, r.Body, r.ContentLength)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "part upload failed")
		return
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleDatasetMultipartPart", DatasetMultipartPartTag{PartNumber: partNumber, ETag: etag})
}

// handleDatasetMultipartComplete finishes a multipart upload, assembling
// the parts named in the request into the final object. The session
// token is single-use here: deleted on success so a finished upload
// cannot be completed twice (the second call would also just fail
// against the backend, since the upload ID no longer exists, but
// deleting up front avoids depending on that).
func (s *Server) handleDatasetMultipartComplete(w http.ResponseWriter, r *http.Request) {
	if !s.artifactStoreConfigured(w) {
		return
	}
	multiparter, ok := s.artifactStore.(artifacts.Multiparter)
	if !ok {
		writeError(w, http.StatusNotFound, "multipart upload is not supported by this coordinator's artifact backend")
		return
	}
	if s.uploadTokens == nil {
		writeError(w, http.StatusNotFound, "upload proxy is not configured on this coordinator")
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, maxSubmitBodyBytes)
	var req DatasetMultipartCompleteRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid request format")
		return
	}
	rec, ok := s.resolveMultipartToken(w, r, req.Token)
	if !ok {
		return
	}
	if len(req.Parts) == 0 {
		writeError(w, http.StatusBadRequest, "parts: must be non-empty")
		return
	}
	_ = s.uploadTokens.Delete(r.Context(), multipartTokenPrefix+req.Token)

	parts := make([]artifacts.CompletedPart, len(req.Parts))
	for i, p := range req.Parts {
		parts[i] = artifacts.CompletedPart{PartNumber: p.PartNumber, ETag: p.ETag}
	}
	uri, err := multiparter.CompleteMultipartUpload(r.Context(), rec.Key, rec.UploadID, parts)
	if err != nil {
		writeError(w, http.StatusInternalServerError, "multipart complete failed")
		return
	}

	if s.audit != nil {
		if aerr := s.audit.Log(r.Context(), "datasets.multipart_complete", rec.Subject, map[string]interface{}{
			"key": rec.Key,
			"uri": string(uri),
		}); aerr != nil {
			logAuditErr(false, "datasets.multipart_complete", aerr)
		}
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleDatasetMultipartComplete", map[string]string{"uri": string(uri)})
}

// handleDatasetMultipartAbort discards an in-progress multipart upload
// and its session token.
func (s *Server) handleDatasetMultipartAbort(w http.ResponseWriter, r *http.Request) {
	if !s.artifactStoreConfigured(w) {
		return
	}
	multiparter, ok := s.artifactStore.(artifacts.Multiparter)
	if !ok {
		writeError(w, http.StatusNotFound, "multipart upload is not supported by this coordinator's artifact backend")
		return
	}
	if s.uploadTokens == nil {
		writeError(w, http.StatusNotFound, "upload proxy is not configured on this coordinator")
		return
	}

	r.Body = http.MaxBytesReader(w, r.Body, maxSubmitBodyBytes)
	var req DatasetMultipartAbortRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeError(w, http.StatusBadRequest, "invalid request format")
		return
	}
	rec, ok := s.resolveMultipartToken(w, r, req.Token)
	if !ok {
		return
	}
	_ = s.uploadTokens.Delete(r.Context(), multipartTokenPrefix+req.Token)

	if err := multiparter.AbortMultipartUpload(r.Context(), rec.Key, rec.UploadID); err != nil {
		writeError(w, http.StatusInternalServerError, "multipart abort failed")
		return
	}

	if s.audit != nil {
		if aerr := s.audit.Log(r.Context(), "datasets.multipart_abort", rec.Subject, map[string]interface{}{
			"key": rec.Key,
		}); aerr != nil {
			logAuditErr(false, "datasets.multipart_abort", aerr)
		}
	}

	w.Header().Set("Content-Type", "application/json")
	writeJSON(w, "handleDatasetMultipartAbort", map[string]string{"status": "aborted"})
}
