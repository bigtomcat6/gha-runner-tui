package github

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"

	"gha-runner-tui/internal/command"
	"gha-runner-tui/internal/config"
	"gha-runner-tui/internal/state"
)

var (
	ErrMissingToken      = errors.New("github token is not configured")
	errFallbackDiscovery = errors.New("github queue fallback discovery failed")
	errFallbackJobs      = errors.New("github queue fallback job observation failed")
)

type HTTPDoer interface {
	Do(req *http.Request) (*http.Response, error)
}

// APIError is a typed, body-free GitHub HTTP error. It never carries the
// response body so credentials accidentally echoed by the API cannot leak.
type APIError struct {
	Method     string
	Path       string
	StatusCode int
}

func (e *APIError) Error() string {
	return fmt.Sprintf("github api %s %s returned %d", e.Method, e.Path, e.StatusCode)
}

type Repository struct {
	Owner string
	Name  string
}

// Job is one queued workflow job. RunID, RunStatus and RunStartedAt come from
// the workflow run that owns the job, so callers can prioritise runs without
// extra API requests. RunStartedAt falls back to the run's created_at when
// run_started_at is missing, null or zero.
type Job struct {
	ID           int64
	Status       string
	Labels       []string
	RunID        int64
	RunStatus    string
	RunStartedAt time.Time
	// Repository is the repository the job was scanned from, so claim records
	// can be cleaned up against the loop's queried repository set.
	Repository Repository
	// DiscoveredByFallback marks a job that came from the bounded unfiltered
	// fallback. The loop revalidates such a job immediately before registering.
	DiscoveredByFallback bool `json:"fallback,omitempty"`
}

// RunLabel returns the canonical run-<RunID> label for a job whose labels carry
// exactly one numeric run tag matching RunID's canonical spelling. It returns
// "" for untagged jobs and for jobs with a mismatched, noncanonical or
// ambiguous run tag.
func (j Job) RunLabel() string {
	if tagged, valid := runTag(j.Labels, j.RunID); !tagged || !valid {
		return ""
	}
	return runLabelPrefix + strconv.FormatInt(j.RunID, 10)
}

type Client struct {
	baseURL   string
	tokenEnv  string
	tokenFile string
	runner    command.Runner
	http      HTTPDoer

	// allowMissingFileEnv is true only for the global client: it may fall back
	// to the process environment when the configured file does not exist.
	allowMissingFileEnv bool
	// readFile is the credential file reader; defaults to os.ReadFile and is
	// overridable in tests to simulate permission errors without chmod.
	readFile func(string) ([]byte, error)
	// now records when a queue scan started. Tests override it to prove that
	// cached snapshots keep their original start time.
	now func() time.Time
	// cache, when set, shares conditional GETs and queued-job snapshots with
	// other processes on the host (see hostCache). Nil means direct requests.
	cache *hostCache
}

type Runner struct {
	ID            int64
	Name          string
	Status        state.GitHubStatus
	Busy          bool
	RunnerGroupID int64
}

type RunnerGroup struct {
	ID                       int64
	Name                     string
	Visibility               string
	AllowsPublicRepositories bool
}

type rawRunner struct {
	ID            int64  `json:"id"`
	Name          string `json:"name"`
	Status        string `json:"status"`
	Busy          bool   `json:"busy"`
	RunnerGroupID int64  `json:"runner_group_id"`
}

func NewClient(baseURL, tokenEnv, tokenFile string, runner command.Runner, httpClient HTTPDoer) Client {
	if baseURL == "" {
		baseURL = "https://api.github.com"
	}
	if tokenEnv == "" {
		tokenEnv = "GITHUB_TOKEN"
	}
	if httpClient == nil {
		httpClient = http.DefaultClient
	}
	return Client{
		baseURL:   strings.TrimRight(baseURL, "/"),
		tokenEnv:  tokenEnv,
		tokenFile: tokenFile,
		runner:    runner,
		http:      httpClient,
		readFile:  os.ReadFile,
		now:       time.Now,
	}
}

// WithHostCache returns a copy of c that shares GitHub reads with the other
// loop processes on this host through dir. An empty dir disables sharing.
func (c Client) WithHostCache(dir string) Client {
	c.cache = newHostCache(dir)
	return c
}

// NewGlobalClient builds a client for the un-migrated/global configuration.
// Unlike NewClient it is allowed to fall back to the process environment when
// the configured token file does not exist.
func NewGlobalClient(baseURL, tokenEnv, tokenFile string, runner command.Runner, httpClient HTTPDoer) Client {
	c := NewClient(baseURL, tokenEnv, tokenFile, runner, httpClient)
	c.allowMissingFileEnv = true
	return c
}

