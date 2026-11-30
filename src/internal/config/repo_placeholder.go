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
	// DockerSources are the actual docker -v host sources affected by this
	// expansion: expanded host placeholders and fixed mounts that cover a
	// requested placeholder directory. They are kept separate from Directories
	// because Docker reopens only these sources, while directories may be
	// deduplicated or nested below a fixed source.
	DockerSources []string
}

type volumeMount struct {
	host         string
	container    string
	hostOriginal string
	anonymous    bool
	relative     bool
}

type dockerVolumeParts struct {
	host      string
	container string
	anonymous bool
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
	explicitMounts := make(map[string]string)
	directories := make([]ProjectDirectory, 0)
	seen := make(map[string]bool)
	addDirectory := func(base, target string) {
		if seen[target] {
			return
		}
		seen[target] = true
		directories = append(directories, ProjectDirectory{Base: base, Path: target})
	}
	sources := make([]string, 0)
	seenSource := make(map[string]bool)
	addDockerSource := func(source string) {
		if source == "" || seenSource[source] {
			return
		}
		seenSource[source] = true
		sources = append(sources, source)
	}

	// Volumes are expanded first: their expanded host and container parts are
	// the mapping used for directory-shaped env and workdir values.
	for i, raw := range p.Docker.Volumes {
		expanded := replace(raw)
		expansion.Volumes = append(expansion.Volumes, expanded)
		field := fmt.Sprintf("docker.volumes[%d]", i)
		parsed, err := parseDockerVolume(raw)
		if err != nil {
			return RepoExpansion{}, fmt.Errorf("%s: %w", field, err)
		}
		host := replace(parsed.host)
		container := replace(parsed.container)
		if strings.Contains(parsed.container, RepoPlaceholder) {
			if err := validateCleanPathOnly(container, field+" container path"); err != nil {
				return RepoExpansion{}, err
			}
		}
		mount := volumeMount{
			host:         host,
			container:    path.Clean("/" + container), // relative anonymous mounts resolve from the container root
			hostOriginal: parsed.host,
			anonymous:    parsed.anonymous,
			relative:     !path.IsAbs(container),
		}
		if parsed.anonymous {
			mounts = append(mounts, mount)
			continue
		}
		if previous, ok := explicitMounts[mount.container]; ok && previous != expanded {
			return RepoExpansion{}, fmt.Errorf("%s: duplicate explicit mount destination %q", field, mount.container)
		}
		// Docker CLI deduplicates identical -v arguments before submitting them.
		explicitMounts[mount.container] = expanded
		if strings.Contains(parsed.host, RepoPlaceholder) {
			if !path.IsAbs(host) {
				return RepoExpansion{}, fmt.Errorf("%s host path %q must be absolute after %s substitution", field, host, RepoPlaceholder)
			}
			if err := validateCleanPath(host, field+" host path"); err != nil {
				return RepoExpansion{}, err
			}
			base := fixedPrefixBeforePlaceholder(parsed.host)
			if base == "" || base == "/" {
				return RepoExpansion{}, fmt.Errorf("%s host path %q must have at least one fixed path segment before %s", field, parsed.host, RepoPlaceholder)
			}
			if err := validateCleanPath(base, field+" fixed host prefix"); err != nil {
				return RepoExpansion{}, err
			}
			addDirectory(base, host)
			addDockerSource(host)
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
			dir, source, err := mapProjectDirectory(expansion.Env[key], field, mounts)
			if err != nil {
				return RepoExpansion{}, err
			}
			addDirectory(dir.Base, dir.Path)
			addDockerSource(source)
		}
	}

	if strings.Contains(p.Runner.Workdir, RepoPlaceholder) && isDirectoryValue(expansion.Workdir) {
		dir, source, err := mapProjectDirectory(expansion.Workdir, "runner.workdir", mounts)
		if err != nil {
			return RepoExpansion{}, err
		}
		addDirectory(dir.Base, dir.Path)
		addDockerSource(source)
	}

	expansion.Directories = directories
	expansion.DockerSources = sources
	return expansion, nil
}

