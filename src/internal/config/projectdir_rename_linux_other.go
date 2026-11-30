//go:build linux && !amd64 && !arm64

package config

// renameat2 with RENAME_NOREPLACE is implemented only for the deployment
// architectures. Other Linux architectures fail closed instead of falling back
// to a regular rename that could replace an unverified name.
const projectDirRenameSupported = false

// Unused, but the generic helper still refers to it.
const projectDirRenameTrap = 0
