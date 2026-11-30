package config

import (
	"fmt"
	"path"
	"sort"
	"strings"
)

// RepoPlaceholder is replaced with a repository-level profile's ResolveTarget()
// repo name in docker.env values, docker.volumes entries, and runner.workdir.
// Only this exact lower-case spelling is a placeholder; other braces are literal.
const RepoPlaceholder = "{repo}"

const (
	maxRepoNameBytes    = 100
	maxPathSegmentBytes = 255
	maxPathBytes        = 4095
)

// ProjectDirectory is one host directory the loop must ensure before a launch:
// Path is walkable from Base, which must already exist as a real directory.
type ProjectDirectory struct {
	Base string
	Path string
}

// RepoExpansion is the launch-time form of a profile whose supported fields
// may contain RepoPlaceholder. The original profile is never modified.
type RepoExpansion struct {
	Env         map[string]string
	Volumes     []string
	Workdir     string
	Directories []ProjectDirectory
}

type volumeMount struct {
	host         string
	container    string
	hostOriginal string
}

// UsesRepoPlaceholder reports whether any supported field carries RepoPlaceholder.
func (p Profile) UsesRepoPlaceholder() bool {
	if strings.Contains(p.Runner.Workdir, RepoPlaceholder) {
		return true
	}
	for _, value := range p.Docker.Env {
		if strings.Contains(value, RepoPlaceholder) {
			return true
		}
	}
	for _, volume := range p.Docker.Volumes {
		if strings.Contains(volume, RepoPlaceholder) {
			return true
		}
	}
	return false
}

// ExpandRepoPlaceholder returns the launch-time copy of p with RepoPlaceholder
// replaced by the resolved repository name. A repository-scope profile must
// resolve a repo; organization-scope profiles may never carry the placeholder.
func (p Profile) ExpandRepoPlaceholder() (RepoExpansion, error) {
	target, err := p.ResolveTarget()
	if err != nil {
		return RepoExpansion{}, err
	}
	if !p.UsesRepoPlaceholder() {
		return RepoExpansion{
			Env:     cloneStringMap(p.Docker.Env),
			Volumes: append([]string(nil), p.Docker.Volumes...),
			Workdir: p.Runner.Workdir,
		}, nil
	}
	if target.Scope != TargetScopeRepository {
		return RepoExpansion{}, fmt.Errorf("target.scope organization: %s cannot be used because the job repository is unknown when the container starts", RepoPlaceholder)
	}
	if err := validateRepoPathSegment(target.Repo); err != nil {
		return RepoExpansion{}, err
	}
	return p.expandRepoPlaceholder(target.Repo)
}

