//! Feature 1 — workflow parameter substitution.
//!
//! Ported from `internal/cluster/workflow_params.go`. Params declared on a
//! [`crate::workflow::Workflow`] are substituted into each
//! [`crate::workflow::WorkflowJob`]'s [`crate::record::JobSpec`]
//! (`command`/`args`/`env`) at `Start()` time, wherever the template
//! contains a `{{key}}` placeholder.
//!
//! Kept as three free functions (not a trait) — same as the Go original:
//! there's no polymorphism here, just three call shapes (scalar/slice/map)
//! over the same substitution rule, so a trait would only add ceremony.

use std::collections::HashMap;

/// Replaces every `{{key}}` occurrence in `s` with `params[key]`.
/// Placeholders whose key isn't in `params` are left verbatim — templating
/// is best-effort, not validated against a schema, so an unknown
/// placeholder surfaces in the job's command/args/env rather than failing
/// the whole workflow start.
pub fn substitute_params(s: &str, params: &HashMap<String, String>) -> String {
    if params.is_empty() || !s.contains("{{") {
        return s.to_string();
    }
    let mut out = s.to_string();
    for (k, v) in params {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

/// Applies [`substitute_params`] to every element, returning a new `Vec` —
/// mirrors Go's `substituteParamsSlice` copy-on-write semantics (the
/// caller's original `Vec` is untouched since this takes `&[String]`).
pub fn substitute_params_slice(ss: &[String], params: &HashMap<String, String>) -> Vec<String> {
    if params.is_empty() || ss.is_empty() {
        return ss.to_vec();
    }
    ss.iter().map(|s| substitute_params(s, params)).collect()
}

/// Applies [`substitute_params`] to every value of `m`, returning a new
/// map — mirrors Go's `substituteParamsMap` (keys are never substituted,
/// only values).
pub fn substitute_params_map(
    m: &HashMap<String, String>,
    params: &HashMap<String, String>,
) -> HashMap<String, String> {
    if params.is_empty() || m.is_empty() {
        return m.clone();
    }
    m.iter()
        .map(|(k, v)| (k.clone(), substitute_params(v, params)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    // ── substitute_params ────────────────────────────────────────────

    #[test]
    fn empty_params_is_noop() {
        let s = "hello {{name}}";
        assert_eq!(substitute_params(s, &HashMap::new()), s);
    }

    #[test]
    fn no_placeholder_is_noop_fast_path() {
        let p = params(&[("name", "world")]);
        assert_eq!(substitute_params("hello world", &p), "hello world");
    }

    #[test]
    fn single_placeholder_substituted() {
        let p = params(&[("name", "world")]);
        assert_eq!(substitute_params("hello {{name}}", &p), "hello world");
    }

    #[test]
    fn multiple_placeholders_substituted() {
        let p = params(&[("a", "1"), ("b", "2")]);
        assert_eq!(substitute_params("{{a}}-{{b}}-{{a}}", &p), "1-2-1");
    }

    #[test]
    fn unknown_placeholder_passes_through_unchanged() {
        let p = params(&[("name", "world")]);
        assert_eq!(substitute_params("hi {{nope}}", &p), "hi {{nope}}");
    }

    #[test]
    fn mixed_known_and_unknown_placeholders() {
        let p = params(&[("known", "yes")]);
        assert_eq!(
            substitute_params("{{known}} {{unknown}}", &p),
            "yes {{unknown}}"
        );
    }

    // ── substitute_params_slice ──────────────────────────────────────

    #[test]
    fn slice_empty_params_returns_same_values() {
        let ss = vec!["{{x}}".to_string()];
        assert_eq!(substitute_params_slice(&ss, &HashMap::new()), ss);
    }

    #[test]
    fn slice_empty_input_returns_empty() {
        let p = params(&[("x", "y")]);
        assert!(substitute_params_slice(&[], &p).is_empty());
    }

    #[test]
    fn slice_substitutes_every_element() {
        let p = params(&[("dataset", "s3://bucket/data")]);
        let ss = vec!["--input".to_string(), "{{dataset}}".to_string()];
        assert_eq!(
            substitute_params_slice(&ss, &p),
            vec!["--input".to_string(), "s3://bucket/data".to_string()]
        );
    }

    #[test]
    fn slice_does_not_mutate_original() {
        let p = params(&[("x", "y")]);
        let ss = vec!["{{x}}".to_string()];
        let _ = substitute_params_slice(&ss, &p);
        assert_eq!(ss[0], "{{x}}");
    }

    // ── substitute_params_map ────────────────────────────────────────

    #[test]
    fn map_empty_params_returns_same_map() {
        let mut m = HashMap::new();
        m.insert("FOO".to_string(), "{{x}}".to_string());
        assert_eq!(substitute_params_map(&m, &HashMap::new()), m);
    }

    #[test]
    fn map_empty_input_returns_empty() {
        let p = params(&[("x", "y")]);
        assert!(substitute_params_map(&HashMap::new(), &p).is_empty());
    }

    #[test]
    fn map_substitutes_values_not_keys() {
        let p = params(&[("dataset", "s3://bucket/data")]);
        let mut m = HashMap::new();
        m.insert("DATASET_PATH".to_string(), "{{dataset}}".to_string());
        let out = substitute_params_map(&m, &p);
        assert_eq!(
            out.get("DATASET_PATH"),
            Some(&"s3://bucket/data".to_string())
        );
    }

    #[test]
    fn map_does_not_mutate_original() {
        let p = params(&[("x", "y")]);
        let mut m = HashMap::new();
        m.insert("K".to_string(), "{{x}}".to_string());
        let _ = substitute_params_map(&m, &p);
        assert_eq!(m.get("K"), Some(&"{{x}}".to_string()));
    }
}
