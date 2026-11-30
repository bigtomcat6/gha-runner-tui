//go:build linux

package config

import (
	"errors"
	"fmt"
	"math/rand/v2"
	"os"
	"path"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"unsafe"
)

const (
	projectDirOpenFlags   = syscall.O_RDONLY | syscall.O_DIRECTORY | syscall.O_NOFOLLOW | syscall.O_CLOEXEC
	projectDirStageMode   = 0o700
	projectDirRenameFlags = 0x1 // RENAME_NOREPLACE
	projectDirRemoveDir   = 0x200
	// projectDirMaxAttempts bounds retries after a concurrent publisher wins
	// the first missing name. A competing loop normally needs one retry.
	projectDirMaxAttempts = 8
	// projectDirMaxStageNames bounds retries for an unpredictable private
	// staging name in a trusted parent.
	projectDirMaxStageNames = 8
)

var (
	errProjectDirConflict  = errors.New("project directory appeared concurrently")
	projectDirStageCounter atomic.Uint64
)

type projectDirHandle struct {
	fd   int
	name string
	stat syscall.Stat_t
}

type projectStage struct {
	parentFd int
	name     string
	rootFd   int
	names    []string
	built    int
}

// PrepareProjectDirectories ensures each target descends from its existing real
// Base using an fd chain that never follows symlinks. The whole missing suffix
// is built in a private staging directory on the same mount, initialized
// with the existing parent's uid, gid and permission bits, and published with
// an atomic no-replace rename. Existing directories are never metadata-mutated.
func PrepareProjectDirectories(dirs []ProjectDirectory) error {
	for _, dir := range dirs {
		if err := prepareProjectDirectory(dir); err != nil {
			return fmt.Errorf("prepare project directory %s: %w", dir.Path, err)
		}
	}
	return nil
}

func prepareProjectDirectory(dir ProjectDirectory) error {
	return prepareProjectDirectoryWithHook(dir, nil)
}

// prepareProjectDirectoryWithHook exposes the publication point to the tests.
// Production always uses a nil hook.
func prepareProjectDirectoryWithHook(dir ProjectDirectory, beforePublish func(destFd int, name string) error) error {
	for attempt := 0; attempt < projectDirMaxAttempts; attempt++ {
		err := prepareProjectDirectoryOnce(dir, beforePublish)
		if errors.Is(err, errProjectDirConflict) {
			continue
		}
		return err
	}
	return fmt.Errorf("project or staging paths changed concurrently too many times")
}

func prepareProjectDirectoryOnce(dir ProjectDirectory, beforePublish func(destFd int, name string) error) error {
	if dir.Base == "" || dir.Path == "" {
		return errors.New("base and path are required")
	}
	if !path.IsAbs(dir.Base) || path.Clean(dir.Base) != dir.Base {
		return fmt.Errorf("base %q must be an absolute clean path", dir.Base)
	}
	if !path.IsAbs(dir.Path) || path.Clean(dir.Path) != dir.Path {
		return fmt.Errorf("path %q must be an absolute clean path", dir.Path)
	}
	segments, err := relativeProjectSegments(dir.Base, dir.Path)
	if err != nil {
		return err
	}
	handles, err := openAbsoluteDirectoryChain(dir.Base)
	if err != nil {
		return fmt.Errorf("base %s: %w", dir.Base, err)
	}
	defer func() { closeProjectDirHandles(handles) }()

	for index, name := range segments {
		fd, stat, err := openProjectDirAt(handles[len(handles)-1].fd, name)
		if err == nil {
			handles = append(handles, projectDirHandle{fd: fd, name: name, stat: stat})
			continue
		}
		if !errors.Is(err, syscall.ENOENT) {
			return fmt.Errorf("open existing %s: %w", name, err)
		}
		destination := len(handles) - 1
		return publishProjectSuffix(handles, destination, segments[index:], beforePublish)
	}
	// Everything already exists. The base chain still verified every component
	// with O_NOFOLLOW, including the Base==Path case.
	return nil
}

