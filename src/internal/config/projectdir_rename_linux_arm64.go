//go:build linux && arm64

package config

import "syscall"

const projectDirRenameTrap = syscall.SYS_RENAMEAT2

const projectDirRenameSupported = true