// ForProfile derives a per-profile client. c.runner and c.http are preserved.
// Profile credential files are strict: a missing/unreadable/empty file never
// falls back to another identity. Only when the profile configures neither a
// token file nor an env file does it defer to the global client.
func (c Client) ForProfile(defaults config.GitHubConfig, p config.GitHubProfile) Client {
	tokenEnv := p.TokenEnv
	if tokenEnv == "" {
		tokenEnv = defaults.TokenEnv
	}
	if p.TokenFile == "" && p.EnvFile == "" {
		global := NewGlobalClient(defaults.APIBaseURL, tokenEnv, defaults.EnvFile, c.runner, c.http)
		if c.now != nil {
			global.now = c.now
		}
		return global
	}
	tokenFile := p.TokenFile
	if tokenFile == "" {
		tokenFile = p.EnvFile
	}
	profile := NewClient(defaults.APIBaseURL, tokenEnv, tokenFile, c.runner, c.http)
	if c.readFile != nil {
		profile.readFile = c.readFile
	}
	if c.now != nil {
		profile.now = c.now
	}
	return profile
}

func (c Client) ListRepoRunners(ctx context.Context, owner, repo string) ([]Runner, error) {
	var payload struct {
		Runners []rawRunner `json:"runners"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, fmt.Sprintf("/repos/%s/%s/actions/runners", owner, repo), nil, &payload); err != nil {
		return nil, err
	}
	return mapRunners(payload.Runners), nil
}

func (c Client) ListOrgRunners(ctx context.Context, org string) ([]Runner, error) {
	var payload struct {
		Runners []rawRunner `json:"runners"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, fmt.Sprintf("/orgs/%s/actions/runners", org), nil, &payload); err != nil {
		return nil, err
	}
	return mapRunners(payload.Runners), nil
}

func (c Client) DeleteRunner(ctx context.Context, owner, repo string, id int64) error {
	return c.requestJSON(ctx, http.MethodDelete, fmt.Sprintf("/repos/%s/%s/actions/runners/%d", owner, repo, id), nil, nil)
}

func (c Client) CreateRegistrationToken(ctx context.Context, owner, repo string) (string, error) {
	c.invalidateQueuedJobs(ctx, &Repository{Owner: owner, Name: repo})
	var payload struct {
		Token string `json:"token"`
	}
	err := c.requestJSON(ctx, http.MethodPost, fmt.Sprintf("/repos/%s/%s/actions/runners/registration-token", owner, repo), map[string]any{}, &payload)
	return payload.Token, err
}

func (c Client) CreateRemoveToken(ctx context.Context, owner, repo string) (string, error) {
	var payload struct {
		Token string `json:"token"`
	}
	err := c.requestJSON(ctx, http.MethodPost, fmt.Sprintf("/repos/%s/%s/actions/runners/remove-token", owner, repo), map[string]any{}, &payload)
	return payload.Token, err
}

func (c Client) CreateOrgRegistrationToken(ctx context.Context, org string) (string, error) {
	c.invalidateQueuedJobs(ctx, nil)
	var payload struct {
		Token string `json:"token"`
	}
	err := c.requestJSON(ctx, http.MethodPost, fmt.Sprintf("/orgs/%s/actions/runners/registration-token", org), map[string]any{}, &payload)
	return payload.Token, err
}

func (c Client) CreateOrgRemoveToken(ctx context.Context, org string) (string, error) {
	var payload struct {
		Token string `json:"token"`
	}
	err := c.requestJSON(ctx, http.MethodPost, fmt.Sprintf("/orgs/%s/actions/runners/remove-token", org), map[string]any{}, &payload)
	return payload.Token, err
}

func (c Client) DeleteOrgRunner(ctx context.Context, org string, id int64) error {
	return c.requestJSON(ctx, http.MethodDelete, fmt.Sprintf("/orgs/%s/actions/runners/%d", org, id), nil, nil)
}

// RepoScanEvidence records jobs explicitly seen as in_progress or completed
// in their own run's jobs response, before label filtering. Missing jobs are
// not evidence: separate run status filters can miss a run that moves between
// states. ScanStart is when the fetch began, not when a cached copy was read.
// FallbackFound counts queued jobs the bounded unfiltered fallback contributed
// to the caller's eligible result, so discrepancy diagnostics never fire for
// ordinary idle polls.
type RepoScanEvidence struct {
	Repo               Repository
	ScanStart          time.Time
	NonQueuedJobsByRun map[int64]map[int64]bool
	FallbackFound      int
}

// QueuedJobs returns queued jobs across repos whose labels are a case
// insensitive subset of the requested labels, optionally carrying one matching
// run-<id> tag. A queued job can belong to a pending run, so scan pending as
// well as queued and in_progress runs. Deduping handles runs that change status
// between queries. Pagination is not followed. With a host cache the unfiltered
// per-repository scan is shared by every loop on the host for queueShareTTL;
// each caller still applies its own labels. When no scan yields a caller
// eligible job, a low-frequency bounded fallback probes one page of recent
// unfiltered runs so a GitHub status-filter omission cannot hide queued work.
func (c Client) QueuedJobs(ctx context.Context, repos []Repository, labels []string) ([]Job, error) {
	candidates, _, err := c.QueuedJobsWithSnapshot(ctx, repos, labels)
	return candidates, err
}