func publishProjectSuffix(handles []projectDirHandle, destination int, missing []string, beforePublish func(destFd int, name string) error) error {
	staging, err := findProjectStagingParent(handles, destination)
	if err != nil {
		return err
	}
	dest := handles[destination]
	stage, err := createProjectStage(handles[staging].fd, missing, &dest.stat)
	if err != nil {
		return err
	}
	if beforePublish != nil {
		if err := beforePublish(dest.fd, missing[0]); err != nil {
			return errors.Join(err, stage.cleanup())
		}
	}
	err = renameProjectDirNoReplace(stage.rootFd, missing[0], dest.fd, missing[0])
	if err == nil {
		return stage.removeRoot()
	}
	if cleanupErr := stage.cleanup(); cleanupErr != nil {
		// Do not retry a conflict if doing so would hide staging residue.
		return errors.Join(fmt.Errorf("publish project directory: %w", err), cleanupErr)
	}
	switch {
	case errors.Is(err, syscall.EEXIST):
		if err := verifyExistingProjectDir(dest.fd, missing[0]); err != nil {
			return err
		}
		return errProjectDirConflict
	case errors.Is(err, syscall.EXDEV),
		errors.Is(err, syscall.ENOSYS),
		errors.Is(err, syscall.EINVAL),
		errors.Is(err, syscall.EOPNOTSUPP):
		// Never fall back to a regular rename: without RENAME_NOREPLACE the
		// publication could replace an unverified existing name.
		return fmt.Errorf("atomic no-replace publish is unsupported or crosses mounts: %w", err)
	default:
		return fmt.Errorf("publish project directory: %w", err)
	}
}

// findProjectStagingParent picks the nearest ancestor either owned by root or
// by the loop's effective uid with a private/sticky mode, on the same mount as
// the publication parent. Device numbers alone cannot distinguish bind mounts.
func findProjectStagingParent(handles []projectDirHandle, destination int) (int, error) {
	euid := os.Geteuid()
	if projectDirStagingParentSafe(&handles[destination].stat, euid) {
		return destination, nil
	}
	mountID, err := projectDirMountID(handles[destination].fd)
	if err != nil {
		return -1, err
	}
	for i := destination - 1; i >= 0; i-- {
		if !projectDirStagingParentSafe(&handles[i].stat, euid) {
			continue
		}
		candidateID, err := projectDirMountID(handles[i].fd)
		if err != nil {
			return -1, err
		}
		if candidateID == mountID {
			return i, nil
		}
	}
	return -1, errors.New("no protected staging ancestor on the destination mount")
}

func projectDirMountID(fd int) (uint64, error) {
	info, err := os.ReadFile("/proc/self/fdinfo/" + strconv.Itoa(fd))
	if err != nil {
		return 0, fmt.Errorf("read mount ID for directory fd %d: %w", fd, err)
	}
	for line := range strings.SplitSeq(string(info), "\n") {
		if value, ok := strings.CutPrefix(line, "mnt_id:"); ok {
			id, err := strconv.ParseUint(strings.TrimSpace(value), 10, 64)
			if err != nil {
				return 0, fmt.Errorf("parse mount ID for directory fd %d: %w", fd, err)
			}
			return id, nil
		}
	}
	return 0, fmt.Errorf("mount ID missing for directory fd %d", fd)
}

func projectDirStagingParentSafe(stat *syscall.Stat_t, euid int) bool {
	trustedOwner := int(stat.Uid) == 0 || int(stat.Uid) == euid
	return trustedOwner && (stat.Mode&0o022 == 0 || stat.Mode&syscall.S_ISVTX != 0)
}

// ValidateDockerReopenSources checks the bind sources Docker will reopen by
// name at container start. Only sources affected by the placeholder expansion
// are passed in. Every component must be a real directory and every parent
// edge must prevent ordinary non-root writers from replacing the next name:
// the parent is root-owned (or the loop's euid) and not group/other writable,
// or a root-owned sticky parent with a trusted child. The source leaf itself
// may be runner-owned when its parent protects the name.
func ValidateDockerReopenSources(sources []string) error {
	euid := os.Geteuid()
	for _, source := range sources {
		if err := validateDockerReopenSource(source, euid); err != nil {
			return fmt.Errorf("validate docker volume source %s: %w", source, err)
		}
	}
	return nil
}

func validateDockerReopenSource(source string, euid int) error {
	if !path.IsAbs(source) || path.Clean(source) != source {
		return fmt.Errorf("source path must be an absolute clean path")
	}
	handles, err := openAbsoluteDirectoryChain(source)
	if err != nil {
		return err
	}
	defer func() { closeProjectDirHandles(handles) }()
	for i := 1; i < len(handles); i++ {
		if !dockerVolumeEdgeSafe(&handles[i-1].stat, &handles[i].stat, euid) {
			return fmt.Errorf("directory %q is not protected from non-root replacement; parent %q must be root-owned and not group/other writable, or a root-owned sticky parent with a trusted child", handles[i].name, handles[i-1].name)
		}
	}
	return nil
}

