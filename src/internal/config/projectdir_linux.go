//go:build linux

package config

import (
	"errors"
	"fmt"
	"os"
	"path"
	"strings"
	"syscall"
)

const projectDirOpenFlags = syscall.O_RDONLY | syscall.O_DIRECTORY | syscall.O_NOFOLLOW | syscall.O_CLOEXEC

// PrepareProjectDirectories ensures each target descends from its existing real
// Base using an fd chain that never follows symlinks. Only segments the loop
// creates are chowned and chmodded to the parent's uid, gid, and permission bits.
func PrepareProjectDirectories(dirs []ProjectDirectory) error {
	for _, dir := range dirs {
		if err := prepareProjectDirectory(dir); err != nil {
			return fmt.Errorf("prepare project directory %s: %w", dir.Path, err)
		}
	}
	return nil
}

func prepareProjectDirectory(dir ProjectDirectory) error {
	if dir.Base == "" || dir.Path == "" {
		return errors.New("base and path are required")
	}
	base := path.Clean(dir.Base)
	target := path.Clean(dir.Path)
	info, err := os.Lstat(base)
	if err != nil {
		return fmt.Errorf("base %s: %w", base, err)
	}
	if !info.IsDir() {
		return fmt.Errorf("base %s must be an existing real directory", base)
	}
	segments, err := relativeProjectSegments(base, target)
	if err != nil {
		return err
	}
	if len(segments) == 0 {
		return nil
	}

	baseFd, err := syscall.Open(base, projectDirOpenFlags, 0)
	if err != nil {
		return fmt.Errorf("open base %s: %w", base, err)
	}
	defer syscall.Close(baseFd)

	parent := baseFd
	defer func() {
		if parent != baseFd {
			syscall.Close(parent)
		}
	}()

	for _, name := range segments {
		fd, created, err := openProjectSegment(parent, name)
		if err != nil {
			return err
		}
		if created {
			if err := inheritProjectSegment(parent, fd); err != nil {
				syscall.Close(fd)
				return err
			}
		}
		if parent != baseFd {
			syscall.Close(parent)
		}
		parent = fd
	}
	return nil
}

func relativeProjectSegments(base, target string) ([]string, error) {
	if base == target {
		return nil, nil
	}
	prefix := base
	if prefix != "/" {
		prefix += "/"
	}
	if !strings.HasPrefix(target, prefix) {
		return nil, fmt.Errorf("target %s is outside base %s", target, base)
	}
	relative := strings.TrimPrefix(target, prefix)
	if relative == "" {
		return nil, nil
	}
	segments := strings.Split(relative, "/")
	for _, segment := range segments {
		if segment == "" || segment == "." || segment == ".." {
			return nil, fmt.Errorf("invalid path segment %q", segment)
		}
	}
	return segments, nil
}

func openProjectSegment(parent int, name string) (int, bool, error) {
	fd, err := syscall.Openat(parent, name, projectDirOpenFlags, 0)
	if err == nil {
		return fd, false, nil
	}
	if !errors.Is(err, syscall.ENOENT) {
		return -1, false, fmt.Errorf("open %s: %w", name, err)
	}
	mkErr := syscall.Mkdirat(parent, name, 0o700)
	if mkErr != nil && !errors.Is(mkErr, syscall.EEXIST) {
		return -1, false, fmt.Errorf("create %s: %w", name, mkErr)
	}
	created := mkErr == nil
	fd, err = syscall.Openat(parent, name, projectDirOpenFlags, 0)
	if err != nil {
		return -1, false, fmt.Errorf("open %s after create: %w", name, err)
	}
	return fd, created, nil
}

func inheritProjectSegment(parent, child int) error {
	var parentStat syscall.Stat_t
	if err := syscall.Fstat(parent, &parentStat); err != nil {
		return fmt.Errorf("stat parent directory: %w", err)
	}
	if err := syscall.Fchown(child, int(parentStat.Uid), int(parentStat.Gid)); err != nil {
		return fmt.Errorf("chown new directory: %w", err)
	}
	if err := syscall.Fchmod(child, uint32(parentStat.Mode)&0o777); err != nil {
		return fmt.Errorf("chmod new directory: %w", err)
	}
	return nil
}
