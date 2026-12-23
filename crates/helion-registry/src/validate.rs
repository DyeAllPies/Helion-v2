//! Submit-time validation for dataset and model registration.
//!
//! Ported from `internal/registry/validate.go` — kept independent of the
//! REST layer (not yet ported) so a library-level caller gets the same
//! guards as the HTTP handler will.

use std::collections::HashMap;

use crate::record::{Dataset, Model};

const MAX_NAME_LEN: usize = 253;
const MAX_VERSION_LEN: usize = 64;
const MAX_URI_LEN: usize = 2048;
const MAX_FRAMEWORK_LEN: usize = 32;
const MAX_TAG_ENTRIES: usize = 32;
const MAX_TAG_KEY_LEN: usize = 63;
const MAX_TAG_VAL_LEN: usize = 253;
const MAX_METRIC_ENTRIES: usize = 64;
const MAX_METRIC_KEY_LEN: usize = 63;

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum ValidationError {
    #[error("dataset: {0}")]
    Dataset(String),
    #[error("model: {0}")]
    Model(String),
    #[error("model.source_dataset: {0}")]
    SourceDataset(String),
}

type Reason = String;

fn is_name_byte(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_')
}

/// Charset + length check a registered name must pass. Matches k8s DNS
/// label rules so names stay shell/URL/key-safe without escaping at any
/// layer.
pub fn validate_name(name: &str) -> Result<(), Reason> {
    if name.is_empty() {
        return Err("name is required".to_string());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!("name must not exceed {MAX_NAME_LEN} bytes"));
    }
    for &b in name.as_bytes() {
        if !is_name_byte(b) {
            return Err(format!("name must match [a-z0-9._-] (got byte 0x{b:02x})"));
        }
    }
    Ok(())
}

/// Accepts a broad shape (semver-ish, date tags, hash-like strings) rather
/// than strict SemVer — ML pipelines commonly stamp versions from commit
/// SHAs or ISO timestamps.
pub fn validate_version(v: &str) -> Result<(), Reason> {
    if v.is_empty() {
        return Err("version is required".to_string());
    }
    if v.len() > MAX_VERSION_LEN {
        return Err(format!("version must not exceed {MAX_VERSION_LEN} bytes"));
    }
    for &b in v.as_bytes() {
        let ok = matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'+');
        if !ok {
            return Err(format!(
                "version must match [A-Za-z0-9._+-] (got byte 0x{b:02x})"
            ));
        }
    }
    Ok(())
}

/// Checks the URI is under one of the artifact-store schemes Helion
/// understands. Stricter parsing happens node-side at dispatch time; this
/// just prevents an obvious misconfiguration.
pub fn validate_uri(uri: &str) -> Result<(), Reason> {
    if uri.is_empty() {
        return Err("uri is required".to_string());
    }
    if uri.len() > MAX_URI_LEN {
        return Err(format!("uri must not exceed {MAX_URI_LEN} bytes"));
    }
    for &b in uri.as_bytes() {
        if b == 0 || b < 0x20 || b == 0x7f {
            return Err("uri must not contain NUL or control bytes".to_string());
        }
    }
    if !uri.starts_with("file://") && !uri.starts_with("s3://") {
        return Err("uri scheme must be file:// or s3://".to_string());
    }
    Ok(())
}

/// A light check — any string is accepted in the framework field so new
/// frameworks don't need a code change. Rejects only control bytes/oversize.
pub fn validate_framework(f: &str) -> Result<(), Reason> {
    if f.len() > MAX_FRAMEWORK_LEN {
        return Err(format!(
            "framework must not exceed {MAX_FRAMEWORK_LEN} bytes"
        ));
    }
    for &b in f.as_bytes() {
        if b == 0 || b < 0x20 || b == 0x7f {
            return Err("framework must not contain NUL or control bytes".to_string());
        }
    }
    Ok(())
}

/// Enforces k8s-label-shaped bounds on a free-form tag map.
pub fn validate_tags(tags: &HashMap<String, String>) -> Result<(), Reason> {
    if tags.len() > MAX_TAG_ENTRIES {
        return Err(format!("tags must not exceed {MAX_TAG_ENTRIES} entries"));
    }
    for (k, v) in tags {
        if k.is_empty() || k.len() > MAX_TAG_KEY_LEN {
            return Err(format!("tag keys must be 1-{MAX_TAG_KEY_LEN} bytes"));
        }
        if k.contains('=') || k.contains('\0') {
            return Err("tag keys must not contain '=' or NUL".to_string());
        }
        if v.len() > MAX_TAG_VAL_LEN {
            return Err(format!(
                "tag values must not exceed {MAX_TAG_VAL_LEN} bytes"
            ));
        }
        if v.contains('\0') {
            return Err("tag values must not contain NUL".to_string());
        }
    }
    Ok(())
}