func (p Profile) expandRepoPlaceholder(repo string) (RepoExpansion, error) {
	replace := func(value string) string {
		return strings.ReplaceAll(value, RepoPlaceholder, repo)
	}

	expansion := RepoExpansion{
		Env:     make(map[string]string, len(p.Docker.Env)),
		Volumes: make([]string, 0, len(p.Docker.Volumes)),
		Workdir: replace(p.Runner.Workdir),
	}

	mounts := make([]volumeMount, 0, len(p.Docker.Volumes))
	directories := make([]ProjectDirectory, 0)
	seen := make(map[string]bool)
	addDirectory := func(base, target string) {
		if seen[target] {
			return
		}
		seen[target] = true
		directories = append(directories, ProjectDirectory{Base: base, Path: target})
	}

	// Volumes are expanded first: their expanded host and container parts are
	// the mapping used for directory-shaped env and workdir values.
	for i, raw := range p.Docker.Volumes {
		expanded := replace(raw)
		expansion.Volumes = append(expansion.Volumes, expanded)
		hostOriginal, containerOriginal, ok := splitVolumeParts(raw)
		if !ok {
			continue
		}
		host := replace(hostOriginal)
		container := replace(containerOriginal)
		field := fmt.Sprintf("docker.volumes[%d]", i)
		mount := volumeMount{
			host:         host,
			container:    container,
			hostOriginal: hostOriginal,
		}
		if strings.Contains(hostOriginal, RepoPlaceholder) {
			if !path.IsAbs(host) {
				return RepoExpansion{}, fmt.Errorf("%s host path %q must be absolute after %s substitution", field, host, RepoPlaceholder)
			}
			if err := validateCleanPath(host, field+" host path"); err != nil {
				return RepoExpansion{}, err
			}
			base := fixedPrefixBeforePlaceholder(hostOriginal)
			if base == "" || base == "/" {
				return RepoExpansion{}, fmt.Errorf("%s host path %q must have at least one fixed path segment before %s", field, hostOriginal, RepoPlaceholder)
			}
			if err := validateCleanPath(base, field+" fixed host prefix"); err != nil {
				return RepoExpansion{}, err
			}
			addDirectory(base, host)
		}
		if strings.Contains(containerOriginal, RepoPlaceholder) {
			if err := validateCleanPathOnly(container, field+" container path"); err != nil {
				return RepoExpansion{}, err
			}
		}
		mounts = append(mounts, mount)
	}

	// runnerEnv overwrites these docker.env values before launch, so their
	// directory treatment follows the effective value, not the shadowed one.
	envKeys := make([]string, 0, len(p.Docker.Env))
	for key := range p.Docker.Env {
		envKeys = append(envKeys, key)
	}
	sort.Strings(envKeys)
	for _, key := range envKeys {
		raw := p.Docker.Env[key]
		expansion.Env[key] = replace(raw)
		if runnerEnvOverridesEnv(key) || !strings.Contains(raw, RepoPlaceholder) {
			continue
		}
		field := "docker.env." + key
		if isDirectoryValue(expansion.Env[key]) {
			dir, err := mapProjectDirectory(expansion.Env[key], field, mounts)
			if err != nil {
				return RepoExpansion{}, err
			}
			addDirectory(dir.Base, dir.Path)
		}
	}

	if strings.Contains(p.Runner.Workdir, RepoPlaceholder) && isDirectoryValue(expansion.Workdir) {
		dir, err := mapProjectDirectory(expansion.Workdir, "runner.workdir", mounts)
		if err != nil {
			return RepoExpansion{}, err
		}
		addDirectory(dir.Base, dir.Path)
	}

	expansion.Directories = directories
	return expansion, nil
}

// splitVolumeParts mirrors splitVolumeMount, keeping the optional third field
// (for example "ro") available to the expansion.
func splitVolumeParts(value string) (host, container string, ok bool) {
	parts := strings.SplitN(value, ":", 3)
	if len(parts) < 2 {
		return "", "", false
	}
	return strings.TrimSpace(parts[0]), strings.TrimSpace(parts[1]), true
}

func cloneStringMap(in map[string]string) map[string]string {
	if in == nil {
		return nil
	}
	out := make(map[string]string, len(in))
	for key, value := range in {
		out[key] = value
	}
	return out
}

func isDirectoryValue(value string) bool {
	return strings.HasPrefix(value, "/") && !strings.Contains(value, ":")
}

func runnerEnvOverridesEnv(key string) bool {
	switch key {
	case "RUNNER_NAME", "RUNNER_TOKEN", "REG_TOKEN", "RUNNER_REPO_URL", "REPO_URL", "RUNNER_LABELS", "RUNNER_WORKDIR", "RUNNER_EPHEMERAL":
		return true
	default:
		return false
	}
}