// parseDockerVolume validates the docker -v forms the loop understands:
// container, host:container, host:container:options. It mirrors Docker's
// Linux parsing: more than two field separators, empty fields, or an empty
// option list are invalid. Host may be a named volume; only a directory
// mapping that actually needs a host path requires it to be absolute.
func parseDockerVolume(value string) (dockerVolumeParts, error) {
	parts := strings.Split(value, ":")
	switch len(parts) {
	case 1:
		container := parts[0]
		if container == "" {
			return dockerVolumeParts{}, fmt.Errorf("volume %q has an empty container path", value)
		}
		// Docker accepts a relative destination only for this anonymous-volume
		// form; bind and named-volume destinations must be absolute below.
		return dockerVolumeParts{container: container, anonymous: true}, nil
	case 2, 3:
		host := parts[0]
		container := parts[1]
		if host == "" {
			return dockerVolumeParts{}, fmt.Errorf("volume %q has an empty host or volume name", value)
		}
		if container == "" {
			return dockerVolumeParts{}, fmt.Errorf("volume %q has an empty container path", value)
		}
		if !path.IsAbs(container) {
			return dockerVolumeParts{}, fmt.Errorf("volume %q has a relative container path; docker requires an absolute path", value)
		}
		if len(parts) == 3 {
			options := parts[2]
			if options == "" {
				return dockerVolumeParts{}, fmt.Errorf("volume %q has an empty option list", value)
			}
			for _, option := range strings.Split(options, ",") {
				if option == "" {
					return dockerVolumeParts{}, fmt.Errorf("volume %q has an empty option", value)
				}
			}
		}
		return dockerVolumeParts{host: host, container: container}, nil
	default:
		return dockerVolumeParts{}, fmt.Errorf("volume %q is not a valid -v form; expected container or host:container[:options]", value)
	}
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

func mapProjectDirectory(value, field string, mounts []volumeMount) (ProjectDirectory, string, error) {
	if err := validateCleanPath(value, field); err != nil {
		return ProjectDirectory{}, "", err
	}
	var best *volumeMount
	for i := range mounts {
		mount := &mounts[i]
		container := mount.container
		if container != "/" && value != container && !strings.HasPrefix(value, container+"/") {
			continue
		}
		if mount.relative {
			// The Engine keeps relative anonymous destinations separate from
			// absolute mount keys. The runtime may stack or obscure mounts.
			return ProjectDirectory{}, "", fmt.Errorf("%s %q overlaps relative anonymous docker volume at %q; use an absolute destination", field, value, container)
		}
		// Docker skips an absolute anonymous volume when that normalized
		// destination already has an explicit mount, regardless of CLI order.
		if best == nil || len(container) > len(best.container) || (container == best.container && best.anonymous && !mount.anonymous) {
			best = mount
		}
	}
	if best == nil {
		return ProjectDirectory{}, "", fmt.Errorf("%s %q is not under any docker.volumes bind mount; the loop cannot create its host directory", field, value)
	}
	if best.anonymous || best.host == "" || !path.IsAbs(best.host) {
		return ProjectDirectory{}, "", fmt.Errorf("%s %q maps through docker volume host path %q, which does not have an absolute host source; the loop cannot create its host directory", field, value, best.host)
	}
	// Validate the fixed host path as authored, without path.Join or path.Clean
	// normalization, so a host like "/srv//cache" or "/srv/../cache" cannot be
	// silently normalized into a different mapping.
	if err := validateCleanPath(best.host, field+" volume host path"); err != nil {
		return ProjectDirectory{}, "", err
	}
	relative := strings.TrimPrefix(strings.TrimPrefix(value, best.container), "/")
	hostPath := best.host
	if relative != "" {
		if hostPath == "/" {
			hostPath += relative
		} else {
			hostPath += "/" + relative
		}
	}
	if err := validateCleanPath(hostPath, field+" host path"); err != nil {
		return ProjectDirectory{}, "", err
	}
	base := best.hostOriginal
	if strings.Contains(base, RepoPlaceholder) {
		// Only the fixed prefix can predate this launch; the placeholder part of
		// the backing volume is created by its own prepared directory.
		base = fixedPrefixBeforePlaceholder(base)
	}
	if !path.IsAbs(base) {
		return ProjectDirectory{}, "", fmt.Errorf("%s volume base %q must be absolute", field, base)
	}
	if err := validateCleanPath(base, field+" volume base"); err != nil {
		return ProjectDirectory{}, "", err
	}
	return ProjectDirectory{Base: base, Path: hostPath}, best.host, nil
}