// QueuedJobsWithSnapshot is QueuedJobs plus evidence for pruning claims. The
// loop owns candidate ordering. On a scan error both results are nil.
func (c Client) QueuedJobsWithSnapshot(ctx context.Context, repos []Repository, labels []string) ([]Job, []RepoScanEvidence, error) {
	allowed := map[string]bool{"self-hosted": true}
	for _, label := range labels {
		allowed[strings.ToLower(label)] = true
	}

	var token string
	if c.cache != nil {
		var err error
		if token, err = c.resolveToken(ctx); err != nil {
			return nil, nil, err
		}
	}

	type repoScan struct {
		repo Repository
		scan queueScan
	}
	scans := make([]repoScan, 0, len(repos))
	var evidence []RepoScanEvidence
	seenJobs := map[int64]bool{}
	var out []Job
	for _, repo := range repos {
		var (
			scan queueScan
			err  error
		)
		if c.cache != nil {
			scan, err = c.cache.sharedQueue(ctx, c.queueKey(token, repo), func() (queueScan, error) { return c.repoQueuedJobs(ctx, repo) })
		} else {
			scan, err = c.repoQueuedJobs(ctx, repo)
		}
		if err != nil {
			return nil, nil, err
		}
		scans = append(scans, repoScan{repo: repo, scan: scan})
		for _, job := range scan.Jobs {
			if jobAllowed(job, allowed) && !seenJobs[job.ID] {
				seenJobs[job.ID] = true
				out = append(out, job)
			}
		}
		evidence = append(evidence, RepoScanEvidence{
			Repo:               repo,
			ScanStart:          scan.ScanStart,
			NonQueuedJobsByRun: scan.NonQueuedJobsByRun,
		})
	}
	if len(out) != 0 {
		return out, evidence, nil
	}

	// No caller-eligible job came from the normal status-filtered scans. Use
	// the bounded unfiltered discovery page, then observe candidate jobs. Both
	// layers are hints: newer normal observations suppress them and the loop
	// revalidates the selected job immediately before registration. Discovery
	// failure markers and cooldown live independently of token invalidation.
	for _, item := range scans {
		discovery, err := c.fallbackRuns(ctx, token, item.repo)
		if err != nil {
			return nil, nil, err
		}
		seenRuns := make(map[int64]bool, len(item.scan.ScannedRuns)+len(item.scan.Jobs))
		for id := range item.scan.ScannedRuns {
			seenRuns[id] = true
		}
		for _, job := range item.scan.Jobs {
			seenRuns[job.RunID] = true
		}
		candidates := make([]fallbackRun, 0, len(discovery.Runs))
		runIDs := make([]int64, 0, len(discovery.Runs))
		for _, run := range discovery.Runs {
			// The normal scan already probed this run's jobs. Never re-probe it
			// from a fallback cache; the next normal poll covers any new job.
			if seenRuns[run.ID] {
				continue
			}
			if len(candidates) >= queueFallbackRunLimit {
				break
			}
			candidates = append(candidates, run)
			runIDs = append(runIDs, run.ID)
		}
		if len(candidates) == 0 {
			continue
		}
		observed, err := c.fallbackJobs(ctx, token, item.repo, candidates, runIDs)
		if err != nil {
			return nil, nil, err
		}
		fallbackFound := 0
		for _, job := range observed.Jobs {
			if seenJobs[job.ID] {
				continue
			}
			if fallbackJobSuperseded(job, item.scan, observed.ScanStart) {
				continue
			}
			if jobAllowed(job, allowed) {
				seenJobs[job.ID] = true
				out = append(out, job)
				fallbackFound++
			}
		}
		evidence = append(evidence, RepoScanEvidence{
			Repo:               item.repo,
			ScanStart:          observed.ScanStart,
			NonQueuedJobsByRun: observed.NonQueuedJobsByRun,
			FallbackFound:      fallbackFound,
		})
	}
	return out, evidence, nil
}

func (c Client) queueKey(token string, repo Repository) string {
	return c.cache.key(c.baseURL, token, "queued-jobs-v2:"+repo.Owner+"/"+repo.Name)
}

func (c Client) fallbackRunsKey(token string, repo Repository) string {
	return c.cache.key(c.baseURL, token, "queued-fallback-runs-v1:"+repo.Owner+"/"+repo.Name)
}

func (c Client) fallbackJobsKey(token string, repo Repository) string {
	return c.cache.key(c.baseURL, token, "queued-fallback-jobs-v1:"+repo.Owner+"/"+repo.Name)
}

// invalidateQueuedJobs drops the shared queued-job snapshot of repo (all
// snapshots when repo is nil, for an organization runner) before this loop
// registers a runner. A loop that claims a queued job thereby makes the next
// loop rescan instead of reusing a snapshot that still lists that job, so the
// window for a surplus idle runner stays as short as without sharing.
func (c Client) invalidateQueuedJobs(ctx context.Context, repo *Repository) {
	if c.cache == nil {
		return
	}
	if repo == nil {
		c.cache.invalidateAllQueues()
		return
	}
	token, err := c.resolveToken(ctx)
	if err != nil {
		return
	}
	c.cache.invalidateQueue(c.queueKey(token, *repo))
	// Refresh that repository's short fallback job observations after a launch
	// so other loops do not reuse the just-started job. Discovery candidates
	// and error cooldowns are deliberately independent of registration.
	c.cache.invalidateFallbackJobs(c.fallbackJobsKey(token, *repo))
}

