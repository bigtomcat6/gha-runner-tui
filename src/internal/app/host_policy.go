package app

import "gha-runner-tui/internal/loop"

// loadMaxJobs reports the host admission capacity for status. It reuses the
// loop's policy validation so status never claims capacity the loop would
// reject. A missing policy keeps the legacy single-job capacity, while an
// unreadable or invalid policy is unknown (nil) rather than a guessed limit.
func loadMaxJobs(path string) *int {
	maxJobs, err := loop.HostMaxJobs(path)
	if err != nil {
		return nil
	}
	return &maxJobs
}
