package config

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
)

func TestPrepareProjectDirectoriesCreatesEachSegmentAndInherits(t *testing.T) {
	t.Parallel()
	base := filepath.Join(t.TempDir(), "base")
	if err := os.Mkdir(base, 0o750); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(base, 0o750); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(base, "tmp", "model-router")

	if err := PrepareProjectDirectories([]ProjectDirectory{{Base: base, Path: target}}); err != nil {
		t.Fatalf("PrepareProjectDirectories returned error: %v", err)
	}
	baseInfo, err := os.Lstat(base)
	if err != nil {
		t.Fatal(err)
	}
	baseStat, ok := baseInfo.Sys().(*syscall.Stat_t)
	if !ok {
		t.Fatal("base stat is not syscall.Stat_t")
	}
	for _, dir := range []string{filepath.Join(base, "tmp"), target} {
		info, err := os.Lstat(dir)
		if err != nil {
			t.Fatalf("Lstat %s: %v", dir, err)
		}
		stat, ok := info.Sys().(*syscall.Stat_t)
		if !ok {
			t.Fatalf("stat for %s is not syscall.Stat_t", dir)
		}
		if info.Mode().Perm() != 0o750 {
			t.Errorf("%s mode = %o, want 750", dir, info.Mode().Perm())
		}
		if stat.Uid != baseStat.Uid || stat.Gid != baseStat.Gid {
			t.Errorf("%s owner = %d:%d, want %d:%d", dir, stat.Uid, stat.Gid, baseStat.Uid, baseStat.Gid)
		}
	}
}