// invalidateFallbackJobs drops only the short-lived fallback job observations
// of repo. Discovery candidates and any error cooldown keep their independent
// state, so registration never resets fallback discovery.
func (c Client) invalidateFallbackJobs(ctx context.Context, repo Repository) {
	if c.cache == nil {
		return
	}
	token, err := c.resolveToken(ctx)
	if err != nil {
		return
	}
	c.cache.invalidateFallbackJobs(c.fallbackJobsKey(token, repo))
}

// queuePageSize is the per_page value used for the unpaginated runs and jobs listings.
const queuePageSize = 100

// queueFallbackDiscoveryLimit bounds the cached unfiltered run IDs. Job probes
// remain bounded separately by queueFallbackRunLimit after normal-scan de-dup,
// so a page of already-seen runs cannot crowd out a later hidden run.
const (
	queueFallbackDiscoveryLimit = queuePageSize
	queueFallbackRunLimit       = 10
)

// runMetadata is the strongest run observation collected across the three
// status filters. A run can move from queued to in_progress while the scan is
// running; the later, stronger observation must win without re-requesting the
// run's jobs.
type runMetadata struct {
	status    string
	startedAt time.Time
}

// strongerRunMetadata keeps the stronger of two observations. Status strength
// follows the priority order (in_progress, queued, pending); equal status only
// fills a missing start time, so the first authoritative timestamp is kept.
func strongerRunMetadata(current, next runMetadata) runMetadata {
	if runStatusRank(next.status) > runStatusRank(current.status) {
		return next
	}
	if runStatusRank(next.status) == runStatusRank(current.status) && current.startedAt.IsZero() && !next.startedAt.IsZero() {
		return next
	}
	return current
}

// runStatusRank orders the run states the scan queries. Unknown states rank
// below all known ones and therefore never displace a stronger observation.
func runStatusRank(status string) int {
	switch strings.ToLower(status) {
	case "in_progress":
		return 3
	case "queued":
		return 2
	case "pending":
		return 1
	default:
		return 0
	}
}

// scanNow records the scan-start time. It stays injectable so a cached
// snapshot's original start can be tested without a real clock.
func (c Client) scanNow() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

// repoQueuedJobs returns every queued job of one repository that carries at
// least one label, once per job ID, without applying a runner label filter. Run
// metadata comes from the runs list the scan already fetches. Claim evidence
// comes only from explicit job statuses, regardless of pagination.
func (c Client) repoQueuedJobs(ctx context.Context, repo Repository) (queueScan, error) {
	scan := queueScan{ScanStart: c.scanNow()}
	seenRuns := map[int64]bool{}
	seenJobs := map[int64]bool{}
	runMeta := map[int64]runMetadata{}
	for _, status := range []string{"queued", "in_progress", "pending"} {
		runsQuery := url.Values{}
		runsQuery.Set("status", status)
		runsQuery.Set("per_page", strconv.Itoa(queuePageSize))
		runsPath := fmt.Sprintf("/repos/%s/%s/actions/runs?%s", repo.Owner, repo.Name, runsQuery.Encode())

		var runsPayload struct {
			WorkflowRuns []struct {
				ID           int64  `json:"id"`
				Status       string `json:"status"`
				RunStartedAt string `json:"run_started_at"`
				CreatedAt    string `json:"created_at"`
			} `json:"workflow_runs"`
		}
		if err := c.requestJSON(ctx, http.MethodGet, runsPath, nil, &runsPayload); err != nil {
			return queueScan{}, err
		}
		for _, run := range runsPayload.WorkflowRuns {
			startedAt := parseRunTime(run.RunStartedAt)
			if startedAt.IsZero() {
				startedAt = parseRunTime(run.CreatedAt)
			}
			// Even a run already visited by an earlier filter contributes its
			// stronger metadata; only the jobs request is skipped.
			runMeta[run.ID] = strongerRunMetadata(runMeta[run.ID], runMetadata{status: run.Status, startedAt: startedAt})
			if seenRuns[run.ID] {
				continue
			}
			seenRuns[run.ID] = true

			jobs, err := c.listRunJobs(ctx, repo, run.ID)
			if err != nil {
				return queueScan{}, err
			}
			var nonQueuedJobs map[int64]bool
			for _, job := range jobs {
				if job.Status == "in_progress" || job.Status == "completed" {
					if nonQueuedJobs == nil {
						nonQueuedJobs = make(map[int64]bool)
					}
					nonQueuedJobs[job.ID] = true
				}
				if job.Status != "queued" || len(job.Labels) == 0 || seenJobs[job.ID] {
					continue
				}
				seenJobs[job.ID] = true
				scan.Jobs = append(scan.Jobs, Job{
					ID:         job.ID,
					Status:     job.Status,
					Labels:     job.Labels,
					RunID:      run.ID,
					Repository: repo,
				})
			}
			if len(nonQueuedJobs) != 0 {
				if scan.NonQueuedJobsByRun == nil {
					scan.NonQueuedJobsByRun = make(map[int64]map[int64]bool)
				}
				scan.NonQueuedJobsByRun[run.ID] = nonQueuedJobs
			}
		}
	}
	// Fill run metadata only after every filter ran, so a queued-then-active
	// run carries its final state and start in one pass without extra requests.
	for i := range scan.Jobs {
		if meta, ok := runMeta[scan.Jobs[i].RunID]; ok {
			scan.Jobs[i].RunStatus = meta.status
			scan.Jobs[i].RunStartedAt = meta.startedAt
		}
	}
	scan.ScannedRuns = seenRuns
	return scan, nil
}

