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

var ErrMissingToken = errors.New("github token is not configured")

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

// RepoScanEvidence is one repository's authoritative scan record exposed to
// the loop for safe claim pruning. ScanStart is when the fetch began (not
// when a cached copy was read); Complete is false when runs or jobs hit the
// per_page ceiling or total_count indicates more pages. QueuedIDs lists every
// queued job ID observed in this repository before label filtering.
type RepoScanEvidence struct {
	Repo      Repository
	ScanStart time.Time
	Complete  bool
	QueuedIDs map[int64]bool
}

// QueuedJobs returns queued jobs across repos whose labels are a case
// insensitive subset of the requested labels, optionally carrying one matching
// run-<id> tag. A queued job can belong to a pending run, so scan pending as
// well as queued and in_progress runs. Deduping handles runs that change status
// between queries. Pagination is not followed. With a host cache the unfiltered
// per-repository scan is shared by every loop on the host for queueShareTTL;
// each caller still applies its own labels.
func (c Client) QueuedJobs(ctx context.Context, repos []Repository, labels []string) ([]Job, error) {
	candidates, _, _, err := c.QueuedJobsWithSnapshot(ctx, repos, labels)
	return candidates, err
}

// QueuedJobsWithSnapshot is QueuedJobs plus per-repository scan evidence and
// the union of every queued job ID seen before label filtering, for removing
// stale claim records safely. Evidence is scoped per repo (case-insensitive
// comparison) and only complete scans that started after a claim's reservation
// may authorize deletion. The loop owns candidate ordering. On a scan error
// all outputs are nil.
func (c Client) QueuedJobsWithSnapshot(ctx context.Context, repos []Repository, labels []string) ([]Job, map[int64]bool, []RepoScanEvidence, error) {
	allowed := map[string]bool{"self-hosted": true}
	for _, label := range labels {
		allowed[strings.ToLower(label)] = true
	}

	var token string
	if c.cache != nil {
		var err error
		if token, err = c.resolveToken(ctx); err != nil {
			return nil, nil, nil, err
		}
	}

	queuedIDs := map[int64]bool{}
	var evidence []RepoScanEvidence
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
			return nil, nil, nil, err
		}
		repoIDs := map[int64]bool{}
		for _, job := range scan.Jobs {
			queuedIDs[job.ID] = true
			repoIDs[job.ID] = true
			if jobAllowed(job, allowed) {
				out = append(out, job)
			}
		}
		evidence = append(evidence, RepoScanEvidence{
			Repo:      repo,
			ScanStart: scan.ScanStart,
			Complete:  scan.Complete,
			QueuedIDs: repoIDs,
		})
	}
	return out, queuedIDs, evidence, nil
}

func (c Client) queueKey(token string, repo Repository) string {
	return c.cache.key(c.baseURL, token, "queued-jobs-v2:"+repo.Owner+"/"+repo.Name)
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
}

// queuePageSize is the per_page value used for the runs and jobs listings. A
// response that reaches it is conservatively treated as truncated because
// pagination is deliberately not followed.
const queuePageSize = 100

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

// pageTruncated reports whether a listing cannot be trusted as complete. A full
// page may hide later pages, and total_count larger than the returned page
// proves there are more.
func pageTruncated(returned, total int) bool {
	return returned >= queuePageSize || total > returned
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
// metadata comes from the runs list the scan already fetches. The scan records
// its start before the first request and marks itself incomplete whenever a
// runs or jobs listing may be truncated, so claim pruning can never infer
// absence from a partial or pre-claim snapshot.
func (c Client) repoQueuedJobs(ctx context.Context, repo Repository) (queueScan, error) {
	scanStart := c.scanNow()
	complete := true
	var out []Job
	seenRuns := map[int64]bool{}
	seenJobs := map[int64]bool{}
	runMeta := map[int64]runMetadata{}
	for _, status := range []string{"queued", "in_progress", "pending"} {
		runsQuery := url.Values{}
		runsQuery.Set("status", status)
		runsQuery.Set("per_page", strconv.Itoa(queuePageSize))
		runsPath := fmt.Sprintf("/repos/%s/%s/actions/runs?%s", repo.Owner, repo.Name, runsQuery.Encode())

		var runsPayload struct {
			TotalCount   int `json:"total_count"`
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
		if pageTruncated(len(runsPayload.WorkflowRuns), runsPayload.TotalCount) {
			complete = false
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

			jobsQuery := url.Values{}
			jobsQuery.Set("filter", "latest")
			jobsQuery.Set("per_page", strconv.Itoa(queuePageSize))
			jobsPath := fmt.Sprintf("/repos/%s/%s/actions/runs/%d/jobs?%s", repo.Owner, repo.Name, run.ID, jobsQuery.Encode())

			var jobsPayload struct {
				TotalCount int `json:"total_count"`
				Jobs       []struct {
					ID     int64    `json:"id"`
					Status string   `json:"status"`
					Labels []string `json:"labels"`
				} `json:"jobs"`
			}
			if err := c.requestJSON(ctx, http.MethodGet, jobsPath, nil, &jobsPayload); err != nil {
				return queueScan{}, err
			}
			if pageTruncated(len(jobsPayload.Jobs), jobsPayload.TotalCount) {
				complete = false
			}

			for _, job := range jobsPayload.Jobs {
				if job.Status != "queued" || len(job.Labels) == 0 || seenJobs[job.ID] {
					continue
				}
				seenJobs[job.ID] = true
				out = append(out, Job{
					ID:         job.ID,
					Status:     job.Status,
					Labels:     job.Labels,
					RunID:      run.ID,
					Repository: repo,
				})
			}
		}
	}
	// Fill run metadata only after every filter ran, so a queued-then-active
	// run carries its final state and start in one pass without extra requests.
	for i := range out {
		if meta, ok := runMeta[out[i].RunID]; ok {
			out[i].RunStatus = meta.status
			out[i].RunStartedAt = meta.startedAt
		}
	}
	return queueScan{ScanStart: scanStart, Complete: complete, Jobs: out}, nil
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
