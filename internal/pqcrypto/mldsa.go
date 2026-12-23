// internal/pqcrypto/mldsa.go
//
// ML-DSA-65 (FIPS 204, Module-Lattice Digital Signature Algorithm, the
// standardized form of CRYSTALS-Dilithium) signing for node certificates, via
// the circl mldsa65 package.
//
// Sizes: public key 1952 bytes, signature 3309 bytes (fixed).
//
// What this file enforces (out-of-band, not in the certificate):
//   1. At issue time (IssueNodeCertWithMLDSA) the CA signs the node
//      certificate's RawTBSCertificate with ML-DSA-65.
//   2. The signature is kept in an in-memory map on the CA, keyed by cert
//      serial number. A coordinator restart loses the map.
//   3. At Register, VerifyNodeCertMLDSA looks the signature up by serial and
//      verifies it against the certificate's RawTBSCertificate.
//
// The ML-DSA signature is NOT carried in the certificate, so a verifier that
// only sees the certificate cannot check it. The in-certificate co-signature
// (extensions 2.5.29.72-74) lives in the Rust build, see
// crates/helion-pqcrypto/src/cosign.rs, not in Go.

package pqcrypto

import (
	"crypto/x509"
	"encoding/pem"
	"fmt"

	"github.com/cloudflare/circl/sign"
	"github.com/cloudflare/circl/sign/mldsa/mldsa65"
)

// MLDSAPublicKey wraps an ML-DSA-65 public key.
type MLDSAPublicKey struct {
	raw []byte
}

// MLDSAPrivateKey wraps an ML-DSA-65 private key.
type MLDSAPrivateKey struct {
	scheme sign.Scheme
	sk     sign.PrivateKey
}

// GenerateMLDSAKeyPair generates a fresh ML-DSA-65 key pair.
// This should be called when creating the CA to generate its PQC signing key.
// The private key is used to sign node certificates; the public key is used
// by nodes to verify the coordinator's certificates.
func GenerateMLDSAKeyPair() (*MLDSAPublicKey, *MLDSAPrivateKey, error) {
	scheme := mldsa65.Scheme()
	pk, sk, err := scheme.GenerateKey()
	if err != nil {
		return nil, nil, fmt.Errorf("generate ML-DSA-65 keypair: %w", err)
	}

	pubRaw, err := pk.MarshalBinary()
	if err != nil {
		return nil, nil, fmt.Errorf("marshal ML-DSA public key: %w", err)
	}

	return &MLDSAPublicKey{raw: pubRaw}, &MLDSAPrivateKey{scheme: scheme, sk: sk}, nil
}

// Sign signs a message with the ML-DSA private key.
// The message should be the certificate TBS (to-be-signed) bytes.
// Returns the signature (3309 bytes for ML-DSA-65).
func (priv *MLDSAPrivateKey) Sign(message []byte) ([]byte, error) {
	sig := priv.scheme.Sign(priv.sk, message, nil)
	return sig, nil
}

// Verify verifies an ML-DSA signature against a message.
// Returns nil if the signature is valid, error otherwise.
func (pub *MLDSAPublicKey) Verify(message, signature []byte) error {
	scheme := mldsa65.Scheme()
	pk, err := scheme.UnmarshalBinaryPublicKey(pub.raw)
	if err != nil {
		return fmt.Errorf("unmarshal ML-DSA public key: %w", err)
	}

	if !scheme.Verify(pk, message, signature, nil) {
		return fmt.Errorf("ML-DSA signature verification failed")
	}

	return nil
}

// EnhanceCAWithMLDSA adds ML-DSA signing capability to the CA.
// This generates a new ML-DSA key pair for the CA and stores it.
// This enables the out-of-band ML-DSA signature on certificates issued by
// IssueNodeCertWithMLDSA; the signature is not embedded in the certificate.
func (ca *CA) EnhanceWithMLDSA() error {
	pub, priv, err := GenerateMLDSAKeyPair()
	if err != nil {
		return fmt.Errorf("generate ML-DSA keypair: %w", err)
	}

	ca.mldsaPub = pub
	ca.mldsaPriv = priv
	return nil
}

