package app

import (
	"os"
	"path/filepath"
	"testing"
)

func TestLoadMaxJobs(t *testing.T) {
	dir := t.TempDir()
	for _, tc := range []struct {
		name string
		data string
		want *int
	}{
		{"absent", "", ptr(1)},
		{"empty object", "{}", nil},
		{"configured", `{"max_jobs":4}`, ptr(4)},
		{"configured disk policy", `{"max_jobs":4,"docker_root_dir":"/data/docker","docker_reclaim_below_bytes":1}`, ptr(4)},
		{"disk threshold without root", `{"max_jobs":4,"min_docker_free_bytes":1}`, nil},
		{"relative docker root", `{"max_jobs":4,"docker_root_dir":"data/docker"}`, nil},
		{"reclaim labels without threshold", `{"max_jobs":4,"docker_reclaim_labels":["com.example.ci"]}`, nil},
		{"negative root floor", `{"max_jobs":4,"min_root_free_bytes":-1}`, nil},
		{"low", `{"max_jobs":0}`, nil},
		{"high", `{"max_jobs":65}`, nil},
		{"fractional", `{"max_jobs":4.5}`, nil},
		{"null value", `{"max_jobs":null}`, nil},
		{"null document", `null`, nil},
		{"malformed", `{`, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(dir, tc.name)
			if tc.data != "" {
				if err := os.WriteFile(path, []byte(tc.data), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			got := loadMaxJobs(path)
			if (got == nil) != (tc.want == nil) || (got != nil && *got != *tc.want) {
				t.Fatalf("loadMaxJobs(%q)=%v want %v", tc.data, got, tc.want)
			}
		})
	}
	if got := loadMaxJobs(dir); got != nil {
		t.Fatalf("unreadable path returned %v", *got)
	}
}

func ptr(value int) *int { return &value }
