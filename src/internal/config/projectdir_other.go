//go:build !linux

package config

import "fmt"

// PrepareProjectDirectories is a no-op when no directory uses RepoPlaceholder.
// The fd-chain implementation is Linux-only, so a real project directory is an
// explicit error on other platforms rather than a silently skipped creation.
func PrepareProjectDirectories(dirs []ProjectDirectory) error {
	if len(dirs) == 0 {
		return nil
	}
	return fmt.Errorf("prepare project directory %s: creating %s directories requires linux", dirs[0].Path, RepoPlaceholder)
}

// ValidateDockerReopenSources is Linux-only for the same reason as directory
// creation: a placeholder profile with no affected bind source needs no check,
// while an affected source cannot be launched safely without the Linux fd walk.
func ValidateDockerReopenSources(sources []string) error {
	if len(sources) == 0 {
		return nil
	}
	return fmt.Errorf("validate docker volume source %s: docker bind source validation requires linux", sources[0])
}
