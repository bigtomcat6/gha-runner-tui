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

	"gha-runner-tui/internal/config"
	"gha-runner-tui/internal/state"

	"gopkg.in/yaml.v3"
)

const cycleServerToken = "fake-registration-token"

// writeRepoPlaceholderProfile intentionally serializes through YAML so the test
// exercises the real LoadProfile validation and not only a hand-built struct.
func writeRepoPlaceholderProfile(t *testing.T, p config.Profile) string {
	t.Helper()
	data, err := yaml.Marshal(p)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "profile.yaml")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func parseRunSpecArgs(t *testing.T, args []string) (volumes []string, env map[string]string, name string) {
	t.Helper()
	env = map[string]string{}
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-v":
			i++
			if i >= len(args) {
				t.Fatalf("missing volume value in %v", args)
			}
			volumes = append(volumes, args[i])
		case "-e":
			i++
			if i >= len(args) {
				t.Fatalf("missing env value in %v", args)
			}
			key, value, ok := strings.Cut(args[i], "=")
			if !ok {
				t.Fatalf("malformed env %q", args[i])
			}
			env[key] = value
		case "--name":
			i++
			if i >= len(args) {
				t.Fatalf("missing name value in %v", args)
			}
			name = args[i]
		}
	}
	return volumes, env, name
}

func repoExpansionCycleRunner(t *testing.T, p *config.Profile, capture func([]string)) loopRunnerFunc {
	t.Helper()
	return func(_ context.Context, _ string, args ...string) ([]byte, error) {
		switch args[2] {
		case "ps":
			return nil, nil
		case "run":
			capture(args)
			return []byte("c"), nil
		case "inspect":
			return ownedInspectJSON("c", "gha-p-20261007-000000", p.Name, "true", "exited"), nil
		case "logs":
			return []byte("safe"), nil
		case "rm":
			return nil, nil
		default:
			t.Fatalf("unexpected docker command: %v", args)
			return nil, nil
		}
	}
}

func TestCycleExpandsRepoPlaceholderInRunSpec(t *testing.T) {
	f := &cycleHTTP{jobs: true}
	srv := cycleServer(t, f)
	defer srv.Close()
	p := loopProfile(t)
	// A text-shaped PATH keeps this replacement test platform-independent. The
	// Linux test below uses the same volume mapping to create real directories.
	p.Docker.Env = map[string]string{"PATH": "/opt/{repo}/bin:/usr/bin"}
	p.Docker.Volumes = []string{"/srv/ci:/home/runner/{repo}"}
	p.Runner.Workdir = "work/{repo}"
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}

	var gotVolumes []string
	var gotEnv map[string]string
	var gotName string
	s := cycleSupervisor(t, srv, repoExpansionCycleRunner(t, &p, func(args []string) {
		gotVolumes, gotEnv, gotName = parseRunSpecArgs(t, args)
	}))
	s.Now = func() time.Time { return time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC) }
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}

	got, err := s.runCycle(context.Background(), p, settings)
	if err != nil || got.state != state.LoopSleeping {
		t.Fatalf("cycle=%+v err=%v", got, err)
	}
	if gotName != "gha-p-20261007-000000" {
		t.Fatalf("container name = %q", gotName)
	}
	if !reflect.DeepEqual(gotVolumes, []string{"/srv/ci:/home/runner/app"}) {
		t.Fatalf("volumes = %v", gotVolumes)
	}
	if gotEnv["PATH"] != "/opt/app/bin:/usr/bin" {
		t.Fatalf("PATH = %q", gotEnv["PATH"])
	}
	if gotEnv["RUNNER_WORKDIR"] != "work/app" {
		t.Fatalf("RUNNER_WORKDIR = %q", gotEnv["RUNNER_WORKDIR"])
	}
	if p.Docker.Env["PATH"] != "/opt/{repo}/bin:/usr/bin" || p.Docker.Volumes[0] != "/srv/ci:/home/runner/{repo}" || p.Runner.Workdir != "work/{repo}" {
		t.Fatalf("profile mutated: env=%v volumes=%v workdir=%q", p.Docker.Env, p.Docker.Volumes, p.Runner.Workdir)
	}
}

func TestCycleWithoutRepoPlaceholderKeepsDockerRunArgs(t *testing.T) {
	f := &cycleHTTP{jobs: true}
	srv := cycleServer(t, f)
	defer srv.Close()
	p := loopProfile(t)
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC)
	name := "gha-p-20261007-000000"
	var got []string
	s := cycleSupervisor(t, srv, loopRunnerFunc(func(_ context.Context, _ string, args ...string) ([]byte, error) {
		switch args[2] {
		case "ps":
			return nil, nil
		case "run":
			got = append([]string(nil), args...)
			return []byte("c"), nil
		case "inspect":
			return ownedInspectJSON("c", name, "p", "true", "exited"), nil
		case "logs":
			return nil, nil
		case "rm":
			return nil, nil
		default:
			t.Fatalf("unexpected docker command: %v", args)
			return nil, nil
		}
	}))
	s.Now = func() time.Time { return now }
	gotResult, err := s.runCycle(context.Background(), p, settings)
	if err != nil || gotResult.state != state.LoopSleeping {
		t.Fatalf("cycle=%+v err=%v", gotResult, err)
	}

	want := []string{
		"--host", "unix:///var/run/docker.sock",
		"run", "-d", "--sig-proxy=false", "--name", name,
		"--label", "io.gha-runner-tui.managed=true",
		"--label", "io.gha-runner-tui.profile=p",
		"--label", "io.gha-runner-tui.runner=p-20261007-000000",
		"-e", "REG_TOKEN=" + cycleServerToken,
		"-e", "REPO_URL=https://github.com/me/app",
		"-e", "RUNNER_EPHEMERAL=true",
		"-e", "RUNNER_LABELS=linux",
		"-e", "RUNNER_NAME=p-20261007-000000",
		"-e", "RUNNER_REPO_URL=https://github.com/me/app",
		"-e", "RUNNER_TOKEN=" + cycleServerToken,
		"-e", "RUNNER_WORKDIR=",
		"runner:test",
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("docker run args changed without {repo}:\n got %v\nwant %v", got, want)
	}
}

func TestRunRepoDirectoryPreparationFailureStopsBeforeRegistration(t *testing.T) {
	f := &cycleHTTP{jobs: true}
	srv := cycleServer(t, f)
	defer srv.Close()
	p := loopProfile(t)
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
	missingBase := filepath.Join(t.TempDir(), "missing-base")
	p.Docker.Volumes = []string{missingBase + ":/home/runner/ci"}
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
			t.Error("must not call RunDetached after directory preparation failure")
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

	wantPath := filepath.Join(missingBase, "tmp", "app")
	if !strings.Contains(lastError, "prepare project directory") || !strings.Contains(lastError, wantPath) {
		t.Fatalf("last_error = %q, want preparation failure for %s", lastError, wantPath)
	}
	if runs != 0 || f.posts.Load() != 0 || s.restartCount != 0 {
		t.Fatalf("runs=%d registrations=%d attempts=%d", runs, f.posts.Load(), s.restartCount)
	}
}