type runJob struct {
	ID         int64
	Status     string
	Labels     []string
	RunnerID   int64
	RunnerName string
}

// listRunJobs fetches one run's latest jobs. It keeps the jobs request shape in
// one place for the normal scan, fallback observation, and pre-registration
// revalidation.
func (c Client) listRunJobs(ctx context.Context, repo Repository, runID int64) ([]runJob, error) {
	jobsQuery := url.Values{}
	jobsQuery.Set("filter", "latest")
	jobsQuery.Set("per_page", strconv.Itoa(queuePageSize))
	jobsPath := fmt.Sprintf("/repos/%s/%s/actions/runs/%d/jobs?%s", repo.Owner, repo.Name, runID, jobsQuery.Encode())

	var jobsPayload struct {
		Jobs []struct {
			ID         int64    `json:"id"`
			Status     string   `json:"status"`
			Labels     []string `json:"labels"`
			RunnerID   int64    `json:"runner_id"`
			RunnerName string   `json:"runner_name"`
		} `json:"jobs"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, jobsPath, nil, &jobsPayload); err != nil {
		return nil, err
	}
	jobs := make([]runJob, 0, len(jobsPayload.Jobs))
	for _, job := range jobsPayload.Jobs {
		jobs = append(jobs, runJob{
			ID:         job.ID,
			Status:     job.Status,
			Labels:     job.Labels,
			RunnerID:   job.RunnerID,
			RunnerName: job.RunnerName,
		})
	}
	return jobs, nil
}

// fallbackRuns returns the bounded unfiltered discovery candidates. The cache
// stores run IDs and error markers only; a later step observes job state.
func (c Client) fallbackRuns(ctx context.Context, token string, repo Repository) (fallbackRunSnapshot, error) {
	fetch := func() ([]fallbackRun, error) { return c.discoverFallbackRuns(ctx, repo) }
	if c.cache != nil {
		return c.cache.sharedFallbackRuns(ctx, c.fallbackRunsKey(token, repo), fetch)
	}
	start := c.scanNow()
	runs, err := fetch()
	return fallbackRunSnapshot{FetchedAt: start, Runs: runs}, err
}

// discoverFallbackRuns issues exactly one unfiltered recent runs request and
// returns at most queueFallbackDiscoveryLimit nonterminal candidates.
func (c Client) discoverFallbackRuns(ctx context.Context, repo Repository) ([]fallbackRun, error) {
	runsQuery := url.Values{}
	runsQuery.Set("per_page", strconv.Itoa(queuePageSize))
	runsPath := fmt.Sprintf("/repos/%s/%s/actions/runs?%s", repo.Owner, repo.Name, runsQuery.Encode())

	var runsPayload struct {
		WorkflowRuns []struct {
			ID           int64  `json:"id"`
			Status       string `json:"status"`
			RunStartedAt string `json:"run_started_at"`
			CreatedAt    string `json:"created_at"`
		} `json:"workflow_runs"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, runsPath, nil, &runsPayload); err != nil {
		return nil, err
	}
	seen := make(map[int64]bool, queueFallbackDiscoveryLimit)
	runs := make([]fallbackRun, 0, queueFallbackDiscoveryLimit)
	for _, run := range runsPayload.WorkflowRuns {
		if len(runs) >= queueFallbackDiscoveryLimit {
			break
		}
		if run.ID <= 0 || seen[run.ID] || !runMayHaveQueuedJobs(run.Status) {
			continue
		}
		seen[run.ID] = true
		startedAt := parseRunTime(run.RunStartedAt)
		if startedAt.IsZero() {
			startedAt = parseRunTime(run.CreatedAt)
		}
		runs = append(runs, fallbackRun{ID: run.ID, Status: run.Status, RunStartedAt: startedAt})
	}
	return runs, nil
}

// fallbackJobs returns one candidate run set's job observations. The cache is
// short-lived for nonempty results and idles longer for empty or failed probes.
func (c Client) fallbackJobs(ctx context.Context, token string, repo Repository, candidates []fallbackRun, runIDs []int64) (queueScan, error) {
	fetch := func() (queueScan, error) { return c.observeFallbackJobs(ctx, repo, candidates) }
	if c.cache != nil {
		return c.cache.sharedFallbackJobs(ctx, c.fallbackJobsKey(token, repo), runIDs, fetch)
	}
	return fetch()
}

