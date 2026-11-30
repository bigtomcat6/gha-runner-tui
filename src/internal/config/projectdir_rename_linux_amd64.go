//go:build linux && amd64

package config

// renameat2 is Linux syscall 316 on amd64. Go's syscall package does not export
// the number there, so keep the stable x86_64 value local.
const projectDirRenameTrap = 316

const projectDirRenameSupported = true
