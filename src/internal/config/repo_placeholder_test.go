package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func repoPlaceholderProfile(repo string) Profile {
	return Profile{
		Name:    "model-router-ci-light",
		Repo:    RepoConfig{Owner: "bigtomcat6", Name: repo},
		Service: ServiceConfig{Name: "gha-model-router-ci-light.service"},
		Runner:  RunnerConfig{Ephemeral: true, NamePrefix: "model-router-ci-light", Labels: []string{"linux"}},
		Docker:  DockerProfile{Image: "runner:test", ContainerNamePrefix: "gha-model-router-ci-light"},
		Loop:    LoopConfig{StateFile: "/var/lib/gha-runner-tui/state/model-router-ci-light.json", LogDir: "/var/log/gha-runner-tui/model-router-ci-light"},
	}
}

func directorySet(dirs []ProjectDirectory) map[string]string {
	want := make(map[string]string, len(dirs))
	for _, dir := range dirs {
		want[dir.Path] = dir.Base
	}
	return want
}

func TestRepoPlaceholderExpandsSupportedFieldsWithoutMutatingProfile(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{
		"TMPDIR": "/home/runner/ci/tmp/{repo}",
		"PATH":   "/opt/{repo}/bin:/usr/bin",
		"CACHE":  "/cache/{repo}",
	}
	p.Docker.Volumes = []string{"/srv/{repo}/ci:/home/runner/ci", "/srv/cache:/cache:ro"}
	p.Runner.Workdir = "/home/runner/ci/work/{repo}"

	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if got.Env["TMPDIR"] != "/home/runner/ci/tmp/model-router" {
		t.Fatalf("TMPDIR = %q", got.Env["TMPDIR"])
	}
	if got.Env["PATH"] != "/opt/model-router/bin:/usr/bin" {
		t.Fatalf("PATH = %q", got.Env["PATH"])
	}
	if got.Env["CACHE"] != "/cache/model-router" {
		t.Fatalf("CACHE = %q", got.Env["CACHE"])
	}
	if _, ok := got.Env["RUNNER_WORKDIR"]; ok {
		t.Fatalf("expansion must not synthesize runnerEnv keys: %v", got.Env)
	}
	if len(got.Volumes) != 2 || got.Volumes[0] != "/srv/model-router/ci:/home/runner/ci" || got.Volumes[1] != "/srv/cache:/cache:ro" {
		t.Fatalf("volumes = %v", got.Volumes)
	}
	if got.Workdir != "/home/runner/ci/work/model-router" {
		t.Fatalf("workdir = %q", got.Workdir)
	}

	wantDirs := map[string]string{
		"/srv/model-router/ci":                   "/srv",
		"/srv/model-router/ci/tmp/model-router":  "/srv",
		"/srv/cache/model-router":                "/srv/cache",
		"/srv/model-router/ci/work/model-router": "/srv",
	}
	if have := directorySet(got.Directories); !equalStringMap(have, wantDirs) {
		t.Fatalf("directories = %v, want %v", have, wantDirs)
	}
	wantSources := []string{"/srv/model-router/ci", "/srv/cache"}
	if !equalStringSlice(got.DockerSources, wantSources) {
		t.Fatalf("docker sources = %v, want %v", got.DockerSources, wantSources)
	}

	// The in-memory profile must stay untouched: only the launch uses the copy.
	if p.Docker.Env["TMPDIR"] != "/home/runner/ci/tmp/{repo}" || p.Docker.Env["PATH"] != "/opt/{repo}/bin:/usr/bin" {
		t.Fatalf("profile env mutated: %v", p.Docker.Env)
	}
	if p.Docker.Volumes[0] != "/srv/{repo}/ci:/home/runner/ci" {
		t.Fatalf("profile volumes mutated: %v", p.Docker.Volumes)
	}
	if p.Runner.Workdir != "/home/runner/ci/work/{repo}" {
		t.Fatalf("profile workdir mutated: %q", p.Runner.Workdir)
	}
}

func TestRepoPlaceholderExpandsVolumeContainerPath(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Volumes = []string{"/srv/ci:/home/runner/{repo}/work"}
	p.Runner.Workdir = "work/{repo}"
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if got.Volumes[0] != "/srv/ci:/home/runner/model-router/work" {
		t.Fatalf("volume = %q", got.Volumes[0])
	}
	if got.Workdir != "work/model-router" {
		t.Fatalf("relative workdir = %q", got.Workdir)
	}
	if len(got.Directories) != 0 {
		t.Fatalf("text-only workdir must not create directories: %v", got.Directories)
	}
}