// observeFallbackJobs probes candidate runs and keeps only queued, unassigned,
// labeled jobs. Its result is an observation, not launch authority: callers
// suppress it with newer normal evidence and revalidate before registration.
func (c Client) observeFallbackJobs(ctx context.Context, repo Repository, runs []fallbackRun) (queueScan, error) {
	scan := queueScan{ScanStart: c.scanNow()}
	seenJobs := map[int64]bool{}
	for _, run := range runs {
		jobs, err := c.listRunJobs(ctx, repo, run.ID)
		if err != nil {
			return queueScan{}, err
		}
		var nonQueuedJobs map[int64]bool
		for _, job := range jobs {
			if job.Status == "in_progress" || job.Status == "completed" {
				if nonQueuedJobs == nil {
					nonQueuedJobs = make(map[int64]bool)
				}
				nonQueuedJobs[job.ID] = true
			}
			if job.Status != "queued" || len(job.Labels) == 0 || seenJobs[job.ID] {
				continue
			}
			if job.RunnerID != 0 || job.RunnerName != "" {
				continue
			}
			seenJobs[job.ID] = true
			scan.Jobs = append(scan.Jobs, Job{
				ID:                   job.ID,
				Status:               job.Status,
				Labels:               job.Labels,
				RunID:                run.ID,
				RunStatus:            run.Status,
				RunStartedAt:         run.RunStartedAt,
				Repository:           repo,
				DiscoveredByFallback: true,
			})
		}
		if len(nonQueuedJobs) != 0 {
			if scan.NonQueuedJobsByRun == nil {
				scan.NonQueuedJobsByRun = make(map[int64]map[int64]bool)
			}
			scan.NonQueuedJobsByRun[run.ID] = nonQueuedJobs
		}
	}
	return scan, nil
}

// fallbackJobSuperseded drops a cached fallback observation when a newer normal
// scan proves the job is no longer queued or no longer eligible. The normal
// scan start must be strictly newer than the fallback observation.
func fallbackJobSuperseded(job Job, normal queueScan, observedAt time.Time) bool {
	if observedAt.IsZero() || normal.ScanStart.IsZero() || !normal.ScanStart.After(observedAt) {
		return false
	}
	if normal.NonQueuedJobsByRun[job.RunID][job.ID] {
		return true
	}
	if normal.ScannedRuns[job.RunID] {
		return true
	}
	for _, normalJob := range normal.Jobs {
		if normalJob.ID == job.ID {
			return true
		}
	}
	return false
}

// QueuedJobStillEligible re-fetches one run's jobs immediately before a
// fallback candidate is registered. It returns false when the job is no longer
// queued, is assigned, or no longer matches the profile labels. A false result
// also drops the stale fallback observation; query errors fail closed.
func (c Client) QueuedJobStillEligible(ctx context.Context, job Job, labels []string) (bool, error) {
	if job.ID <= 0 || job.RunID <= 0 || job.Repository.Owner == "" || job.Repository.Name == "" {
		return false, nil
	}
	jobs, err := c.listRunJobs(ctx, job.Repository, job.RunID)
	if err != nil {
		return false, err
	}
	allowed := map[string]bool{"self-hosted": true}
	for _, label := range labels {
		allowed[strings.ToLower(label)] = true
	}
	for _, candidate := range jobs {
		if candidate.ID != job.ID {
			continue
		}
		eligible := candidate.Status == "queued" && len(candidate.Labels) != 0 &&
			candidate.RunnerID == 0 && candidate.RunnerName == "" &&
			jobAllowed(Job{ID: candidate.ID, Status: candidate.Status, Labels: candidate.Labels, RunID: job.RunID}, allowed)
		if !eligible {
			c.invalidateFallbackJobs(ctx, job.Repository)
		}
		return eligible, nil
	}
	c.invalidateFallbackJobs(ctx, job.Repository)
	return false, nil
}

// runMayHaveQueuedJobs excludes terminal run states so the fallback only spends
// its bounded jobs probes on runs that can still hand work to a runner.
// action_required is excluded because its jobs cannot start until approved.
func runMayHaveQueuedJobs(status string) bool {
	switch strings.ToLower(status) {
	case "completed", "action_required", "cancelled", "failure", "neutral", "skipped", "stale", "success", "timed_out":
		return false
	default:
		return true
	}
}

// parseRunTime accepts an API timestamp and returns its zero value when the
// field is absent, null or malformed, so callers can fall back.
func parseRunTime(value string) time.Time {
	parsed, err := time.Parse(time.RFC3339, value)
	if err != nil {
		return time.Time{}
	}
	return parsed
}

const runLabelPrefix = "run-"

// numericRunSuffix reports whether label is a numeric run-<decimal> tag and
// returns its decimal digits. Case-insensitive like every other label, matching
// the ordinary label rules for nonnumeric run-* labels.
func numericRunSuffix(label string) (string, bool) {
	if len(label) <= len(runLabelPrefix) || !strings.EqualFold(label[:len(runLabelPrefix)], runLabelPrefix) {
		return "", false
	}
	digits := label[len(runLabelPrefix):]
	for i := 0; i < len(digits); i++ {
		if digits[i] < '0' || digits[i] > '9' {
			return "", false
		}
	}
	return digits, true
}

// runTag validates the numeric run labels of one job. tagged reports exactly
// one matching run-<id> label; valid is false for a mismatched id, a
// noncanonical numeric spelling (for example run-0042 for run 42), more than
// one numeric tag, an unparseable id, or a numeric tag with no RunID to belong
// to. GitHub matches the literal label text, so only the exact spelling
// run-<RunID> emitted by github.run_id can be handed to a job.
func runTag(labels []string, runID int64) (tagged, valid bool) {
	valid = true
	for _, label := range labels {
		digits, numeric := numericRunSuffix(label)
		if !numeric {
			continue
		}
		id, err := strconv.ParseInt(digits, 10, 64)
		if err != nil || tagged || id != runID || runID <= 0 || digits != strconv.FormatInt(id, 10) {
			return false, false
		}
		tagged = true
	}
	return tagged, valid
}

