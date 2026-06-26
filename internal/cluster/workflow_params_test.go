// internal/cluster/workflow_params_test.go

package cluster

import (
	"reflect"
	"testing"
)

func TestSubstituteParams(t *testing.T) {
	params := map[string]string{"version": "1.0", "env": "prod"}
	cases := []struct {
		in   string
		want string
	}{
		{"make VERSION={{version}}", "make VERSION=1.0"},
		{"{{env}}-{{version}}", "prod-1.0"},
		{"no placeholders", "no placeholders"},
		{"{{unknown}}", "{{unknown}}"},
	}
	for _, c := range cases {
		if got := substituteParams(c.in, params); got != c.want {
			t.Errorf("substituteParams(%q): want %q, got %q", c.in, c.want, got)
		}
	}
}

func TestSubstituteParams_EmptyParams(t *testing.T) {
	if got := substituteParams("{{version}}", nil); got != "{{version}}" {
		t.Errorf("expected unchanged string with nil params, got %q", got)
	}
}

func TestSubstituteParamsSlice(t *testing.T) {
	params := map[string]string{"v": "1.0"}
	in := []string{"a={{v}}", "b"}
	got := substituteParamsSlice(in, params)
	want := []string{"a=1.0", "b"}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("want %v, got %v", want, got)
	}
	// Original slice must be untouched.
	if in[0] != "a={{v}}" {
		t.Errorf("input slice was mutated: %v", in)
	}
}

func TestSubstituteParamsMap(t *testing.T) {
	params := map[string]string{"v": "1.0"}
	in := map[string]string{"VERSION": "{{v}}"}
	got := substituteParamsMap(in, params)
	if got["VERSION"] != "1.0" {
		t.Errorf("want 1.0, got %q", got["VERSION"])
	}
	// Original map must be untouched.
	if in["VERSION"] != "{{v}}" {
		t.Errorf("input map was mutated: %v", in)
	}
}
