package loop

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"gha-runner-tui/internal/config"
	gh "gha-runner-tui/internal/github"
)

const (
	// DefaultRunClaimsDir is the host-wide claim directory shared by every loop
	// process. It sits next to the host lock and is cleared on reboot.
	DefaultRunClaimsDir = "/run/gha-runner-tui/run-claims"
	// runClaimTTL only has to cover container start plus runner registration on
	// the same host. After it lapses another loop may target the same job.
	runClaimTTL  = 120 * time.Second
	runClaimExt  = ".json"
	claimTempPfx = ".tmp-"
)

// runClaim is one per-job reservation written while the host lock is held.
type runClaim struct {
	RunID     int64  `json:"run_id"`
	Container string `json:"container"`
	// Repo is the scanned repository identity, so another loop can tell whether
	// this record belongs to a repository it actually scanned.
	Repo      string    `json:"repo"`
	ExpiresAt time.Time `json:"expires_at"`
}

func (s *Supervisor) runClaimsDir() string {
	if s.RunClaimsDir != "" {
		return s.RunClaimsDir
	}
	return DefaultRunClaimsDir
}

// sortRunCandidates orders candidates so already-started runs finish first:
// in-progress runs first, then the earliest run start, then the smallest job
// ID. A zero RunStartedAt sorts after every known start time.
func sortRunCandidates(jobs []gh.Job) {
	sort.SliceStable(jobs, func(i, j int) bool {
		a, b := jobs[i], jobs[j]
		aActive, bActive := strings.EqualFold(a.RunStatus, "in_progress"), strings.EqualFold(b.RunStatus, "in_progress")
		if aActive != bActive {
			return aActive
		}
		switch {
		case a.RunStartedAt.Equal(b.RunStartedAt):
			return a.ID < b.ID
		case a.RunStartedAt.IsZero():
			return false
		case b.RunStartedAt.IsZero():
			return true
		default:
			return a.RunStartedAt.Before(b.RunStartedAt)
		}
	})
}

// selectRunCandidate returns the highest-priority candidate without a live
// claim. Candidates arrive in priority order.
func selectRunCandidate(candidates []gh.Job, claims map[int64]bool) (gh.Job, bool) {
	for _, job := range candidates {
		if !claims[job.ID] {
			return job, true
		}
	}
	return gh.Job{}, false
}

// idleSkipCompatible reports whether this idle runner could have been handed
// the job, so the 30-minute skip only covers its own scope.
func idleSkipCompatible(selected, job gh.Job) bool {
	selectedTag := selected.RunLabel()
	if selectedTag == "" {
		return job.RunLabel() == ""
	}
	return job.RunLabel() == "" || job.RunID == selected.RunID
}

// pruneRunClaims removes reservations that can no longer be valid and returns
// the job IDs still claimed. It is called inside the host-lock critical
// section, so every read and write here is protected by that lock.
//
// Two records are stale and get deleted: an expired one, and one whose job is
// absent from the complete queue of a scanned repository (never the label
// filtered candidate set, which would drop valid claims of other loops). A
// record for a repository this loop did not scan is left untouched, and repo
// comparison is case-insensitive.
func (s *Supervisor) pruneRunClaims(watch []string, queuedIDs map[int64]bool) (map[int64]bool, error) {
	dir := s.runClaimsDir()
	entries, err := os.ReadDir(dir)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		// Unknown claim state risks a duplicate runner: fail closed.
		return nil, err
	}
	now := s.now()
	active := make(map[int64]bool)
	for _, entry := range entries {
		jobID, ok := runClaimJobID(entry.Name())
		if !ok || entry.IsDir() {
			// Not a record this loop owns; never delete foreign files.
			continue
		}
		path := filepath.Join(dir, entry.Name())
		claim, claimErr := readRunClaim(path)
		expiry := claim.ExpiresAt
		if claimErr != nil {
			if errors.Is(claimErr, os.ErrNotExist) {
				continue
			}
			// Unreadable or corrupt: trust only the file age so a bogus record
			// still expires, and keep the job blocked while it is fresh.
			info, statErr := entry.Info()
			if statErr != nil || now.Before(info.ModTime().Add(runClaimTTL)) {
				active[jobID] = true
			} else {
				_ = os.Remove(path)
			}
			continue
		}
		if expiry.IsZero() {
			if info, statErr := entry.Info(); statErr == nil {
				expiry = info.ModTime().Add(runClaimTTL)
			}
		}
		if !now.Before(expiry) {
			_ = os.Remove(path)
			continue
		}
		if claim.Repo != "" && repoScanned(claim.Repo, watch) && !queuedIDs[jobID] {
			_ = os.Remove(path)
			continue
		}
		active[jobID] = true
	}
	return active, nil
}