func TestRepoPlaceholderUsesLongestContainerPrefix(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
	p.Docker.Volumes = []string{"/srv/outer:/home/runner", "/srv/inner:/home/runner/ci"}
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	want := map[string]string{"/srv/inner/tmp/model-router": "/srv/inner"}
	if have := directorySet(got.Directories); !equalStringMap(have, want) {
		t.Fatalf("directories = %v, want %v", have, want)
	}
	if !equalStringSlice(got.DockerSources, []string{"/srv/inner"}) {
		t.Fatalf("docker sources = %v", got.DockerSources)
	}
}

func TestRepoPlaceholderDeduplicatesDirectories(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"CACHE": "/cache/{repo}"}
	p.Docker.Volumes = []string{"/srv/cache:/cache"}
	p.Runner.Workdir = "/cache/{repo}"
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if len(got.Directories) != 1 || got.Directories[0].Path != "/srv/cache/model-router" || got.Directories[0].Base != "/srv/cache" {
		t.Fatalf("directories = %+v", got.Directories)
	}
	if !equalStringSlice(got.DockerSources, []string{"/srv/cache"}) {
		t.Fatalf("docker sources = %v", got.DockerSources)
	}
}

func TestRepoPlaceholderRejectsOrganizationProfiles(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("ignored")
	p.Repo = RepoConfig{}
	p.Target = TargetConfig{Scope: TargetScopeOrganization, Org: "Example Org"}
	p.Runner.Environment = "swift"
	p.RunnerGroup = RunnerGroupConfig{Name: "example-org-swift", Visibility: "private"}
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
	err := p.Validate()
	if err == nil || !strings.Contains(err.Error(), "{repo}") || !strings.Contains(err.Error(), "organization") {
		t.Fatalf("expected organization placeholder rejection, got %v", err)
	}
}

func TestRepoPlaceholderRepoNameRules(t *testing.T) {
	t.Parallel()
	bad := []string{".", "..", "a b", "名字", "a:b", strings.Repeat("a", 101)}
	for _, repo := range bad {
		t.Run("reject "+repo, func(t *testing.T) {
			p := repoPlaceholderProfile(repo)
			p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
			p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci"}
			if err := p.Validate(); err == nil || !strings.Contains(err.Error(), "repo.name") {
				t.Fatalf("repo %q must be rejected, got %v", repo, err)
			}
			if repo == "a b" {
				if err := p.Validate(); !strings.Contains(err.Error(), "' '") {
					t.Fatalf("first invalid character missing from %v", err)
				}
			}
		})
	}

	for _, repo := range []string{"model-router", "v1.2_3-x", strings.Repeat("a", 100)} {
		t.Run("accept "+repo, func(t *testing.T) {
			p := repoPlaceholderProfile(repo)
			p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
			p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci"}
			if err := p.Validate(); err != nil {
				t.Fatalf("repo %q must be accepted, got %v", repo, err)
			}
		})
	}

	// Without the placeholder the repository name is not used as a path, so
	// even an unusual name must keep loading exactly as before.
	for _, repo := range bad {
		p := repoPlaceholderProfile(repo)
		if err := p.Validate(); err != nil {
			t.Fatalf("unused placeholder must not validate repo %q: %v", repo, err)
		}
	}
}

