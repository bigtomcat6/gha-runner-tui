package app

import (
	"encoding/json"
	"errors"
	"os"
)

// defaultHostPolicyPath matches the loop's shared host capacity policy. Status
// reads it only to report the configured limit; it never changes admission.
const defaultHostPolicyPath = "/etc/gha-runner-tui/host-policy.json"

// loadMaxJobs reports the configured host limit for status. A missing policy
// keeps the legacy single-job capacity, while an unreadable or invalid value is
// unknown (nil) rather than silently claiming a limit.
func loadMaxJobs(path string) *int {
	if path == "" {
		path = defaultHostPolicyPath
	}
	data, err := os.ReadFile(path)
	if errors.Is(err, os.ErrNotExist) {
		maxJobs := 1
		return &maxJobs
	}
	if err != nil {
		return nil
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(data, &fields); err != nil || fields == nil {
		return nil
	}
	raw, ok := fields["max_jobs"]
	if !ok {
		maxJobs := 1
		return &maxJobs
	}
	var maxJobs int
	if err := json.Unmarshal(raw, &maxJobs); err != nil || maxJobs < 1 || maxJobs > 64 {
		return nil
	}
	return &maxJobs
}