func dockerVolumeEdgeSafe(parent, child *syscall.Stat_t, euid int) bool {
	trustedOwner := int(parent.Uid) == 0 || int(parent.Uid) == euid
	if trustedOwner && parent.Mode&0o022 == 0 {
		return true
	}
	if int(parent.Uid) == 0 && parent.Mode&syscall.S_ISVTX != 0 {
		return int(child.Uid) == 0 || int(child.Uid) == euid
	}
	return false
}

func openAbsoluteDirectoryChain(value string) ([]projectDirHandle, error) {
	if !path.IsAbs(value) || path.Clean(value) != value {
		return nil, fmt.Errorf("path %q must be an absolute clean path", value)
	}
	fd, stat, err := openProjectDir("/")
	if err != nil {
		return nil, fmt.Errorf("open /: %w", err)
	}
	handles := []projectDirHandle{{fd: fd, name: "/", stat: stat}}
	for _, name := range strings.Split(strings.TrimPrefix(value, "/"), "/") {
		if name == "" {
			continue
		}
		child, childStat, err := openProjectDirAt(handles[len(handles)-1].fd, name)
		if err != nil {
			closeProjectDirHandles(handles)
			return nil, fmt.Errorf("component %q: %w", name, err)
		}
		handles = append(handles, projectDirHandle{fd: child, name: name, stat: childStat})
	}
	return handles, nil
}

func openProjectDir(name string) (int, syscall.Stat_t, error) {
	fd, err := syscall.Open(name, projectDirOpenFlags, 0)
	if err != nil {
		return -1, syscall.Stat_t{}, err
	}
	var stat syscall.Stat_t
	if err := syscall.Fstat(fd, &stat); err != nil {
		syscall.Close(fd)
		return -1, syscall.Stat_t{}, err
	}
	return fd, stat, nil
}

func openProjectDirAt(dirfd int, name string) (int, syscall.Stat_t, error) {
	fd, err := syscall.Openat(dirfd, name, projectDirOpenFlags, 0)
	if err != nil {
		return -1, syscall.Stat_t{}, err
	}
	var stat syscall.Stat_t
	if err := syscall.Fstat(fd, &stat); err != nil {
		syscall.Close(fd)
		return -1, syscall.Stat_t{}, err
	}
	return fd, stat, nil
}