func TestRepoPlaceholderUsesEffectiveRunnerWorkdir(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	// runnerEnv overwrites docker.env.RUNNER_WORKDIR, so this literal is shadowed
	// and must not require or create a directory.
	p.Docker.Env = map[string]string{"RUNNER_WORKDIR": "/tmp/{repo}"}
	p.Runner.Workdir = ""
	if err := p.Validate(); err != nil {
		t.Fatalf("shadowed RUNNER_WORKDIR must not be treated as a directory: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if got.Env["RUNNER_WORKDIR"] != "/tmp/model-router" {
		t.Fatalf("text substitution = %q", got.Env["RUNNER_WORKDIR"])
	}
	if got.Workdir != "" || len(got.Directories) != 0 {
		t.Fatalf("workdir=%q directories=%v", got.Workdir, got.Directories)
	}
}

func TestRepoPlaceholderRejectsUnsafePaths(t *testing.T) {
	t.Parallel()
	longSegment := strings.Repeat("x", 300)
	longPath := "/home/runner/ci/" + strings.Repeat(strings.Repeat("a", 250)+"/", 17) + "{repo}"
	tests := []struct {
		name   string
		mutate func(*Profile)
		field  string
	}{
		{
			name: "env outside bind mounts",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/tmp/{repo}"}
				p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci"}
			},
			field: "docker.env.TMPDIR",
		},
		{
			name: "env with parent segment",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/../{repo}"}
				p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci"}
			},
			field: "docker.env.TMPDIR",
		},
		{
			name: "env segment over 255 bytes",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/" + longSegment + "/{repo}"}
				p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci"}
			},
			field: "docker.env.TMPDIR",
		},
		{
			name: "env path over 4095 bytes",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": longPath}
				p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci"}
			},
			field: "docker.env.TMPDIR",
		},
		{
			name: "env under named volume",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
				p.Docker.Volumes = []string{"named:/home/runner/ci"}
			},
			field: "docker.env.TMPDIR",
		},
		{
			name: "host mapped path segment over 255 bytes",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
				p.Docker.Volumes = []string{"/srv/" + longSegment + ":/home/runner/ci"}
			},
			field: "docker.env.TMPDIR",
		},
		{
			name: "volume host has no fixed prefix",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{}
				p.Docker.Volumes = []string{"/{repo}:/home/runner/ci"}
			},
			field: "docker.volumes[0]",
		},
		{
			name: "volume host placeholder shares the root segment",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{}
				p.Docker.Volumes = []string{"/x{repo}:/home/runner/ci"}
			},
			field: "docker.volumes[0]",
		},
		{
			name: "volume host is relative",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
				p.Docker.Volumes = []string{"srv/{repo}:/home/runner/ci"}
			},
			field: "docker.volumes[0]",
		},
		{
			name: "volume host is not clean",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp/{repo}"}
				p.Docker.Volumes = []string{"/srv/../{repo}:/home/runner/ci"}
			},
			field: "docker.volumes[0]",
		},
		{
			name: "volume container is not clean",
			mutate: func(p *Profile) {
				p.Docker.Env = map[string]string{}
				p.Docker.Volumes = []string{"/srv/ci:/home/runner/../{repo}"}
			},
			field: "docker.volumes[0]",
		},
		{
			name: "workdir outside bind mounts",
			mutate: func(p *Profile) {
				p.Runner.Workdir = "/tmp/{repo}"
			},
			field: "runner.workdir",
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			p := repoPlaceholderProfile("model-router")
			tt.mutate(&p)
			err := p.Validate()
			if err == nil || !strings.Contains(err.Error(), tt.field) {
				t.Fatalf("expected %s rejection, got %v", tt.field, err)
			}
		})
	}
}

func TestRepoPlaceholderLeavesTextValuesAloneAndPreservesOtherBraces(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{
		"PATH":       "/a/{repo}/bin:/usr/bin",
		"RELATIVE":   "{repo}/cache",
		"OTHER":      "{other}/{repo}",
		"UPPER_ONLY": "{REPO}",
	}
	p.Runner.Workdir = "work/{repo}"
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if got.Env["PATH"] != "/a/model-router/bin:/usr/bin" || got.Env["RELATIVE"] != "model-router/cache" {
		t.Fatalf("text values = %v", got.Env)
	}
	if got.Env["OTHER"] != "{other}/model-router" || got.Env["UPPER_ONLY"] != "{REPO}" {
		t.Fatalf("other braces must stay literal: %v", got.Env)
	}
	if len(got.Directories) != 0 {
		t.Fatalf("text-only values must not create directories: %v", got.Directories)
	}
}

func TestLoadProfileRejectsUnsafeRepoPlaceholder(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "profile.yaml")
	content := `
name: model-router-ci-light
repo:
  owner: bigtomcat6
  name: a b
service:
  name: gha-model-router-ci-light.service
runner:
  ephemeral: true
docker:
  container_name_prefix: gha-model-router-ci-light
  env:
    TMPDIR: /home/runner/ci/tmp/{repo}
loop:
  state_file: /var/lib/gha-runner-tui/state/model-router-ci-light.json
`
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := LoadProfile(path); err == nil || !strings.Contains(err.Error(), "repo.name") {
		t.Fatalf("LoadProfile must validate the placeholder path segment, got %v", err)
	}
}