/// Caps the metrics map size/key shape; rejects NaN/±Inf values, which
/// can't round-trip through JSON and would mislead analytics consumers.
pub fn validate_metrics(metrics: &HashMap<String, f64>) -> Result<(), Reason> {
    if metrics.len() > MAX_METRIC_ENTRIES {
        return Err(format!(
            "metrics must not exceed {MAX_METRIC_ENTRIES} entries"
        ));
    }
    for (k, &v) in metrics {
        if k.is_empty() || k.len() > MAX_METRIC_KEY_LEN {
            return Err(format!("metric keys must be 1-{MAX_METRIC_KEY_LEN} bytes"));
        }
        if k.contains('\0') {
            return Err("metric keys must not contain NUL".to_string());
        }
        if v.is_nan() {
            return Err(format!("metric {k:?} is NaN"));
        }
        if v.is_infinite() {
            return Err(format!("metric {k:?} is infinite"));
        }
    }
    Ok(())
}

/// Full submit-time check for a dataset. `created_at`/`created_by` are
/// stamped by the caller after validation, same as the Go handler.
pub fn validate_dataset(d: &Dataset) -> Result<(), ValidationError> {
    validate_name(&d.name).map_err(ValidationError::Dataset)?;
    validate_version(&d.version).map_err(ValidationError::Dataset)?;
    validate_uri(&d.uri).map_err(ValidationError::Dataset)?;
    validate_tags(&d.tags).map_err(ValidationError::Dataset)?;
    Ok(())
}

/// Full submit-time check for a model, including the optional lineage
/// pointer: an empty `source_dataset` is accepted (lineage not recorded);
/// a partial one (name set, version empty, or vice versa) is rejected — a
/// half-stamped lineage pointer is noise, not signal.
pub fn validate_model(m: &Model) -> Result<(), ValidationError> {
    validate_name(&m.name).map_err(ValidationError::Model)?;
    validate_version(&m.version).map_err(ValidationError::Model)?;
    validate_uri(&m.uri).map_err(ValidationError::Model)?;
    validate_framework(&m.framework).map_err(ValidationError::Model)?;
    validate_tags(&m.tags).map_err(ValidationError::Model)?;
    validate_metrics(&m.metrics).map_err(ValidationError::Model)?;

    if let Some(ref_) = &m.source_dataset {
        if !ref_.name.is_empty() || !ref_.version.is_empty() {
            validate_name(&ref_.name).map_err(ValidationError::SourceDataset)?;
            validate_version(&ref_.version).map_err(ValidationError::SourceDataset)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::DatasetRef;

    fn valid_dataset() -> Dataset {
        Dataset {
            name: "imagenet".into(),
            version: "v1.0.0".into(),
            uri: "s3://bucket/imagenet".into(),
            ..Default::default()
        }
    }

    fn valid_model() -> Model {
        Model {
            name: "resnet".into(),
            version: "v1.0.0".into(),
            uri: "s3://bucket/resnet".into(),
            ..Default::default()
        }
    }

    #[test]
    fn valid_dataset_passes() {
        assert!(validate_dataset(&valid_dataset()).is_ok());
    }

    #[test]
    fn dataset_rejects_bad_name() {
        let mut d = valid_dataset();
        d.name = "Has Uppercase".into();
        assert!(validate_dataset(&d).is_err());
    }

    #[test]
    fn dataset_rejects_bad_uri_scheme() {
        let mut d = valid_dataset();
        d.uri = "http://example.com/x".into();
        assert!(validate_dataset(&d).is_err());
    }

    #[test]
    fn valid_model_passes() {
        assert!(validate_model(&valid_model()).is_ok());
    }

    #[test]
    fn model_rejects_nan_metric() {
        let mut m = valid_model();
        m.metrics.insert("loss".into(), f64::NAN);
        assert!(validate_model(&m).is_err());
    }

    #[test]
    fn model_accepts_empty_lineage() {
        let m = valid_model();
        assert!(validate_model(&m).is_ok());
    }

    #[test]
    fn model_accepts_full_lineage() {
        let mut m = valid_model();
        m.source_dataset = Some(DatasetRef {
            name: "imagenet".into(),
            version: "v1".into(),
        });
        assert!(validate_model(&m).is_ok());
    }

    #[test]
    fn model_rejects_partial_lineage() {
        let mut m = valid_model();
        m.source_dataset = Some(DatasetRef {
            name: "imagenet".into(),
            version: "".into(),
        });
        assert!(validate_model(&m).is_err());
    }

    #[test]
    fn name_rejects_empty() {
        assert!(validate_name("").is_err());
    }

    #[test]
    fn tags_reject_equals_in_key() {
        let mut tags = HashMap::new();
        tags.insert("a=b".to_string(), "x".to_string());
        assert!(validate_tags(&tags).is_err());
    }
}