func closeProjectDirHandles(handles []projectDirHandle) {
	for _, handle := range handles {
		if handle.fd >= 0 {
			syscall.Close(handle.fd)
		}
	}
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

func createProjectStage(parentFd int, names []string, metadata *syscall.Stat_t) (*projectStage, error) {
	stageName, rootFd, err := createProjectStageRoot(parentFd)
	if err != nil {
		return nil, err
	}
	stage := &projectStage{parentFd: parentFd, name: stageName, rootFd: rootFd, names: names}
	current := rootFd
	fail := func(err error) (*projectStage, error) {
		if current != rootFd {
			syscall.Close(current)
		}
		return nil, errors.Join(err, stage.cleanup())
	}
	for _, name := range names {
		if err := syscall.Mkdirat(current, name, projectDirStageMode); err != nil {
			return fail(fmt.Errorf("stage %s: %w", name, err))
		}
		stage.built++
		child, _, err := openProjectDirAt(current, name)
		if err != nil {
			return fail(fmt.Errorf("open staged %s: %w", name, err))
		}
		if err := initializeProjectDir(child, metadata); err != nil {
			syscall.Close(child)
			return fail(fmt.Errorf("initialize staged %s: %w", name, err))
		}
		if current != rootFd {
			syscall.Close(current)
		}
		current = child
	}
	if current != rootFd {
		syscall.Close(current)
	}
	return stage, nil
}

func createProjectStageRoot(parentFd int) (string, int, error) {
	for attempt := 0; attempt < projectDirMaxStageNames; attempt++ {
		name := ".gha-runner-tui-stage-" + strconv.Itoa(os.Getpid()) + "-" +
			strconv.FormatUint(projectDirStageCounter.Add(1), 10) + "-" +
			strconv.FormatUint(uint64(rand.Uint32()), 10)
		err := syscall.Mkdirat(parentFd, name, projectDirStageMode)
		if errors.Is(err, syscall.EEXIST) {
			continue
		}
		if err != nil {
			return "", -1, fmt.Errorf("create private staging directory: %w", err)
		}
		fd, stat, err := openProjectDirAt(parentFd, name)
		if err != nil {
			return "", -1, errors.Join(fmt.Errorf("open private staging directory: %w", err), removeProjectStageRoot(parentFd, name))
		}
		if int(stat.Uid) != os.Geteuid() || stat.Mode&0o077 != 0 {
			syscall.Close(fd)
			return "", -1, errors.Join(errors.New("private staging directory ownership or mode changed"), removeProjectStageRoot(parentFd, name))
		}
		return name, fd, nil
	}
	return "", -1, errors.New("could not reserve a private staging directory name")
}

func initializeProjectDir(fd int, parent *syscall.Stat_t) error {
	if err := syscall.Fchown(fd, int(parent.Uid), int(parent.Gid)); err != nil {
		return fmt.Errorf("chown new directory: %w", err)
	}
	if err := syscall.Fchmod(fd, uint32(parent.Mode)&0o777); err != nil {
		return fmt.Errorf("chmod new directory: %w", err)
	}
	return nil
}

func verifyExistingProjectDir(parentFd int, name string) error {
	fd, _, err := openProjectDirAt(parentFd, name)
	if err != nil {
		return fmt.Errorf("reopen existing %s: %w", name, err)
	}
	syscall.Close(fd)
	return nil
}

func (s *projectStage) cleanup() error {
	for depth := s.built - 1; depth >= 0; depth-- {
		fds, err := openProjectStagePrefix(s.rootFd, s.names, depth)
		if err != nil {
			continue
		}
		parentFd := s.rootFd
		if len(fds) > 0 {
			parentFd = fds[len(fds)-1]
		}
		_ = removeProjectDirAt(parentFd, s.names[depth])
		for _, fd := range fds {
			syscall.Close(fd)
		}
	}
	// If an inner removal left residue, removing the stage root also fails.
	return s.removeRoot()
}

func (s *projectStage) removeRoot() error {
	syscall.Close(s.rootFd)
	return removeProjectStageRoot(s.parentFd, s.name)
}

func removeProjectStageRoot(parentFd int, name string) error {
	if err := removeProjectDirAt(parentFd, name); err != nil && !errors.Is(err, syscall.ENOENT) {
		return fmt.Errorf("remove private staging directory %q: %w", name, err)
	}
	return nil
}

// openProjectStagePrefix opens the first depth staged directory names below
// root and returns the opened child fds (the deepest last).
func openProjectStagePrefix(root int, names []string, depth int) ([]int, error) {
	fds := make([]int, 0, depth)
	parent := root
	for i := 0; i < depth; i++ {
		child, _, err := openProjectDirAt(parent, names[i])
		if err != nil {
			for _, fd := range fds {
				syscall.Close(fd)
			}
			return nil, err
		}
		fds = append(fds, child)
		parent = child
	}
	return fds, nil
}

func removeProjectDirAt(dirfd int, name string) error {
	ptr, err := syscall.BytePtrFromString(name)
	if err != nil {
		return err
	}
	_, _, errno := syscall.Syscall6(syscall.SYS_UNLINKAT, uintptr(dirfd), uintptr(unsafe.Pointer(ptr)), uintptr(projectDirRemoveDir), 0, 0, 0)
	if errno != 0 {
		return errno
	}
	return nil
}

func renameProjectDirNoReplace(oldDirFd int, oldName string, newDirFd int, newName string) error {
	if !projectDirRenameSupported {
		return syscall.ENOSYS
	}
	oldPtr, err := syscall.BytePtrFromString(oldName)
	if err != nil {
		return err
	}
	newPtr, err := syscall.BytePtrFromString(newName)
	if err != nil {
		return err
	}
	for {
		_, _, errno := syscall.Syscall6(projectDirRenameTrap,
			uintptr(oldDirFd), uintptr(unsafe.Pointer(oldPtr)),
			uintptr(newDirFd), uintptr(unsafe.Pointer(newPtr)),
			uintptr(projectDirRenameFlags), 0)
		switch errno {
		case 0:
			return nil
		case syscall.EINTR:
			continue
		default:
			return errno
		}
	}
}