func TestRepoPlaceholderIncludesAnonymousVolumesInLongestPrefix(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/cache/{repo}"}
	// The destination-only volume shadows the outer bind mount. Its host has no
	// absolute source, so the loop must reject creating that directory instead
	// of mapping it through /srv/outer.
	p.Docker.Volumes = []string{"/srv/outer:/home/runner", "/home/runner/cache"}
	err := p.Validate()
	if err == nil || !strings.Contains(err.Error(), "docker.env.TMPDIR") || !strings.Contains(err.Error(), "absolute host") {
		t.Fatalf("expected anonymous deepest mount rejection, got %v", err)
	}

	// Docker normalizes the container destination, so an unclean but valid
	// anonymous destination still shadows the outer mount.
	p = repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/{repo}"}
	p.Docker.Volumes = []string{"/srv/outer:/home/runner", "/home/runner/ci/."}
	err = p.Validate()
	if err == nil || !strings.Contains(err.Error(), "docker.env.TMPDIR") || !strings.Contains(err.Error(), "absolute host") {
		t.Fatalf("expected normalized anonymous shadow rejection, got %v", err)
	}
}

func TestRepoPlaceholderMountPrecedence(t *testing.T) {
	t.Parallel()
	const bind = "/srv/cache:/home/runner/cache"
	const outerBind = "/srv/outer:/home/runner"
	const anonymous = "/home/runner/cache/."
	tests := []struct {
		name    string
		volumes []string
		wantErr string
	}{
		{name: "normalized absolute anonymous before bind", volumes: []string{anonymous, bind}},
		{name: "normalized absolute anonymous after bind", volumes: []string{bind, anonymous}},
		{name: "unrelated relative anonymous", volumes: []string{"home/runner/cache-other", bind}},
		{name: "deeper relative anonymous", volumes: []string{outerBind, "home/runner/cache"}, wantErr: "relative anonymous"},
		{name: "equal relative anonymous", volumes: []string{bind, "home/runner/cache"}, wantErr: "relative anonymous"},
		{name: "relative anonymous alias with parent segments", volumes: []string{"../../home/runner/cache", bind}, wantErr: "relative anonymous"},
		{name: "relative anonymous ancestor can obscure bind", volumes: []string{bind, "../../../../home/runner"}, wantErr: "relative anonymous"},
		{name: "distinct explicit mounts with equal expanded destination", volumes: []string{bind, "named:/home/runner/{repo}", "/srv/other:/home/runner/model-router"}, wantErr: "duplicate"},
		{name: "distinct explicit mounts with equal normalized destination", volumes: []string{bind, "named:/home/runner/cache/."}, wantErr: "duplicate"},
		{name: "identical explicit specs are deduplicated by Docker CLI", volumes: []string{bind, bind}},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			p := repoPlaceholderProfile("model-router")
			p.Docker.Env = map[string]string{"TMPDIR": "/home/runner/cache/{repo}"}
			p.Docker.Volumes = tt.volumes
			got, err := p.ExpandRepoPlaceholder()
			if tt.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tt.wantErr) {
					t.Fatalf("expected %q error, got %v", tt.wantErr, err)
				}
				return
			}
			want := ProjectDirectory{Base: "/srv/cache", Path: "/srv/cache/model-router"}
			if err != nil || len(got.Directories) != 1 || got.Directories[0] != want || !equalStringSlice(got.DockerSources, []string{"/srv/cache"}) {
				t.Fatalf("expected directory %+v and its bind source, got %+v, %v", want, got, err)
			}
			if !equalStringSlice(got.Volumes, tt.volumes) {
				t.Fatalf("Docker volume arguments changed: %v", got.Volumes)
			}
		})
	}
}

func TestRepoPlaceholderValidatesAnonymousVolumeDestination(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"PATH": "/opt/{repo}/bin:/usr/bin"}
	p.Docker.Volumes = []string{"/home/runner/{repo}/work", "relative-{repo}"}
	if err := p.Validate(); err != nil {
		t.Fatalf("clean anonymous destination must be accepted: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if len(got.Volumes) != 2 || got.Volumes[0] != "/home/runner/model-router/work" || got.Volumes[1] != "relative-model-router" {
		t.Fatalf("volumes = %v", got.Volumes)
	}
	if len(got.Directories) != 0 || len(got.DockerSources) != 0 {
		t.Fatalf("anonymous volume must not create directories or sources: %+v", got)
	}

	p.Docker.Volumes = []string{"/home/runner/../{repo}"}
	if err := p.Validate(); err == nil || !strings.Contains(err.Error(), "docker.volumes[0]") {
		t.Fatalf("expected anonymous destination rejection, got %v", err)
	}
}

