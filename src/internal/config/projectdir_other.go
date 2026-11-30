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