// jobAllowed applies the subset rule to ordinary labels and accepts at most one
// canonical run-<id> tag that belongs to this job. Numeric run labels never
// fall back to the profile allowlist, so an explicitly allowlisted malformed
// numeric label is still rejected.
func jobAllowed(job Job, allowed map[string]bool) bool {
	if len(job.Labels) == 0 {
		return false
	}
	if _, valid := runTag(job.Labels, job.RunID); !valid {
		return false
	}
	for _, label := range job.Labels {
		if _, numeric := numericRunSuffix(label); numeric {
			continue
		}
		if !allowed[strings.ToLower(label)] {
			return false
		}
	}
	return true
}

func (c Client) FindRunner(ctx context.Context, target config.ResolvedTarget, name string) (*Runner, error) {
	path := fmt.Sprintf("/repos/%s/%s/actions/runners", target.Owner, target.Repo)
	if target.Scope == config.TargetScopeOrganization {
		path = fmt.Sprintf("/orgs/%s/actions/runners", target.OrgSlug)
	}
	query := url.Values{}
	query.Set("name", name)

	var payload struct {
		Runners []rawRunner `json:"runners"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, path+"?"+query.Encode(), nil, &payload); err != nil {
		return nil, err
	}
	for _, runner := range mapRunners(payload.Runners) {
		if runner.Name == name {
			copy := runner
			return &copy, nil
		}
	}
	return nil, nil
}

func (c Client) ListOrgRunnerGroups(ctx context.Context, org string) ([]RunnerGroup, error) {
	var payload struct {
		RunnerGroups []struct {
			ID                       int64  `json:"id"`
			Name                     string `json:"name"`
			Visibility               string `json:"visibility"`
			AllowsPublicRepositories bool   `json:"allows_public_repositories"`
		} `json:"runner_groups"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, fmt.Sprintf("/orgs/%s/actions/runner-groups", org), nil, &payload); err != nil {
		return nil, err
	}

	groups := make([]RunnerGroup, 0, len(payload.RunnerGroups))
	for _, group := range payload.RunnerGroups {
		groups = append(groups, RunnerGroup{
			ID:                       group.ID,
			Name:                     group.Name,
			Visibility:               group.Visibility,
			AllowsPublicRepositories: group.AllowsPublicRepositories,
		})
	}
	return groups, nil
}

func (c Client) ListOrgRunnerGroupRunners(ctx context.Context, org string, id int64) ([]Runner, error) {
	var payload struct {
		Runners []rawRunner `json:"runners"`
	}
	if err := c.requestJSON(ctx, http.MethodGet, fmt.Sprintf("/orgs/%s/actions/runner-groups/%d/runners", org, id), nil, &payload); err != nil {
		return nil, err
	}
	return mapRunners(payload.Runners), nil
}

func (c Client) CreateOrgRunnerGroup(ctx context.Context, org, name, visibility string) (RunnerGroup, error) {
	var payload struct {
		ID                       int64  `json:"id"`
		Name                     string `json:"name"`
		Visibility               string `json:"visibility"`
		AllowsPublicRepositories bool   `json:"allows_public_repositories"`
	}
	err := c.requestJSON(ctx, http.MethodPost, fmt.Sprintf("/orgs/%s/actions/runner-groups", org), map[string]any{
		"name":                       name,
		"visibility":                 visibility,
		"allows_public_repositories": false,
	}, &payload)
	return RunnerGroup{
		ID:                       payload.ID,
		Name:                     payload.Name,
		Visibility:               payload.Visibility,
		AllowsPublicRepositories: payload.AllowsPublicRepositories,
	}, err
}

func (c Client) UpdateOrgRunnerGroup(ctx context.Context, org string, id int64, name, visibility string) (RunnerGroup, error) {
	var payload struct {
		ID                       int64  `json:"id"`
		Name                     string `json:"name"`
		Visibility               string `json:"visibility"`
		AllowsPublicRepositories bool   `json:"allows_public_repositories"`
	}
	err := c.requestJSON(ctx, http.MethodPatch, fmt.Sprintf("/orgs/%s/actions/runner-groups/%d", org, id), map[string]any{
		"name":                       name,
		"visibility":                 visibility,
		"allows_public_repositories": false,
	}, &payload)
	return RunnerGroup{
		ID:                       payload.ID,
		Name:                     payload.Name,
		Visibility:               payload.Visibility,
		AllowsPublicRepositories: payload.AllowsPublicRepositories,
	}, err
}

func (c Client) DeleteOrgRunnerGroup(ctx context.Context, org string, id int64) error {
	return c.requestJSON(ctx, http.MethodDelete, fmt.Sprintf("/orgs/%s/actions/runner-groups/%d", org, id), nil, nil)
}

func MatchRunner(runners []Runner, exactName, prefix string) *Runner {
	for _, runner := range runners {
		if exactName != "" && runner.Name == exactName {
			copy := runner
			return &copy
		}
	}

	for _, runner := range runners {
		if prefix != "" && strings.HasPrefix(runner.Name, prefix) {
			copy := runner
			return &copy
		}
	}

	return nil
}