func readRunClaim(path string) (runClaim, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return runClaim{}, err
	}
	var claim runClaim
	if err := json.Unmarshal(data, &claim); err != nil {
		return runClaim{}, fmt.Errorf("parse run claim %s: %w", filepath.Base(path), err)
	}
	return claim, nil
}

// reserveRunClaim publishes the reservation atomically. Called immediately
// before the Docker launch while the host lock is held; a failure must stop the
// launch so no second runner can consume the same job.
func (s *Supervisor) reserveRunClaim(job gh.Job, container string, p config.Profile, watch []string) error {
	dir := s.runClaimsDir()
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	claim := runClaim{
		RunID:     job.RunID,
		Container: container,
		Repo:      runClaimRepo(job, p, watch),
		ExpiresAt: s.now().Add(runClaimTTL),
	}
	data, err := json.Marshal(claim)
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, claimTempPfx+"*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	writeErr := tmp.Chmod(0o600)
	if writeErr == nil {
		_, writeErr = tmp.Write(data)
	}
	if writeErr == nil {
		writeErr = tmp.Close()
	} else {
		_ = tmp.Close()
	}
	if writeErr != nil {
		_ = os.Remove(tmpName)
		return writeErr
	}
	path := filepath.Join(dir, strconv.FormatInt(job.ID, 10)+runClaimExt)
	if err := os.Rename(tmpName, path); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	return nil
}

// runClaimRepo resolves the repository identity stored with a reservation. The
// queue scan supplies it; the profile or sole watch entry is the fallback, and
// an empty value only disables queue-absence pruning for this record.
func runClaimRepo(job gh.Job, p config.Profile, watch []string) string {
	if job.Repository.Owner != "" && job.Repository.Name != "" {
		return job.Repository.Owner + "/" + job.Repository.Name
	}
	if target, err := p.ResolveTarget(); err == nil && target.Scope == config.TargetScopeRepository && target.Owner != "" && target.Repo != "" {
		return target.Owner + "/" + target.Repo
	}
	if len(watch) == 1 {
		return watch[0]
	}
	return ""
}

// repoScanned compares repository identities case-insensitively.
func repoScanned(repo string, watch []string) bool {
	repo = strings.TrimSpace(repo)
	for _, slug := range watch {
		if strings.EqualFold(strings.TrimSpace(slug), repo) {
			return true
		}
	}
	return false
}

func runClaimJobID(name string) (int64, bool) {
	base, ok := strings.CutSuffix(name, runClaimExt)
	if !ok || base == "" {
		return 0, false
	}
	id, err := strconv.ParseInt(base, 10, 64)
	if err != nil || id <= 0 {
		return 0, false
	}
	return id, true
}

// runTargetDiagnostic publishes only IDs, never a registration token.
func (s *Supervisor) runTargetDiagnostic(job gh.Job) {
	w := s.Stderr
	if w == nil {
		w = os.Stderr
	}
	_, _ = fmt.Fprintf(w, "run-target run=%d job=%d\n", job.RunID, job.ID)
}
