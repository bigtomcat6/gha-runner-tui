//go:build linux

package loop

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"gha-runner-tui/internal/state"
)

func TestCycleExpandsRepoPlaceholderAndPreparesDirectories(t *testing.T) {
	f := &cycleHTTP{jobs: true}
	srv := cycleServer(t, f)
	defer srv.Close()
	p := loopProfile(t)
	hostRoot := t.TempDir()
	if err := os.Chmod(hostRoot, 0o755); err != nil {
		t.Fatal(err)
	}
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
	// The host source itself contains {repo}, so its base must have one fixed
	// segment: the temp directory root. Both the volume directory and the env
	// directories below it are prepared in order.
	p.Docker.Volumes = []string{filepath.Join(hostRoot, "{repo}", "ci") + ":/home/runner/ci"}
	p.Runner.Workdir = "/home/runner/ci/work/{repo}"
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}

	paths := writeRepoPlaceholderProfile(t, p)
	var gotVolumes []string
	var gotEnv map[string]string
	s := cycleSupervisor(t, srv, repoExpansionCycleRunner(t, &p, func(args []string) {
		gotVolumes, gotEnv, _ = parseRunSpecArgs(t, args)
	}))
	s.ProfilePath = paths
	s.HostPolicyPath = filepath.Join(t.TempDir(), "host-policy.json")
	s.Now = func() time.Time { return time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC) }

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	s.Sleep = func(ctx context.Context, _ time.Duration) error {
		cancel()
		return ctx.Err()
	}
	if err := s.Run(ctx); err != nil {
		t.Fatal(err)
	}

	if gotEnv["TMPDIR"] != "/home/runner/ci/tmp/app" || gotEnv["RUNNER_WORKDIR"] != "/home/runner/ci/work/app" {
		t.Fatalf("expanded env = %v", gotEnv)
	}
	wantVolume := filepath.Join(hostRoot, "app", "ci") + ":/home/runner/ci"
	if !reflect.DeepEqual(gotVolumes, []string{wantVolume}) {
		t.Fatalf("volumes = %v, want %v", gotVolumes, wantVolume)
	}
	for _, dir := range []string{
		filepath.Join(hostRoot, "app", "ci"),
		filepath.Join(hostRoot, "app", "ci", "tmp", "app"),
		filepath.Join(hostRoot, "app", "ci", "work", "app"),
	} {
		info, err := os.Lstat(dir)
		if err != nil || !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
			t.Fatalf("project directory %s: info=%v err=%v", dir, info, err)
		}
	}
	if s.restartCount != 1 || f.posts.Load() != 1 {
		t.Fatalf("attempts=%d registrations=%d", s.restartCount, f.posts.Load())
	}
}

func TestRunRejectsUnsafeDockerSourceBeforeRegistration(t *testing.T) {
	f := &cycleHTTP{jobs: true}
	srv := cycleServer(t, f)
	defer srv.Close()
	p := loopProfile(t)
	root := t.TempDir()
	shared := filepath.Join(root, "shared")
	if err := os.Mkdir(shared, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(shared, 0o777); err != nil {
		t.Fatal(err)
	}
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
	p.Docker.Volumes = []string{filepath.Join(shared, "{repo}") + ":/home/runner/ci"}
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}

	paths := writeRepoPlaceholderProfile(t, p)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	runs := 0
	s := cycleSupervisor(t, srv, loopRunnerFunc(func(_ context.Context, _ string, args ...string) ([]byte, error) {
		switch args[2] {
		case "ps":
			return nil, nil
		case "run":
			runs++
			t.Error("must not call RunDetached for an unsafe docker source")
			return nil, nil
		default:
			return nil, fmt.Errorf("unexpected docker command: %v", args)
		}
	}))
	s.ProfilePath = paths
	s.HostPolicyPath = filepath.Join(t.TempDir(), "host-policy.json")
	s.TryLock = func() (func() error, bool, error) { return func() error { return nil }, true, nil }

	var lastError string
	s.Sleep = func(_ context.Context, _ time.Duration) error {
		got, err := state.LoadLoopState(p.Loop.StateFile)
		if err != nil {
			t.Fatal(err)
		}
		if got.LastError != nil {
			lastError = *got.LastError
		}
		cancel()
		return context.Canceled
	}
	if err := s.Run(ctx); err != nil {
		t.Fatal(err)
	}

	wantSource := filepath.Join(shared, "app")
	if !strings.Contains(lastError, "validate docker volume source") || !strings.Contains(lastError, wantSource) {
		t.Fatalf("last_error = %q, want unsafe source rejection for %s", lastError, wantSource)
	}
	if runs != 0 || f.posts.Load() != 0 || s.restartCount != 0 {
		t.Fatalf("runs=%d registrations=%d attempts=%d", runs, f.posts.Load(), s.restartCount)
	}
}