func TestPrepareProjectDirectoriesLeavesExistingDirectoriesAlone(t *testing.T) {
	t.Parallel()
	base := filepath.Join(t.TempDir(), "base")
	if err := os.Mkdir(base, 0o755); err != nil {
		t.Fatal(err)
	}
	existing := filepath.Join(base, "existing")
	if err := os.Mkdir(existing, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(existing, 0o705); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(existing, "model-router")

	if err := PrepareProjectDirectories([]ProjectDirectory{{Base: base, Path: target}}); err != nil {
		t.Fatalf("PrepareProjectDirectories returned error: %v", err)
	}
	existingInfo, err := os.Lstat(existing)
	if err != nil {
		t.Fatal(err)
	}
	if existingInfo.Mode().Perm() != 0o705 {
		// An existing directory is never chowned or chmodded.
		t.Fatalf("existing mode = %o, want 705", existingInfo.Mode().Perm())
	}
	newInfo, err := os.Lstat(target)
	if err != nil {
		t.Fatal(err)
	}
	if newInfo.Mode().Perm() != 0o705 {
		t.Fatalf("new directory mode = %o, want inherited 705", newInfo.Mode().Perm())
	}
}

func TestPrepareProjectDirectoriesRejectsSymlinkSegments(t *testing.T) {
	t.Parallel()
	for _, outside := range []bool{false, true} {
		t.Run(map[bool]string{false: "inside", true: "outside"}[outside], func(t *testing.T) {
			root := t.TempDir()
			base := filepath.Join(root, "base")
			if err := os.Mkdir(base, 0o755); err != nil {
				t.Fatal(err)
			}
			var linkTarget string
			if outside {
				linkTarget = filepath.Join(root, "outside")
				if err := os.Mkdir(linkTarget, 0o755); err != nil {
					t.Fatal(err)
				}
			} else {
				linkTarget = filepath.Join(base, "inside")
				if err := os.Mkdir(linkTarget, 0o755); err != nil {
					t.Fatal(err)
				}
			}
			if err := os.Symlink(linkTarget, filepath.Join(base, "link")); err != nil {
				t.Fatal(err)
			}
			target := filepath.Join(base, "link", "model-router")

			err := PrepareProjectDirectories([]ProjectDirectory{{Base: base, Path: target}})
			if err == nil {
				t.Fatal("expected symlink segment rejection")
			}
			if !errors.Is(err, syscall.ELOOP) {
				t.Logf("symlink error (not ELOOP): %v", err)
			}
			if _, statErr := os.Lstat(filepath.Join(linkTarget, "model-router")); !errors.Is(statErr, os.ErrNotExist) {
				t.Fatalf("directory was created through a symlink: %v", statErr)
			}
			// The symlink itself must stay untouched.
			info, statErr := os.Lstat(filepath.Join(base, "link"))
			if statErr != nil || info.Mode()&os.ModeSymlink == 0 {
				t.Fatalf("symlink changed: %v %v", info, statErr)
			}
		})
	}
}

func TestPrepareProjectDirectoriesRejectsRegularFileSegment(t *testing.T) {
	t.Parallel()
	base := filepath.Join(t.TempDir(), "base")
	if err := os.Mkdir(base, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(base, "file"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	err := PrepareProjectDirectories([]ProjectDirectory{{Base: base, Path: filepath.Join(base, "file", "model-router")}})
	if err == nil {
		t.Fatal("expected regular-file segment rejection")
	}
	if !errors.Is(err, syscall.ENOTDIR) {
		t.Logf("regular-file error (not ENOTDIR): %v", err)
	}
}

func TestPrepareProjectDirectoriesRejectsMissingOrSymlinkBase(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	missing := filepath.Join(root, "missing")
	err := PrepareProjectDirectories([]ProjectDirectory{{Base: missing, Path: filepath.Join(missing, "model-router")}})
	if err == nil || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing base error = %v", err)
	}

	real := filepath.Join(root, "real")
	if err := os.Mkdir(real, 0o755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(root, "link")
	if err := os.Symlink(real, link); err != nil {
		t.Fatal(err)
	}
	err = PrepareProjectDirectories([]ProjectDirectory{{Base: link, Path: filepath.Join(link, "model-router")}})
	if err == nil {
		t.Fatal("expected symlink base rejection")
	}
	if _, statErr := os.Lstat(filepath.Join(real, "model-router")); !errors.Is(statErr, os.ErrNotExist) {
		t.Fatalf("directory was created through a symlink base: %v", statErr)
	}
}

func TestPrepareProjectDirectoriesNoopWithoutDirectories(t *testing.T) {
	t.Parallel()
	if err := PrepareProjectDirectories(nil); err != nil {
		t.Fatalf("nil directories: %v", err)
	}
}

func TestPrepareProjectDirectoriesWalksEveryBaseComponent(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	real := filepath.Join(root, "real")
	base := filepath.Join(real, "base")
	if err := os.MkdirAll(base, 0o755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(root, "link")
	if err := os.Symlink(real, link); err != nil {
		t.Fatal(err)
	}
	// The final component exists and is a directory, but an ancestor of the
	// authored base is a symlink; opening the base as one path would follow it.
	linkedBase := filepath.Join(link, "base")
	target := filepath.Join(linkedBase, "model-router")
	err := PrepareProjectDirectories([]ProjectDirectory{{Base: linkedBase, Path: target}})
	if err == nil || !isSymlinkOpenError(err) {
		t.Fatalf("symlink ancestor error = %v, want a no-follow rejection", err)
	}
	if _, statErr := os.Lstat(filepath.Join(base, "model-router")); !errors.Is(statErr, os.ErrNotExist) {
		t.Fatalf("directory was created through a symlink ancestor: %v", statErr)
	}
}

func TestPrepareProjectDirectoriesValidatesBaseEqualsPath(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	existing := filepath.Join(root, "existing")
	if err := os.Mkdir(existing, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := PrepareProjectDirectories([]ProjectDirectory{{Base: existing, Path: existing}}); err != nil {
		t.Fatalf("existing Base==Path: %v", err)
	}

	missing := filepath.Join(root, "missing")
	err := PrepareProjectDirectories([]ProjectDirectory{{Base: missing, Path: missing}})
	if err == nil || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing Base==Path error = %v, want not-exist", err)
	}

	link := filepath.Join(root, "link")
	if err := os.Symlink(existing, link); err != nil {
		t.Fatal(err)
	}
	err = PrepareProjectDirectories([]ProjectDirectory{{Base: link, Path: link}})
	if err == nil || !isSymlinkOpenError(err) {
		t.Fatalf("symlink Base==Path error = %v, want a no-follow rejection", err)
	}
}

func TestPrepareProjectDirectoriesRejectsUncleanPaths(t *testing.T) {
	t.Parallel()
	base := t.TempDir()
	cases := []ProjectDirectory{
		{Base: base, Path: base + "//model-router"},
		{Base: base, Path: base + "/./model-router"},
		{Base: base + "/.", Path: base + "/model-router"},
	}
	for _, dir := range cases {
		if err := PrepareProjectDirectories([]ProjectDirectory{dir}); err == nil || !strings.Contains(err.Error(), "clean") {
			t.Fatalf("unclean path %+v must be rejected, got %v", dir, err)
		}
	}
}

func TestPrepareProjectDirectoriesConflictReopensWinnerWithoutMutation(t *testing.T) {
	root := t.TempDir()
	base := filepath.Join(root, "base")
	if err := os.Mkdir(base, 0o755); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(base, "a", "b")
	hook := func(destFd int, name string) error {
		if name != "a" {
			return nil
		}
		winner := filepath.Join(base, name)
		if err := os.Mkdir(winner, 0o711); err != nil {
			return err
		}
		return os.Chmod(winner, 0o711)
	}
	if err := prepareProjectDirectoryWithHook(ProjectDirectory{Base: base, Path: target}, hook); err != nil {
		t.Fatalf("prepare with conflict: %v", err)
	}
	winnerInfo, err := os.Lstat(filepath.Join(base, "a"))
	if err != nil {
		t.Fatal(err)
	}
	if winnerInfo.Mode().Perm() != 0o711 {
		t.Fatalf("existing winner mode changed to %o", winnerInfo.Mode().Perm())
	}
	childInfo, err := os.Lstat(target)
	if err != nil {
		t.Fatalf("missing descendant after conflict: %v", err)
	}
	if childInfo.Mode().Perm() != 0o711 {
		t.Fatalf("new descendant mode = %o, want inherited 711", childInfo.Mode().Perm())
	}
	entries, err := os.ReadDir(base)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 1 || entries[0].Name() != "a" {
		t.Fatalf("private staging residue in base: %v", entries)
	}
}

func TestPrepareProjectDirectoriesConflictWithSymlinkFailsClosed(t *testing.T) {
	root := t.TempDir()
	base := filepath.Join(root, "base")
	if err := os.Mkdir(base, 0o755); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(base, "a", "b")
	outside := filepath.Join(root, "outside")
	hook := func(destFd int, name string) error {
		if name != "a" {
			return nil
		}
		return os.Symlink(outside, filepath.Join(base, name))
	}
	err := prepareProjectDirectoryWithHook(ProjectDirectory{Base: base, Path: target}, hook)
	if err == nil || !isSymlinkOpenError(err) {
		t.Fatalf("conflicting symlink error = %v, want a no-follow rejection", err)
	}
	linkInfo, statErr := os.Lstat(filepath.Join(base, "a"))
	if statErr != nil || linkInfo.Mode()&os.ModeSymlink == 0 {
		t.Fatalf("conflicting symlink was removed or changed: %v %v", linkInfo, statErr)
	}
	if _, statErr := os.Lstat(outside); !errors.Is(statErr, os.ErrNotExist) {
		t.Fatalf("symlink target was modified: %v", statErr)
	}
}

func TestPrepareProjectDirectoriesFailureBeforePublishLeavesNothing(t *testing.T) {
	root := t.TempDir()
	base := filepath.Join(root, "base")
	if err := os.Mkdir(base, 0o755); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(base, "a", "b")
	hook := func(destFd int, name string) error {
		return errors.New("stop before publish")
	}
	err := prepareProjectDirectoryWithHook(ProjectDirectory{Base: base, Path: target}, hook)
	if err == nil || !strings.Contains(err.Error(), "stop before publish") {
		t.Fatalf("error = %v", err)
	}
	entries, readErr := os.ReadDir(base)
	if readErr != nil {
		t.Fatal(readErr)
	}
	if len(entries) != 0 {
		t.Fatalf("failed preparation published entries: %v", entries)
	}
}

func TestPrepareProjectDirectoriesReportsStageCleanupFailure(t *testing.T) {
	base := t.TempDir()
	target := filepath.Join(base, "model-router")
	stop := errors.New("stop before publish")
	hook := func(destFd int, name string) error {
		entries, err := os.ReadDir(base)
		if err != nil {
			t.Fatal(err)
		}
		if len(entries) != 1 {
			t.Fatalf("expected only the staging directory, got %v", entries)
		}
		if err := os.WriteFile(filepath.Join(base, entries[0].Name(), "keep"), nil, 0o600); err != nil {
			t.Fatal(err)
		}
		return stop
	}
	err := prepareProjectDirectoryWithHook(ProjectDirectory{Base: base, Path: target}, hook)
	if !errors.Is(err, stop) || !errors.Is(err, syscall.ENOTEMPTY) {
		t.Fatalf("expected both preparation and staging cleanup errors, got %v", err)
	}
	if _, err := os.Lstat(target); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("failed preparation published target: %v", err)
	}
}

func TestPrepareProjectDirectoriesStagesInProtectedParent(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	base := filepath.Join(root, "shared")
	if err := os.Mkdir(base, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(base, 0o777); err != nil {
		t.Fatal(err)
	}
	target := filepath.Join(base, "model-router")
	if err := PrepareProjectDirectories([]ProjectDirectory{{Base: base, Path: target}}); err != nil {
		t.Fatal(err)
	}
	if info, err := os.Stat(target); err != nil || info.Mode().Perm() != 0o777 {
		t.Fatalf("project directory did not inherit shared parent's mode: %v %v", info, err)
	}
	if entries, err := os.ReadDir(root); err != nil || len(entries) != 1 || entries[0].Name() != "shared" {
		t.Fatalf("protected parent contains staging residue: %v %v", entries, err)
	}
}

func TestProjectStagingParentRejectsSameDeviceDifferentMount(t *testing.T) {
	t.Parallel()
	mountinfo, err := os.ReadFile("/proc/self/mountinfo")
	if err != nil || !strings.Contains(string(mountinfo), " /proc/bus ") {
		t.Skip("requires a separate /proc/bus mount, as in a default Docker container")
	}
	handles, err := openAbsoluteDirectoryChain("/proc/bus")
	if err != nil {
		t.Fatal(err)
	}
	defer closeProjectDirHandles(handles)
	destination := len(handles) - 1
	if handles[destination].stat.Dev != handles[destination-1].stat.Dev {
		t.Skip("requires /proc and /proc/bus to share a device number")
	}
	// Use real mount fds but model a runner-owned mount root without changing procfs.
	handles[destination].stat.Uid = uint32(os.Geteuid()) + 1
	if got, err := findProjectStagingParent(handles, destination); got != -1 || err == nil || !strings.Contains(err.Error(), "no protected staging ancestor") {
		t.Fatalf("expected no protected staging ancestor on the mount, got index %d, error %v", got, err)
	}
}

func TestProjectDirStagingParentSafe(t *testing.T) {
	t.Parallel()
	euid := os.Geteuid()
	tests := []struct {
		name string
		stat syscall.Stat_t
		safe bool
	}{
		{name: "trusted owner private", stat: syscall.Stat_t{Uid: uint32(euid), Mode: 0o750}, safe: true},
		{name: "trusted owner group writable", stat: syscall.Stat_t{Uid: uint32(euid), Mode: 0o770}, safe: false},
		{name: "root private", stat: syscall.Stat_t{Uid: 0, Mode: 0o755}, safe: true},
		{name: "root sticky", stat: syscall.Stat_t{Uid: 0, Mode: 0o1777}, safe: true},
		{name: "root world writable", stat: syscall.Stat_t{Uid: 0, Mode: 0o777}, safe: false},
		{name: "other owner private", stat: syscall.Stat_t{Uid: uint32(euid) + 1, Mode: 0o700}, safe: false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := projectDirStagingParentSafe(&tt.stat, euid); got != tt.safe {
				t.Fatalf("safe = %v, want %v", got, tt.safe)
			}
		})
	}
}

func TestDockerVolumeEdgeSafe(t *testing.T) {
	t.Parallel()
	tests := []struct {
		name   string
		parent syscall.Stat_t
		child  syscall.Stat_t
		euid   int
		safe   bool
	}{
		{name: "root private parent allows runner leaf", parent: syscall.Stat_t{Uid: 0, Mode: 0o755}, child: syscall.Stat_t{Uid: 1001, Mode: 0o755}, euid: 0, safe: true},
		{name: "root writable parent rejects root child", parent: syscall.Stat_t{Uid: 0, Mode: 0o777}, child: syscall.Stat_t{Uid: 0, Mode: 0o755}, euid: 0, safe: false},
		{name: "root sticky parent allows root child", parent: syscall.Stat_t{Uid: 0, Mode: 0o1777}, child: syscall.Stat_t{Uid: 0, Mode: 0o755}, euid: 0, safe: true},
		{name: "root sticky parent rejects runner child", parent: syscall.Stat_t{Uid: 0, Mode: 0o1777}, child: syscall.Stat_t{Uid: 1001, Mode: 0o755}, euid: 0, safe: false},
		{name: "runner parent rejects root child", parent: syscall.Stat_t{Uid: 1001, Mode: 0o755}, child: syscall.Stat_t{Uid: 0, Mode: 0o755}, euid: 0, safe: false},
		{name: "root sticky parent allows process child in unprivileged test", parent: syscall.Stat_t{Uid: 0, Mode: 0o1777}, child: syscall.Stat_t{Uid: 1000, Mode: 0o700}, euid: 1000, safe: true},
		{name: "process parent private", parent: syscall.Stat_t{Uid: 1000, Mode: 0o750}, child: syscall.Stat_t{Uid: 1000, Mode: 0o700}, euid: 1000, safe: true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := dockerVolumeEdgeSafe(&tt.parent, &tt.child, tt.euid); got != tt.safe {
				t.Fatalf("safe = %v, want %v", got, tt.safe)
			}
		})
	}
}

func isSymlinkOpenError(err error) bool {
	return errors.Is(err, syscall.ELOOP) || errors.Is(err, syscall.ENOTDIR)
}

func TestValidateDockerReopenSources(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	safe := filepath.Join(root, "safe", "source")
	if err := os.MkdirAll(safe, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := ValidateDockerReopenSources([]string{safe}); err != nil {
		t.Fatalf("safe source rejected: %v", err)
	}

	shared := filepath.Join(root, "shared")
	if err := os.Mkdir(shared, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(shared, 0o777); err != nil {
		t.Fatal(err)
	}
	unsafe := filepath.Join(shared, "source")
	if err := os.Mkdir(unsafe, 0o755); err != nil {
		t.Fatal(err)
	}
	err := ValidateDockerReopenSources([]string{unsafe})
	if err == nil || !strings.Contains(err.Error(), "not protected") || !strings.Contains(err.Error(), "shared") {
		t.Fatalf("unsafe source error = %v", err)
	}

	real := filepath.Join(root, "real")
	if err := os.MkdirAll(filepath.Join(real, "source"), 0o755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(root, "link")
	if err := os.Symlink(real, link); err != nil {
		t.Fatal(err)
	}
	err = ValidateDockerReopenSources([]string{filepath.Join(link, "source")})
	if err == nil || !isSymlinkOpenError(err) {
		t.Fatalf("symlinked source error = %v, want a no-follow rejection", err)
	}

	if err := ValidateDockerReopenSources([]string{filepath.Join(root, "missing")}); err == nil || !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing source error = %v, want not-exist", err)
	}

	file := filepath.Join(root, "file")
	if err := os.WriteFile(file, []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := ValidateDockerReopenSources([]string{file}); err == nil || !errors.Is(err, syscall.ENOTDIR) {
		t.Fatalf("file source error = %v, want ENOTDIR", err)
	}

	if err := ValidateDockerReopenSources(nil); err != nil {
		t.Fatalf("nil sources: %v", err)
	}
}
