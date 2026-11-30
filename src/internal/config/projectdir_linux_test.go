package config

import (
	"errors"
	"os"
	"path/filepath"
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
