// internal/cluster/workflow_params.go
//
// Feature 1 — workflow parameter substitution. Params declared on the
// Workflow are substituted into each WorkflowJob's Command/Args/Env at
// Start() time, wherever the template contains a `{{key}}` placeholder.

package cluster

import "strings"

// substituteParams replaces every `{{key}}` occurrence in s with
// params[key]. Placeholders whose key isn't in params are left verbatim —
// templating is best-effort, not validated against a schema, so an unknown
// placeholder surfaces in the job's command/args/env rather than failing
// the whole workflow start.
func substituteParams(s string, params map[string]string) string {
	if len(params) == 0 || !strings.Contains(s, "{{") {
		return s
	}
	for k, v := range params {
		s = strings.ReplaceAll(s, "{{"+k+"}}", v)
	}
	return s
}

// substituteParamsSlice applies substituteParams to every element of a copy
// of ss, leaving the original slice untouched.
func substituteParamsSlice(ss []string, params map[string]string) []string {
	if len(params) == 0 || len(ss) == 0 {
		return ss
	}
	out := make([]string, len(ss))
	for i, s := range ss {
		out[i] = substituteParams(s, params)
	}
	return out
}

// substituteParamsMap applies substituteParams to every value of a copy of
// m, leaving the original map (and its keys) untouched.
func substituteParamsMap(m map[string]string, params map[string]string) map[string]string {
	if len(params) == 0 || len(m) == 0 {
		return m
	}
	out := make(map[string]string, len(m))
	for k, v := range m {
		out[k] = substituteParams(v, params)
	}
	return out
}