func BusyState(runner *Runner) state.BusyStatus {
	if runner == nil {
		return state.BusyNA
	}
	if runner.Busy {
		return state.BusyYes
	}
	return state.BusyNo
}

func RunnerState(runner *Runner) state.GitHubStatus {
	if runner == nil {
		return state.GitHubGone
	}
	return runner.Status
}

func mapRunners(raw []rawRunner) []Runner {
	runners := make([]Runner, 0, len(raw))
	for _, runner := range raw {
		runners = append(runners, Runner{
			ID:            runner.ID,
			Name:          runner.Name,
			Status:        state.NormalizeGitHubStatus(strings.ToLower(runner.Status)),
			Busy:          runner.Busy,
			RunnerGroupID: runner.RunnerGroupID,
		})
	}
	return runners
}

func (c Client) requestJSON(ctx context.Context, method, path string, body any, out any) error {
	token, err := c.resolveToken(ctx)
	if err != nil {
		return err
	}

	var reader io.Reader
	if body != nil {
		buf := bytes.NewBuffer(nil)
		if err := json.NewEncoder(buf).Encode(body); err != nil {
			return err
		}
		reader = buf
	}

	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, reader)
	if err != nil {
		return err
	}
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("Authorization", "Bearer "+token)
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}

	// Conditional GET: revalidate the host-cached copy. GitHub does not count
	// an authorized 304 against the primary rate limit.
	conditional := c.cache != nil && method == http.MethodGet && body == nil
	var (
		cacheKey string
		cached   conditionalEntry
		hasCache bool
	)
	if conditional {
		cacheKey = c.cache.key(c.baseURL, token, method+" "+path)
		if cached, hasCache = c.cache.loadConditional(cacheKey); hasCache {
			req.Header.Set("If-None-Match", cached.ETag)
		}
	}

	resp, err := c.http.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()

	if resp.StatusCode == http.StatusNotModified && hasCache {
		_, _ = io.Copy(io.Discard, resp.Body)
		c.cache.touchConditional(cacheKey)
		if out == nil {
			return nil
		}
		return json.Unmarshal(cached.Body, out)
	}
	if resp.StatusCode >= http.StatusBadRequest || resp.StatusCode == http.StatusNotModified ||
		(method == http.MethodDelete && resp.StatusCode != http.StatusNoContent) {
		return &APIError{Method: method, Path: path, StatusCode: resp.StatusCode}
	}

	if conditional {
		data, err := io.ReadAll(resp.Body)
		if err != nil {
			return err
		}
		if resp.StatusCode == http.StatusOK {
			c.cache.storeConditional(cacheKey, resp.Header.Get("ETag"), data)
		}
		if out == nil {
			return nil
		}
		return json.Unmarshal(data, out)
	}

	if out == nil {
		_, _ = io.Copy(io.Discard, resp.Body)
		return nil
	}

	return json.NewDecoder(resp.Body).Decode(out)
}

func (c Client) resolveToken(ctx context.Context) (string, error) {
	if c.tokenFile == "" {
		if token := strings.TrimSpace(os.Getenv(c.tokenEnv)); token != "" {
			return token, nil
		}
		return "", ErrMissingToken
	}

	data, readErr := c.readTokenFile()
	if readErr == nil {
		token := c.parseTokenFile(string(data))
		if token == "" {
			return "", fmt.Errorf("github token file %q did not contain %s", c.tokenFile, c.tokenEnv)
		}
		return token, nil
	}

	// Only the global client may fall back to the process environment, and
	// only when the file genuinely does not exist. Any other failure
	// (permission, IO) must not silently switch identity.
	if c.allowMissingFileEnv && errors.Is(readErr, fs.ErrNotExist) {
		if token := strings.TrimSpace(os.Getenv(c.tokenEnv)); token != "" {
			return token, nil
		}
		return "", ErrMissingToken
	}

	if c.runner != nil {
		out, err := c.runner.Run(ctx, "sudo", "-n", "cat", c.tokenFile)
		if err == nil {
			token := c.parseTokenFile(string(out))
			if token == "" {
				return "", fmt.Errorf("github token file %q did not contain %s", c.tokenFile, c.tokenEnv)
			}
			return token, nil
		}
	}
	// Safe error: only the path and failure category, never file contents or
	// command output.
	return "", fmt.Errorf("github token file %q is not readable: %w", c.tokenFile, readErr)
}

func (c Client) readTokenFile() ([]byte, error) {
	if c.readFile != nil {
		return c.readFile(c.tokenFile)
	}
	return os.ReadFile(c.tokenFile)
}

func (c Client) parseTokenFile(content string) string {
	trimmed := strings.TrimSpace(content)
	if trimmed == "" {
		return ""
	}
	if !strings.ContainsAny(trimmed, "= \t\r\n") && !strings.HasPrefix(trimmed, "#") {
		return trimmed
	}

	for _, line := range strings.Split(trimmed, "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		line = strings.TrimPrefix(line, "export ")
		key, value, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		if strings.TrimSpace(key) != c.tokenEnv {
			continue
		}
		return strings.Trim(strings.TrimSpace(value), `"'`)
	}
	return ""
}