func TestRepoPlaceholderChecksDockerVolumeSyntax(t *testing.T) {
	t.Parallel()
	bad := []string{
		":/home/runner/ci",
		"/srv/ci:",
		"/srv/ci:/home/runner/ci:",
		"/srv/ci:/home/runner/ci:ro:extra",
		"/srv/ci:/home/runner/ci:ro,,z",
	}
	for _, volume := range bad {
		t.Run(volume, func(t *testing.T) {
			p := repoPlaceholderProfile("model-router")
			p.Docker.Env = map[string]string{"PATH": "/opt/{repo}/bin:/usr/bin"}
			p.Docker.Volumes = []string{volume}
			if err := p.Validate(); err == nil || !strings.Contains(err.Error(), "docker.volumes[0]") {
				t.Fatalf("volume %q must be rejected, got %v", volume, err)
			}
		})
	}

	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"PATH": "/opt/{repo}/bin:/usr/bin"}
	p.Docker.Volumes = []string{"/srv/ci:/home/runner/ci:ro", "named:/home/runner/named", "/home/runner/anonymous", "relative-anonymous"}
	if err := p.Validate(); err != nil {
		t.Fatalf("valid -v forms must be accepted: %v", err)
	}
}

func TestRepoPlaceholderValidatesFixedHostAndMappedPath(t *testing.T) {
	t.Parallel()
	hosts := []string{
		"/srv//cache",
		"/srv/../cache",
		"/srv/cache/",
	}
	for _, host := range hosts {
		t.Run(host, func(t *testing.T) {
			p := repoPlaceholderProfile("model-router")
			p.Docker.Env = map[string]string{"TMPDIR": "/cache/{repo}"}
			p.Docker.Volumes = []string{host + ":/cache"}
			if err := p.Validate(); err == nil || !strings.Contains(err.Error(), "docker.env.TMPDIR") {
				t.Fatalf("fixed host %q must be rejected, got %v", host, err)
			}
		})
	}

	// A leading space is part of the authored host path, not whitespace to trim
	// away. It is not absolute and must not be normalized into /srv/cache.
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"TMPDIR": "/cache/{repo}"}
	p.Docker.Volumes = []string{" /srv/cache:/cache"}
	if err := p.Validate(); err == nil || !strings.Contains(err.Error(), "docker.env.TMPDIR") {
		t.Fatalf("leading-space host must be rejected, got %v", err)
	}

	// The same authored host is accepted when no placeholder directory maps
	// through it: unrelated mounts keep their existing behavior.
	p = repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{"PATH": "/opt/{repo}/bin:/usr/bin"}
	p.Docker.Volumes = []string{"/srv//cache:/cache"}
	if err := p.Validate(); err != nil {
		t.Fatalf("unrelated fixed host must not be validated: %v", err)
	}
}

func TestRepoPlaceholderCollectsOnlyAffectedDockerSources(t *testing.T) {
	t.Parallel()
	p := repoPlaceholderProfile("model-router")
	p.Docker.Env = map[string]string{
		"PATH":   "/opt/{repo}/bin:/usr/bin",
		"TMPDIR": "/cache/{repo}",
	}
	p.Docker.Volumes = []string{
		"/srv/cache:/cache",
		"/srv/other:/other",
		"/srv/{repo}/ci:/home/runner/ci",
	}
	p.Runner.Workdir = "/home/runner/ci/work/{repo}"
	if err := p.Validate(); err != nil {
		t.Fatalf("Validate returned error: %v", err)
	}
	got, err := p.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	want := []string{"/srv/model-router/ci", "/srv/cache"}
	if !equalStringSlice(got.DockerSources, want) {
		t.Fatalf("docker sources = %v, want %v", got.DockerSources, want)
	}

	plain := repoPlaceholderProfile("model-router")
	plain.Docker.Volumes = []string{"/srv/cache:/cache"}
	plain.Docker.Env = map[string]string{"TMPDIR": "/home/runner/ci/tmp"}
	plainExpansion, err := plain.ExpandRepoPlaceholder()
	if err != nil {
		t.Fatalf("ExpandRepoPlaceholder returned error: %v", err)
	}
	if len(plainExpansion.Directories) != 0 || len(plainExpansion.DockerSources) != 0 {
		t.Fatalf("no-placeholder profile gained directory checks: %+v", plainExpansion)
	}
}

func equalStringMap(a, b map[string]string) bool {
	if len(a) != len(b) {
		return false
	}
	for key, value := range a {
		if b[key] != value {
			return false
		}
	}
	return true
}

func equalStringSlice(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}