// IssueNodeCertWithMLDSA issues a node certificate with an out-of-band ML-DSA
// signature stored in the CA's signature map (keyed by cert serial number).
//
// Two-pass approach:
//   1. Issue a standard ECDSA cert via IssueNodeCert.
//   2. Parse it, extract RawTBSCertificate, sign with ML-DSA.
//   3. Store the signature in ca.mldsaSigs[serial] for later verification.
//
// At registration time, the coordinator calls VerifyNodeCertMLDSA(derBytes)
// which looks up the signature by serial and verifies it against the TBS.
// This is the "out-of-band" approach: the signature lives in the CA's memory
// rather than embedded in the cert, which avoids having to re-encode the DER.
//
// Because it calls IssueNodeCert, it refuses any nodeID that is a name the
// coordinator's certificate carries.
func (ca *CA) IssueNodeCertWithMLDSA(nodeID string) (certPEM, keyPEM []byte, err error) {
	// Pass 1: issue a standard ECDSA cert.
	certPEM, keyPEM, err = ca.IssueNodeCert(nodeID)
	if err != nil {
		return nil, nil, fmt.Errorf("issue base certificate: %w", err)
	}

	// If ML-DSA is not enabled on this CA, return the standard cert unchanged.
	if ca.mldsaPriv == nil {
		return certPEM, keyPEM, nil
	}

	// Pass 2: parse the cert to extract RawTBSCertificate for ML-DSA signing.
	block, err := parsePEMBlock(certPEM, "CERTIFICATE")
	if err != nil {
		return nil, nil, fmt.Errorf("parse certificate PEM: %w", err)
	}

	cert, err := x509.ParseCertificate(block.Bytes)
	if err != nil {
		return nil, nil, fmt.Errorf("parse certificate DER: %w", err)
	}

	// Sign the TBS (to-be-signed) portion with ML-DSA.
	sig, err := ca.mldsaPriv.Sign(cert.RawTBSCertificate)
	if err != nil {
		return nil, nil, fmt.Errorf("ML-DSA sign: %w", err)
	}

	// Store the signature keyed by serial number so VerifyNodeCertMLDSA can
	// retrieve it during the Register RPC.
	ca.StoreMLDSASignature(cert.SerialNumber.String(), sig)

	return certPEM, keyPEM, nil
}

// VerifyNodeCertMLDSA verifies the stored ML-DSA signature for a node cert
// presented as DER bytes.  Returns nil if:
//   - ML-DSA is not enabled on this CA (mldsaPub == nil), or
//   - the signature matches the cert's RawTBSCertificate.
//
// Returns an error if ML-DSA is enabled but no signature is stored for the
// cert's serial, or if signature verification fails.
func (ca *CA) VerifyNodeCertMLDSA(derBytes []byte) error {
	if ca.mldsaPub == nil {
		return nil // ML-DSA not enabled; skip verification.
	}

	cert, err := x509.ParseCertificate(derBytes)
	if err != nil {
		return fmt.Errorf("parse cert DER: %w", err)
	}

	serial := cert.SerialNumber.String()
	sig, ok := ca.GetMLDSASignature(serial)
	if !ok {
		return fmt.Errorf("ML-DSA: no stored signature for cert serial %s", serial)
	}

	return ca.mldsaPub.Verify(cert.RawTBSCertificate, sig)
}

// parsePEMBlock decodes the first PEM block of the given type from pemData.
func parsePEMBlock(pemData []byte, blockType string) (*pem.Block, error) {
	block, _ := pem.Decode(pemData)
	if block == nil {
		return nil, fmt.Errorf("no PEM block found")
	}
	if block.Type != blockType {
		return nil, fmt.Errorf("expected PEM block type %q, got %q", blockType, block.Type)
	}
	return block, nil
}

// GetMLDSAPublicKey returns the CA's ML-DSA public key for distribution to nodes.
// Nodes use this to verify the coordinator's certificates.
func (ca *CA) GetMLDSAPublicKey() *MLDSAPublicKey {
	return ca.mldsaPub
}

// StoreMLDSASignature stores a pre-computed ML-DSA signature for a certificate.
// This is a workaround for the two-pass signing process.
// Signatures are keyed by cert serial number and held in memory only, so they
// are lost on restart.
func (ca *CA) StoreMLDSASignature(certSerialNumber string, signature []byte) {
	ca.mldsaMu.Lock()
	defer ca.mldsaMu.Unlock()
	if ca.mldsaSigs == nil {
		ca.mldsaSigs = make(map[string][]byte)
	}
	ca.mldsaSigs[certSerialNumber] = signature
}

// GetMLDSASignature retrieves a stored ML-DSA signature for a certificate.
func (ca *CA) GetMLDSASignature(certSerialNumber string) ([]byte, bool) {
	ca.mldsaMu.RLock()
	defer ca.mldsaMu.RUnlock()
	if ca.mldsaSigs == nil {
		return nil, false
	}
	sig, ok := ca.mldsaSigs[certSerialNumber]
	return sig, ok
}