func validateRepoPathSegment(repo string) error {
	switch {
	case repo == "":
		return fmt.Errorf("repo.name is required to use %s", RepoPlaceholder)
	case repo == "." || repo == "..":
		return fmt.Errorf("repo.name %q cannot be used as the %s path segment", repo, RepoPlaceholder)
	}
	for _, r := range repo {
		switch {
		case r >= 'a' && r <= 'z', r >= 'A' && r <= 'Z', r >= '0' && r <= '9', r == '.', r == '_', r == '-':
		default:
			return fmt.Errorf("repo.name %q cannot be used as the %s path segment: invalid character %q", repo, RepoPlaceholder, r)
		}
	}
	if len(repo) > maxRepoNameBytes {
		return fmt.Errorf("repo.name %q cannot be used as the %s path segment: length %d exceeds %d bytes", repo, RepoPlaceholder, len(repo), maxRepoNameBytes)
	}
	return nil
}

func validateCleanPathOnly(value, field string) error {
	if value == "" {
		return fmt.Errorf("%s must not be empty", field)
	}
	if path.Clean(value) != value {
		return fmt.Errorf("%s %q must be clean: no '.', '..', '//', or trailing '/'", field, value)
	}
	return nil
}

func validateCleanPath(value, field string) error {
	if err := validateCleanPathOnly(value, field); err != nil {
		return err
	}
	if len(value) > maxPathBytes {
		return fmt.Errorf("%s %q is %d bytes; limit is %d bytes", field, value, len(value), maxPathBytes)
	}
	for _, segment := range strings.Split(strings.TrimPrefix(value, "/"), "/") {
		if len(segment) > maxPathSegmentBytes {
			return fmt.Errorf("%s %q has a %d-byte segment; limit is %d bytes", field, value, len(segment), maxPathSegmentBytes)
		}
	}
	return nil
}

func fixedPrefixBeforePlaceholder(value string) string {
	index := strings.Index(value, RepoPlaceholder)
	if index < 0 {
		return value
	}
	prefix := value[:index]
	// The base is the directory containing the segment where the placeholder
	// starts, so a placeholder attached to fixed characters (/srv/x{repo})
	// still starts from /srv rather than the nonexistent /srv/x.
	if slash := strings.LastIndex(prefix, "/"); slash >= 0 {
		prefix = prefix[:slash]
	} else {
		prefix = ""
	}
	if prefix == "" {
		return "/"
	}
	return prefix
}

func mapProjectDirectory(value, field string, mounts []volumeMount) (ProjectDirectory, error) {
	if err := validateCleanPath(value, field); err != nil {
		return ProjectDirectory{}, err
	}
	var best *volumeMount
	bestLen := -1
	for i := range mounts {
		container := mounts[i].container
		if container == "" {
			continue
		}
		if container != "/" {
			container = strings.TrimSuffix(container, "/")
		}
		matched := container == "/" && strings.HasPrefix(value, "/") ||
			container != "/" && (value == container || strings.HasPrefix(value, container+"/"))
		if matched && len(container) > bestLen {
			best = &mounts[i]
			bestLen = len(container)
		}
	}
	if best == nil {
		return ProjectDirectory{}, fmt.Errorf("%s %q is not under any docker.volumes bind mount; the loop cannot create its host directory", field, value)
	}
	if !path.IsAbs(best.host) {
		return ProjectDirectory{}, fmt.Errorf("%s %q maps through docker volume host path %q, which is not absolute", field, value, best.host)
	}
	prefix := best.container
	if prefix != "/" {
		prefix = strings.TrimSuffix(prefix, "/")
	}
	relative := strings.TrimPrefix(value, prefix)
	relative = strings.TrimPrefix(relative, "/")
	hostPath := path.Join(best.host, relative)
	if err := validateCleanPath(hostPath, field+" host path"); err != nil {
		return ProjectDirectory{}, err
	}
	base := best.hostOriginal
	if strings.Contains(base, RepoPlaceholder) {
		// Only the fixed prefix can predate this launch; the placeholder part of
		// the backing volume is created by its own prepared directory.
		base = fixedPrefixBeforePlaceholder(base)
	}
	return ProjectDirectory{Base: base, Path: hostPath}, nil
}
