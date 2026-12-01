package loop

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"gha-runner-tui/internal/command"
	"gha-runner-tui/internal/config"
	dockerpkg "gha-runner-tui/internal/docker"
	gh "gha-runner-tui/internal/github"
	"gha-runner-tui/internal/state"
)

// prJob is one queued job as the priority test server publishes it.
type prJob struct {
	ID, RunID int64
	RunStatus string
	Started   time.Time
	Labels    []string
	JobStatus string
}

func (j prJob) status() string {
	if j.JobStatus == "" {
		return "queued"
	}
	return j.JobStatus
}

type prServer struct {
	*httptest.Server
	posts   *atomic.Int32
	deletes *atomic.Int32
}

// priorityServer serves only what the loop needs: runs with their run metadata,
// jobs per run, runner registration, and the runner lookup/delete an idle
// timeout needs. Every unexpected request fails the test.
func priorityServer(t *testing.T, jobs []prJob, posts, deletes *atomic.Int32) *prServer {
	t.Helper()
	type run struct {
		ID      int64
		Status  string
		Started time.Time
	}
	byRun := map[int64][]prJob{}
	var runs []run
	seen := map[int64]bool{}
	for _, job := range jobs {
		byRun[job.RunID] = append(byRun[job.RunID], job)
		if !seen[job.RunID] {
			seen[job.RunID] = true
			runs = append(runs, run{ID: job.RunID, Status: job.RunStatus, Started: job.Started})
		}
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/repos/me/app/actions/runs", func(w http.ResponseWriter, r *http.Request) {
		q := r.URL.Query()
		if r.Method != http.MethodGet || q.Get("per_page") != "100" ||
			(q.Get("status") != "queued" && q.Get("status") != "in_progress" && q.Get("status") != "pending") {
			t.Errorf("runs query: %s", r.URL)
		}
		type rawRun struct {
			ID           int64  `json:"id"`
			Status       string `json:"status"`
			RunStartedAt string `json:"run_started_at,omitempty"`
			CreatedAt    string `json:"created_at,omitempty"`
		}
		out := make([]rawRun, 0, len(runs))
		for _, item := range runs {
			raw := rawRun{ID: item.ID, Status: item.Status}
			if !item.Started.IsZero() {
				raw.RunStartedAt = item.Started.Format(time.RFC3339)
				raw.CreatedAt = item.Started.Format(time.RFC3339)
			}
			out = append(out, raw)
		}
		_ = json.NewEncoder(w).Encode(struct {
			Runs []rawRun `json:"workflow_runs"`
		}{Runs: out})
	})
	mux.HandleFunc("/repos/me/app/actions/runs/", func(w http.ResponseWriter, r *http.Request) {
		parts := strings.Split(strings.TrimPrefix(r.URL.Path, "/repos/me/app/actions/runs/"), "/")
		if len(parts) != 2 || parts[1] != "jobs" || r.Method != http.MethodGet {
			t.Errorf("jobs query: %s %s", r.Method, r.URL)
			http.NotFound(w, r)
			return
		}
		id, err := strconv.ParseInt(parts[0], 10, 64)
		if err != nil {
			t.Errorf("jobs run id: %s", r.URL.Path)
			http.NotFound(w, r)
			return
		}
		type rawJob struct {
			ID     int64    `json:"id"`
			Status string   `json:"status"`
			Labels []string `json:"labels"`
		}
		out := make([]rawJob, 0, len(byRun[id]))
		for _, job := range byRun[id] {
			out = append(out, rawJob{ID: job.ID, Status: job.status(), Labels: job.Labels})
		}
		_ = json.NewEncoder(w).Encode(struct {
			Jobs []rawJob `json:"jobs"`
		}{Jobs: out})
	})
	mux.HandleFunc("/repos/me/app/actions/runners/registration-token", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost {
			t.Errorf("token method: %s", r.Method)
		}
		posts.Add(1)
		fmt.Fprint(w, `{"token":"fake-registration-token"}`)
	})
	mux.HandleFunc("/repos/me/app/actions/runners", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			t.Errorf("runner list method: %s", r.Method)
		}
		fmt.Fprintf(w, `{"runners":[{"id":7,"name":%q,"status":"online","busy":false}]}`, r.URL.Query().Get("name"))
	})
	mux.HandleFunc("/repos/me/app/actions/runners/7", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodDelete {
			t.Errorf("runner delete method: %s", r.Method)
		}
		deletes.Add(1)
		w.WriteHeader(http.StatusNoContent)
	})
	return &prServer{Server: httptest.NewServer(mux), posts: posts, deletes: deletes}
}

func prSupervisor(t *testing.T, srv *httptest.Server, claimsDir string, r command.Runner) *Supervisor {
	t.Helper()
	s := cycleSupervisor(t, srv, r)
	s.RunClaimsDir = claimsDir
	return s
}

func prClaimsDir(t *testing.T) string {
	t.Helper()
	return filepath.Join(t.TempDir(), "claims")
}

// prDocker serves a single container that exits immediately, so the cycle ends
// after the launch and no GitHub runner lookup happens.
func prDocker(runs *atomic.Int32) command.Runner {
	return loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
		ts := "2026-10-07T00:00:00Z"
		d := &dockerScript{
			inspect: [][]byte{containerInspectJSON("exited", ts, ts, 0)},
			logs:    [][]byte{[]byte("safe log")},
		}
		switch args[2] {
		case "ps":
			// No previously managed containers in these priority tests.
			return nil, nil
		case "run":
			runs.Add(1)
		}
		return d.Run(ctx, "docker", args...)
	})
}

func prArgsContain(t *testing.T, args []string, want string) bool {
	t.Helper()
	joined := strings.Join(args, " ")
	if !strings.Contains(joined, want) {
		t.Errorf("docker args missing %q: %v", want, args)
		return false
	}
	return true
}

func claimFiles(t *testing.T, dir string) map[string]runClaim {
	t.Helper()
	out := map[string]runClaim{}
	entries, err := os.ReadDir(dir)
	if err != nil {
		return out
	}
	for _, entry := range entries {
		id, ok := runClaimJobID(entry.Name())
		if !ok {
			t.Fatalf("unexpected claims entry: %s", entry.Name())
		}
		data, err := os.ReadFile(filepath.Join(dir, entry.Name()))
		if err != nil {
			t.Fatal(err)
		}
		var claim runClaim
		if err := json.Unmarshal(data, &claim); err != nil {
			t.Fatal(err)
		}
		out[strconv.FormatInt(id, 10)] = claim
	}
	return out
}

func writeClaim(t *testing.T, dir string, jobID, runID int64, container, repo string, expires time.Time) {
	t.Helper()
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	data, err := json.Marshal(runClaim{RunID: runID, Container: container, Repo: repo, ExpiresAt: expires})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, strconv.FormatInt(jobID, 10)+".json"), data, 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestSortRunCandidates(t *testing.T) {
	t.Parallel()
	base := time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC)
	for _, tc := range []struct {
		name string
		jobs []gh.Job
		want []int64
	}{
		{
			name: "in progress first regardless of start",
			jobs: []gh.Job{
				{ID: 1, RunStatus: "queued", RunStartedAt: base},
				{ID: 2, RunStatus: "in_progress", RunStartedAt: base.Add(time.Hour)},
			},
			want: []int64{2, 1},
		},
		{
			name: "earlier run start first",
			jobs: []gh.Job{
				{ID: 3, RunStatus: "queued", RunStartedAt: base.Add(2 * time.Hour)},
				{ID: 4, RunStatus: "queued", RunStartedAt: base},
			},
			want: []int64{4, 3},
		},
		{
			name: "job id breaks a start tie",
			jobs: []gh.Job{
				{ID: 9, RunStatus: "queued", RunStartedAt: base},
				{ID: 5, RunStatus: "queued", RunStartedAt: base},
			},
			want: []int64{5, 9},
		},
		{
			name: "unknown start sorts last",
			jobs: []gh.Job{
				{ID: 6, RunStatus: "queued"},
				{ID: 7, RunStatus: "queued", RunStartedAt: base},
			},
			want: []int64{7, 6},
		},
		{
			name: "status comparison is case insensitive",
			jobs: []gh.Job{
				{ID: 8, RunStatus: "Queued", RunStartedAt: base},
				{ID: 10, RunStatus: "In_Progress", RunStartedAt: base.Add(time.Hour)},
			},
			want: []int64{10, 8},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			sortRunCandidates(tc.jobs)
			got := make([]int64, 0, len(tc.jobs))
			for _, job := range tc.jobs {
				got = append(got, job.ID)
			}
			if fmt.Sprint(got) != fmt.Sprint(tc.want) {
				t.Fatalf("order=%v want=%v", got, tc.want)
			}
		})
	}
}

func TestRunnerEnvForRunAppendsOnlyForTagged(t *testing.T) {
	t.Parallel()
	profile := config.Profile{
		Repo:   config.RepoConfig{Owner: "me", Name: "app"},
		Runner: config.RunnerConfig{Labels: []string{"self-hosted", "linux"}, Workdir: "/w", Ephemeral: true},
		Docker: config.DockerProfile{Env: map[string]string{"RUNNER_ALLOW_RUNASROOT": "1"}},
	}
	untagged := runnerEnvForRun(profile, "p-1", "token", "")
	if untagged["RUNNER_LABELS"] != "self-hosted,linux" {
		t.Fatalf("untagged labels=%q", untagged["RUNNER_LABELS"])
	}
	if profile.Runner.Labels[1] != "linux" || len(profile.Runner.Labels) != 2 {
		t.Fatalf("profile labels mutated: %v", profile.Runner.Labels)
	}
	tagged := runnerEnvForRun(profile, "p-1", "token", "run-42")
	if tagged["RUNNER_LABELS"] != "self-hosted,linux,run-42" {
		t.Fatalf("tagged labels=%q", tagged["RUNNER_LABELS"])
	}
	if len(profile.Runner.Labels) != 2 || tagged["RUNNER_ALLOW_RUNASROOT"] != "1" || tagged["RUNNER_TOKEN"] != "token" {
		t.Fatalf("tagged env damaged: %v %v", profile.Runner.Labels, tagged)
	}
	if again := runnerEnvForRun(profile, "p-2", "token", ""); again["RUNNER_LABELS"] != "self-hosted,linux" {
		t.Fatalf("later untagged cycle changed: %q", again["RUNNER_LABELS"])
	}
}

func TestCycleTaggedJobTargetsRunAndWritesClaim(t *testing.T) {
	var posts, deletes, runs atomic.Int32
	srv := priorityServer(t, []prJob{
		{ID: 21, RunID: 7, RunStatus: "in_progress", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
	}, &posts, &deletes)
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
	var launched []string
	s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
		if args[2] == "run" {
			launched = args
		}
		return prDocker(&runs).Run(ctx, "docker", args...)
	}))
	s.Now = func() time.Time { return now }
	var stderr strings.Builder
	s.Stderr = &stderr
	got, err := s.runCycle(context.Background(), p, settings)
	if err != nil || got.state != state.LoopSleeping || runs.Load() != 1 {
		t.Fatalf("cycle=%+v err=%v runs=%d", got, err, runs.Load())
	}
	prArgsContain(t, launched, "RUNNER_LABELS=linux,run-7")
	if !strings.Contains(stderr.String(), "run-target run=7 job=21") {
		t.Fatalf("missing run-target diagnostic: %q", stderr.String())
	}
	claimsOnDisk := claimFiles(t, claims)
	claim, ok := claimsOnDisk["21"]
	if !ok || claim.RunID != 7 || claim.Repo != "me/app" || !claim.ExpiresAt.Equal(now.Add(runClaimTTL)) {
		t.Fatalf("claim=%+v files=%v", claim, claimsOnDisk)
	}
	if !strings.Contains(claim.Container, "gha-p-") {
		t.Fatalf("claim must name the launched container: %q", claim.Container)
	}
	output := stderr.String()
	if !strings.Contains(output, "run-target run=7 job=21") {
		t.Fatalf("run-target diagnostic missing: %q", output)
	}
	if strings.Contains(output, "fake-registration-token") || strings.Contains(strings.ToLower(output), "token") {
		t.Fatalf("diagnostic leaked a token: %q", output)
	}
}

func TestCycleSameRunJobsGetSeparateClaimsAndRunners(t *testing.T) {
	var posts, deletes, runs atomic.Int32
	srv := priorityServer(t, []prJob{
		{ID: 21, RunID: 7, RunStatus: "in_progress", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
		{ID: 22, RunID: 7, RunStatus: "in_progress", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
	}, &posts, &deletes)
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
	names := map[string]bool{}
	for i := 0; i < 2; i++ {
		var launched []string
		s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
			if args[2] == "run" {
				launched = args
			}
			return prDocker(&runs).Run(ctx, "docker", args...)
		}))
		cycleNow := now.Add(time.Duration(i) * time.Second)
		s.Now = func() time.Time { return cycleNow }
		if _, err := s.runCycle(context.Background(), p, settings); err != nil {
			t.Fatal(err)
		}
		prArgsContain(t, launched, "RUNNER_LABELS=linux,run-7")
		prArgsContain(t, launched, "--name")
		names[strings.Join(launched, " ")] = true
	}
	if runs.Load() != 2 || len(names) != 2 {
		t.Fatalf("same run must run in parallel: runs=%d distinct=%d", runs.Load(), len(names))
	}
	claimsOnDisk := claimFiles(t, claims)
	if len(claimsOnDisk) != 2 || claimsOnDisk["21"].Container == claimsOnDisk["22"].Container {
		t.Fatalf("expected two distinct claims: %+v", claimsOnDisk)
	}
	for id, claim := range claimsOnDisk {
		if id != "21" && id != "22" {
			t.Fatalf("unexpected claim %s", id)
		}
		if claim.RunID != 7 {
			t.Fatalf("claim %s run=%d", id, claim.RunID)
		}
	}
}

// TestQueueFallbackNoteIsRateLimitedAndSilentWithoutFindings keeps the
// discrepancy diagnostic useful without turning every idle poll into noise.
func TestQueueFallbackNoteIsRateLimitedAndSilentWithoutFindings(t *testing.T) {
	now := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	var stderr strings.Builder
	s := Supervisor{Now: func() time.Time { return now }, Stderr: &stderr}
	if got := queueFallbackFound([]gh.RepoScanEvidence{{FallbackFound: 0}, {}}); got != 0 {
		t.Fatalf("idle evidence found=%d", got)
	}
	s.noteQueueFallback(2)
	s.noteQueueFallback(3)
	if strings.Count(stderr.String(), "queue fallback") != 1 {
		t.Fatalf("diagnostic not rate limited: %q", stderr.String())
	}
	now = now.Add(queueFallbackNoteInterval)
	s.noteQueueFallback(4)
	if strings.Count(stderr.String(), "queue fallback") != 2 {
		t.Fatalf("diagnostic never resumed: %q", stderr.String())
	}
}

// TestCycleFallbackCandidateSurvivesCapacityLossAndRevalidates proves a
// fallback candidate is not starved while a slot is unavailable and is still
// rechecked immediately before registration when the cached observation aged.
func TestCycleFallbackCandidateSurvivesCapacityLossAndRevalidates(t *testing.T) {
	for _, stale := range []bool{false, true} {
		t.Run(map[bool]string{false: "still queued", true: "became assigned"}[stale], func(t *testing.T) {
			var posts, launches, jobProbes atomic.Int32
			var assigned atomic.Bool
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/repos/me/app/actions/runs":
					if r.URL.Query().Get("status") == "" {
						fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"queued","created_at":"2026-10-07T00:00:00Z"}]}`)
					} else {
						fmt.Fprint(w, `{"workflow_runs":[]}`)
					}
				case "/repos/me/app/actions/runs/9/jobs":
					jobProbes.Add(1)
					if assigned.Load() {
						fmt.Fprint(w, `{"jobs":[{"id":21,"status":"queued","labels":["linux","run-9"],"runner_id":7,"runner_name":"runner-7"}]}`)
					} else {
						fmt.Fprint(w, `{"jobs":[{"id":21,"status":"queued","labels":["linux","run-9"]}]}`)
					}
				case "/repos/me/app/actions/runners/registration-token":
					posts.Add(1)
					fmt.Fprint(w, `{"token":"fake-registration-token"}`)
				default:
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()
			p := loopProfile(t)
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			s := prSupervisor(t, srv, prClaimsDir(t), prDocker(&launches))
			s.GitHub = s.GitHub.WithHostCache(t.TempDir())
			lockFree := false
			s.TryLock = func() (func() error, bool, error) {
				if !lockFree {
					return nil, false, nil
				}
				return func() error { return nil }, true, nil
			}
			var stderr strings.Builder
			s.Stderr = &stderr

			first, err := s.runCycle(context.Background(), p, settings)
			if err != nil || first.state != state.LoopWaitingHost || launches.Load() != 0 || posts.Load() != 0 {
				t.Fatalf("capacity-blocked cycle=%+v err=%v launches=%d posts=%d", first, err, launches.Load(), posts.Load())
			}
			if stale {
				assigned.Store(true)
			}
			lockFree = true
			second, err := s.runCycle(context.Background(), p, settings)
			if err != nil {
				t.Fatal(err)
			}
			if jobProbes.Load() < 2 {
				t.Fatalf("fallback candidate was not revalidated before registration: probes=%d", jobProbes.Load())
			}
			if stale {
				if second.state != state.LoopWaitingHost || launches.Load() != 0 || posts.Load() != 0 {
					t.Fatalf("stale fallback candidate launched: cycle=%+v launches=%d posts=%d", second, launches.Load(), posts.Load())
				}
				return
			}
			if second.state != state.LoopSleeping || launches.Load() != 1 || posts.Load() != 1 {
				t.Fatalf("still-queued fallback candidate starved: cycle=%+v launches=%d posts=%d", second, launches.Load(), posts.Load())
			}
		})
	}
}

func TestCycleFallbackRechecksAdmissionBeforeRegistration(t *testing.T) {
	for _, tc := range []struct {
		name    string
		wantErr error
		state   state.LoopStatus
	}{
		{name: "paused", state: state.LoopPaused},
		{name: "deadline expired", wantErr: errSessionDeadline, state: state.LoopSleeping},
	} {
		t.Run(tc.name, func(t *testing.T) {
			p := loopProfile(t)
			now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
			if tc.wantErr != nil {
				p.Loop.SessionDeadlineFile = deadlinePath(t)
				writeSessionDeadline(t, p.Loop.SessionDeadlineFile, now.Add(3*time.Hour))
			}
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			var posts, launches atomic.Int32
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/repos/me/app/actions/runs":
					if r.URL.Query().Get("status") == "" {
						fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"queued"}]}`)
					} else {
						fmt.Fprint(w, `{"workflow_runs":[]}`)
					}
				case "/repos/me/app/actions/runs/9/jobs":
					fmt.Fprint(w, `{"jobs":[{"id":21,"status":"queued","labels":["linux","run-9"]}]}`)
				case "/repos/me/app/actions/runners/registration-token":
					posts.Add(1)
					fmt.Fprint(w, `{"token":"fake-registration-token"}`)
				default:
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()
			s := prSupervisor(t, srv, prClaimsDir(t), prDocker(&launches))
			s.Now = func() time.Time { return now }
			var probes int
			s.GitHub = gh.NewClient(srv.URL, "TEST_CYCLE_TOKEN", "", nil, loopHTTPFunc(func(r *http.Request) (*http.Response, error) {
				resp, err := srv.Client().Do(r)
				if r.URL.Path == "/repos/me/app/actions/runs/9/jobs" {
					probes++
					if probes == 2 { // change policy while the revalidation GET is in flight
						if tc.wantErr != nil {
							writeSessionDeadline(t, p.Loop.SessionDeadlineFile, now.Add(-time.Minute))
						} else if err := state.SaveAdmissionPolicy(p.Loop.StateFile, state.AdmissionPolicy{Mode: state.AdmissionPaused, DelaySeconds: 60}); err != nil {
							t.Fatal(err)
						}
					}
				}
				return resp, err
			}))

			got, err := s.runCycle(context.Background(), p, settings)
			if !errors.Is(err, tc.wantErr) || got.state != tc.state || probes != 2 || posts.Load() != 0 || launches.Load() != 0 {
				t.Fatalf("state=%s err=%v job probes=%d token posts=%d launches=%d", got.state, err, probes, posts.Load(), launches.Load())
			}
		})
	}
}

// TestCycleFallbackCandidateUsesNormalSafeguards verifies the unfiltered
// fallback path feeds the same launch pipeline: an eligible candidate is
// launched, while a live claim still blocks it without registering a runner.
func TestCycleFallbackCandidateUsesNormalSafeguards(t *testing.T) {
	for _, claimed := range []bool{false, true} {
		t.Run(map[bool]string{false: "no claim", true: "live claim"}[claimed], func(t *testing.T) {
			var posts, launches atomic.Int32
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/repos/me/app/actions/runs":
					if r.URL.Query().Get("status") == "" {
						fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"queued","created_at":"2026-10-07T00:00:00Z"}]}`)
					} else {
						fmt.Fprint(w, `{"workflow_runs":[]}`)
					}
				case "/repos/me/app/actions/runs/9/jobs":
					fmt.Fprint(w, `{"jobs":[{"id":21,"status":"queued","labels":["linux","run-9"]}]}`)
				case "/repos/me/app/actions/runners/registration-token":
					posts.Add(1)
					fmt.Fprint(w, `{"token":"fake-registration-token"}`)
				default:
					t.Errorf("unexpected request: %s %s", r.Method, r.URL)
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()
			p := loopProfile(t)
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			claims := prClaimsDir(t)
			now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
			if claimed {
				writeClaim(t, claims, 21, 9, "gha-p-holder", "me/app", now.Add(runClaimTTL))
			}
			s := prSupervisor(t, srv, claims, prDocker(&launches))
			s.Now = func() time.Time { return now }
			var stderr strings.Builder
			s.Stderr = &stderr
			got, err := s.runCycle(context.Background(), p, settings)
			if err != nil {
				t.Fatal(err)
			}
			if claimed {
				if got.state != state.LoopWaitingHost || launches.Load() != 0 || posts.Load() != 0 {
					t.Fatalf("cycle=%+v launches=%d posts=%d, want claim to block", got, launches.Load(), posts.Load())
				}
				if _, ok := claimFiles(t, claims)["21"]; !ok {
					t.Fatal("fallback candidate removed the live claim")
				}
				if !strings.Contains(stderr.String(), "queue fallback: 1 eligible job(s)") {
					t.Fatalf("missing fallback discrepancy diagnostic: %q", stderr.String())
				}
				return
			}
			if got.state != state.LoopSleeping || launches.Load() != 1 || posts.Load() != 1 {
				t.Fatalf("cycle=%+v launches=%d posts=%d", got, launches.Load(), posts.Load())
			}
			if !strings.Contains(stderr.String(), "queue fallback: 1 eligible job(s)") {
				t.Fatalf("missing fallback discrepancy diagnostic: %q", stderr.String())
			}
		})
	}
}

func TestCycleAllCandidatesClaimedDoesNotLaunch(t *testing.T) {
	var posts, deletes, runs atomic.Int32
	srv := priorityServer(t, []prJob{
		{ID: 21, RunID: 7, RunStatus: "in_progress", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
		{ID: 22, RunID: 8, RunStatus: "queued", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-8"}},
	}, &posts, &deletes)
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
	writeClaim(t, claims, 21, 7, "gha-p-a", "me/app", now.Add(runClaimTTL))
	writeClaim(t, claims, 22, 8, "gha-p-b", "me/app", now.Add(runClaimTTL))
	unlocks := 0
	s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
		return prDocker(&runs).Run(ctx, "docker", args...)
	}))
	s.Now = func() time.Time { return now }
	s.TryLock = func() (func() error, bool, error) {
		return func() error { unlocks++; return nil }, true, nil
	}
	got, err := s.runCycle(context.Background(), p, settings)
	if err != nil || got.state != state.LoopWaitingHost || runs.Load() != 0 || posts.Load() != 0 {
		t.Fatalf("cycle=%+v err=%v runs=%d posts=%d", got, err, runs.Load(), posts.Load())
	}
	if unlocks != 1 || len(claimFiles(t, claims)) != 2 {
		t.Fatalf("unlocks=%d claims=%v", unlocks, claimFiles(t, claims))
	}
}

func TestCycleExpiredClaimIsPrunedAndReplaced(t *testing.T) {
	var posts, deletes, runs atomic.Int32
	srv := priorityServer(t, []prJob{
		{ID: 21, RunID: 7, RunStatus: "queued", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
	}, &posts, &deletes)
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
	writeClaim(t, claims, 21, 7, "gha-p-stale", "me/app", now.Add(-time.Second))
	s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
		return prDocker(&runs).Run(ctx, "docker", args...)
	}))
	s.Now = func() time.Time { return now }
	if _, err := s.runCycle(context.Background(), p, settings); err != nil {
		t.Fatal(err)
	}
	if runs.Load() != 1 {
		t.Fatalf("expired claim must not block: runs=%d", runs.Load())
	}
	claim := claimFiles(t, claims)["21"]
	if claim.Container == "gha-p-stale" || !claim.ExpiresAt.Equal(now.Add(runClaimTTL)) {
		t.Fatalf("expired claim not replaced: %+v", claim)
	}
}

func TestCycleClaimPruningScope(t *testing.T) {
	start := time.Now().UTC()
	// prClaim is one pre-existing claim record: the file name is the job ID.
	type prClaim struct {
		jobID     int64
		runID     int64
		container string
		repo      string
	}
	for _, tc := range []struct {
		name     string
		jobs     []prJob
		claims   []prClaim
		wantGone []string
		wantKept []string
		wantRuns int32
	}{
		{
			// Filtered out of the candidates but still queued: the claim is live.
			name: "filtered out queued job keeps claim",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "queued", Started: start, Labels: []string{"linux", "run-7"}},
				{ID: 22, RunID: 9, RunStatus: "queued", Started: start, Labels: []string{"linux", "gpu"}},
			},
			claims:   []prClaim{{jobID: 22, runID: 9, container: "gha-p-keep", repo: "me/app"}},
			wantKept: []string{"22"},
			wantRuns: 1,
		},
		{
			name: "positive evidence from another repo keeps claim",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "queued", Started: start, Labels: []string{"linux", "run-7"}},
				{ID: 98, RunID: 4, RunStatus: "in_progress", Started: start, JobStatus: "completed"},
			},
			claims:   []prClaim{{jobID: 98, runID: 4, container: "gha-x", repo: "Other/Elsewhere"}},
			wantKept: []string{"98"},
			wantRuns: 1,
		},
		{
			name: "explicit in-progress job is pruned",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "queued", Started: start, Labels: []string{"linux", "run-7"}},
				{ID: 98, RunID: 3, RunStatus: "in_progress", Started: start, JobStatus: "in_progress"},
			},
			claims:   []prClaim{{jobID: 98, runID: 3, container: "gha-x", repo: "me/app"}},
			wantGone: []string{"98"},
			wantRuns: 1,
		},
		{
			name: "scanned repo compare is case insensitive",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "queued", Started: start, Labels: []string{"linux", "run-7"}},
				{ID: 98, RunID: 3, RunStatus: "in_progress", Started: start, JobStatus: "completed"},
			},
			claims:   []prClaim{{jobID: 98, runID: 3, container: "gha-x", repo: "ME/APP"}},
			wantGone: []string{"98"},
			wantRuns: 1,
		},
		{
			name: "job absent from its own run keeps claim",
			jobs: []prJob{
				{ID: 21, RunID: 3, RunStatus: "in_progress", Started: start, Labels: []string{"linux", "run-3"}},
				{ID: 97, RunID: 3, RunStatus: "in_progress", Started: start, JobStatus: "completed"},
			},
			claims:   []prClaim{{jobID: 98, runID: 3, container: "gha-x", repo: "me/app"}},
			wantKept: []string{"98"},
			wantRuns: 1,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var posts, deletes, runs atomic.Int32
			srv := priorityServer(t, tc.jobs, &posts, &deletes)
			defer srv.Close()
			p := loopProfile(t)
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			claims := prClaimsDir(t)
			for _, claim := range tc.claims {
				writeClaim(t, claims, claim.jobID, claim.runID, claim.container, claim.repo, start.Add(runClaimTTL))
			}
			s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
				return prDocker(&runs).Run(ctx, "docker", args...)
			}))
			s.Now = func() time.Time { return start.Add(5 * time.Second) }
			got, err := s.runCycle(context.Background(), p, settings)
			if err != nil {
				t.Fatalf("cycle err=%v", err)
			}
			// Scope tests care about which claims survived, not whether this
			// particular cycle launched: a surviving claim of another loop's
			// candidate legitimately yields waiting-host instead of sleeping.
			switch got.state {
			case state.LoopSleeping, state.LoopWaitingHost:
			default:
				t.Fatalf("unexpected cycle state=%s", got.state)
			}
			if runs.Load() != tc.wantRuns {
				t.Fatalf("runs=%d want=%d", runs.Load(), tc.wantRuns)
			}
			files := claimFiles(t, claims)
			for _, id := range tc.wantGone {
				if _, ok := files[id]; ok {
					t.Errorf("claim %s should have been pruned: %+v", id, files[id])
				}
			}
			for _, id := range tc.wantKept {
				if _, ok := files[id]; !ok {
					t.Errorf("claim %s must survive: %+v", id, files)
				}
			}
		})
	}
}

func TestCycleClaimSurvivesRunMovingFromPendingToQueued(t *testing.T) {
	var moved atomic.Bool
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/repos/me/app/actions/runs":
			var runs string
			switch r.URL.Query().Get("status") {
			case "queued":
				if moved.Load() {
					runs = `{"id":3,"status":"queued"}`
				}
				// Run 3 was pending when the queued page was read. It moves to
				// queued before the pending page, so neither page lists it.
				moved.Store(true)
			case "in_progress":
				runs = `{"id":7,"status":"in_progress"}`
			case "pending":
				if !moved.Load() {
					runs = `{"id":3,"status":"pending"}`
				}
			default:
				t.Errorf("unexpected runs query: %s", r.URL)
			}
			fmt.Fprintf(w, `{"workflow_runs":[%s]}`, runs)
		case "/repos/me/app/actions/runs/7/jobs":
			fmt.Fprint(w, `{"jobs":[{"id":21,"status":"queued","labels":["linux","run-7"]}]}`)
		case "/repos/me/app/actions/runners/registration-token":
			fmt.Fprint(w, `{"token":"fake-registration-token"}`)
		default:
			t.Errorf("unexpected request: %s %s", r.Method, r.URL)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	writeClaim(t, claims, 98, 3, "gha-p-keep", "me/app", time.Now().Add(runClaimTTL-time.Second))
	var launches atomic.Int32
	s := prSupervisor(t, srv, claims, prDocker(&launches))
	if _, err := s.runCycle(context.Background(), p, settings); err != nil || launches.Load() != 1 {
		t.Fatalf("cycle err=%v launches=%d want 1", err, launches.Load())
	}
	if _, ok := claimFiles(t, claims)["98"]; !ok {
		t.Fatal("claim was pruned even though the job's run was missed during a status transition")
	}
}

func TestCycleUntaggedJobWritesNoClaimAndKeepsEnv(t *testing.T) {
	var posts, deletes, runs atomic.Int32
	srv := priorityServer(t, []prJob{
		{ID: 21, RunID: 7, RunStatus: "in_progress", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux"}},
	}, &posts, &deletes)
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	var launched []string
	var stderr strings.Builder
	s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
		if args[2] == "run" {
			launched = args
		}
		return prDocker(&runs).Run(ctx, "docker", args...)
	}))
	s.Stderr = &stderr
	if _, err := s.runCycle(context.Background(), p, settings); err != nil {
		t.Fatal(err)
	}
	if runs.Load() != 1 {
		t.Fatalf("runs=%d", runs.Load())
	}
	prArgsContain(t, launched, "RUNNER_LABELS=linux")
	if strings.Contains(strings.Join(launched, " "), "run-") {
		t.Fatalf("untagged launch gained a run label: %v", launched)
	}
	if _, err := os.Stat(claims); !os.IsNotExist(err) {
		t.Fatalf("untagged workload created a claim dir: %v", err)
	}
	if strings.Contains(stderr.String(), "run-target") {
		t.Fatalf("untagged launch logged a run target: %q", stderr.String())
	}
}

func TestCycleClaimWriteFailureStopsLaunch(t *testing.T) {
	var posts, deletes, runs atomic.Int32
	srv := priorityServer(t, []prJob{
		{ID: 21, RunID: 7, RunStatus: "queued", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
	}, &posts, &deletes)
	defer srv.Close()
	p := loopProfile(t)
	settings, err := validateLoopProfile(p)
	if err != nil {
		t.Fatal(err)
	}
	claims := prClaimsDir(t)
	// A directory in place of the record makes the atomic rename fail while the
	// claim directory itself stays readable.
	if err := os.MkdirAll(filepath.Join(claims, "21.json"), 0o755); err != nil {
		t.Fatal(err)
	}
	var stderr strings.Builder
	s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
		return prDocker(&runs).Run(ctx, "docker", args...)
	}))
	s.Stderr = &stderr
	if _, err := s.runCycle(context.Background(), p, settings); err == nil {
		t.Fatal("claim write failure must stop the cycle")
	}
	if runs.Load() != 0 || posts.Load() != 1 {
		t.Fatalf("runs=%d posts=%d", runs.Load(), posts.Load())
	}
	if strings.Contains(stderr.String(), "run-target") {
		t.Fatalf("failed reservation still announced a target: %q", stderr.String())
	}
	entries, err := os.ReadDir(claims)
	if err != nil || len(entries) != 1 || !entries[0].IsDir() {
		t.Fatalf("temp claim file left behind: %v %v", entries, err)
	}
}

func TestCycleIdleSkipCoversOnlyCompatibleCandidates(t *testing.T) {
	start := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
	for _, tc := range []struct {
		name       string
		jobs       []prJob
		wantSkip   []int64
		wantNoSkip []int64
	}{
		{
			name: "run scoped runner skips own run and untagged",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "in_progress", Started: start, Labels: []string{"linux", "run-7"}},
				{ID: 22, RunID: 8, RunStatus: "queued", Started: start, Labels: []string{"linux", "run-8"}},
				{ID: 23, RunID: 9, RunStatus: "queued", Started: start, Labels: []string{"linux"}},
			},
			wantSkip:   []int64{21, 23},
			wantNoSkip: []int64{22},
		},
		{
			name: "base runner skips only untagged",
			jobs: []prJob{
				{ID: 24, RunID: 7, RunStatus: "in_progress", Started: start, Labels: []string{"linux"}},
				{ID: 25, RunID: 8, RunStatus: "queued", Started: start, Labels: []string{"linux", "run-8"}},
			},
			wantSkip:   []int64{24},
			wantNoSkip: []int64{25},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var posts, deletes, runs atomic.Int32
			srv := priorityServer(t, tc.jobs, &posts, &deletes)
			defer srv.Close()
			p := loopProfile(t)
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			claims := prClaimsDir(t)
			clock := newTestClock(t, start)
			clock.limit = 20
			d := &dockerScript{
				inspect: [][]byte{runningInspect("2026-10-07T00:00:00Z", "2026-10-07T00:00:01Z")},
				logs:    [][]byte{[]byte("safe log")},
			}
			s := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, name string, args ...string) ([]byte, error) {
				switch args[2] {
				case "ps":
					return nil, nil
				case "run":
					runs.Add(1)
					return []byte("c"), nil
				default:
					return d.Run(ctx, name, args...)
				}
			}))
			s.Now, s.Sleep = clock.Now, clock.Sleep
			got, err := s.runCycle(context.Background(), p, settings)
			if err != nil || got.state != state.LoopSleeping {
				t.Fatalf("cycle=%+v err=%v", got, err)
			}
			if deletes.Load() != 1 {
				t.Fatalf("idle withdrawal not authorized: deletes=%d", deletes.Load())
			}
			for _, id := range tc.wantSkip {
				if _, ok := s.skippedJobs[id]; !ok {
					t.Errorf("job %d should be skipped: %v", id, s.skippedJobs)
				}
			}
			for _, id := range tc.wantNoSkip {
				if _, ok := s.skippedJobs[id]; ok {
					t.Errorf("job %d must stay eligible: %v", id, s.skippedJobs)
				}
			}
			if len(s.skippedJobs) != len(tc.wantSkip) {
				t.Fatalf("skip set=%v want=%v", s.skippedJobs, tc.wantSkip)
			}
		})
	}
}

// prBrokenClaimsDir returns a path that os.ReadDir cannot read: the claim store
// is broken, but the path itself exists so nothing can silently recreate it.
func prBrokenClaimsDir(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "claims")
	if err := os.WriteFile(path, []byte("not a directory"), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestCycleBrokenClaimDirFailsClosedForTaggedAndFallsBackUntagged(t *testing.T) {
	start := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
	broken := prBrokenClaimsDir(t)
	for _, tc := range []struct {
		name       string
		jobs       []prJob
		wantRuns   int32
		wantPosts  int32
		wantLabels string
		wantErr    bool
	}{
		{
			name: "tagged only fails closed",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "in_progress", Started: start, Labels: []string{"linux", "run-7"}},
			},
			wantErr: true,
		},
		{
			name: "tagged then untagged fallback launches untagged",
			jobs: []prJob{
				{ID: 21, RunID: 7, RunStatus: "in_progress", Started: start, Labels: []string{"linux", "run-7"}},
				{ID: 22, RunID: 8, RunStatus: "queued", Started: start, Labels: []string{"linux"}},
			},
			wantRuns:   1,
			wantPosts:  1,
			wantLabels: "linux",
		},
		{
			name: "untagged only is best effort",
			jobs: []prJob{
				{ID: 22, RunID: 8, RunStatus: "queued", Started: start, Labels: []string{"linux"}},
			},
			wantRuns:   1,
			wantPosts:  1,
			wantLabels: "linux",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var posts, deletes, runs atomic.Int32
			srv := priorityServer(t, tc.jobs, &posts, &deletes)
			defer srv.Close()
			p := loopProfile(t)
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			var launched []string
			var stderr strings.Builder
			s := prSupervisor(t, srv.Server, broken, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
				if args[2] == "run" {
					launched = args
				}
				return prDocker(&runs).Run(ctx, "docker", args...)
			}))
			s.Now = func() time.Time { return start }
			s.Stderr = &stderr
			got, err := s.runCycle(context.Background(), p, settings)
			if (err != nil) != tc.wantErr {
				t.Fatalf("cycle=%+v err=%v wantErr=%t", got, err, tc.wantErr)
			}
			if runs.Load() != tc.wantRuns || posts.Load() != tc.wantPosts {
				t.Fatalf("runs=%d want %d, posts=%d want %d", runs.Load(), tc.wantRuns, posts.Load(), tc.wantPosts)
			}
			if tc.wantLabels != "" {
				prArgsContain(t, launched, "RUNNER_LABELS="+tc.wantLabels)
				if strings.Contains(strings.Join(launched, " "), "run-") {
					t.Fatalf("untagged fallback gained a run label: %v", launched)
				}
				if strings.Contains(stderr.String(), "run-target") {
					t.Fatalf("untagged fallback logged a run target: %q", stderr.String())
				}
			}
			if info, err := os.Stat(broken); err != nil || info.IsDir() {
				t.Fatalf("broken claim path changed: %v %v", info, err)
			}
		})
	}
}

func TestCycleRunFailureReleasesClaimOnlyWhenNotFound(t *testing.T) {
	for _, tc := range []struct {
		name        string
		inspect     [][]byte
		inspectErrs []error
		notFound    bool
	}{
		{
			name:        "container not found releases the new claim",
			inspect:     [][]byte{[]byte("No such object")},
			inspectErrs: []error{errors.New("missing")},
			notFound:    true,
		},
		{
			name: "ambiguous inspect keeps the claim",
			inspect: [][]byte{
				[]byte("daemon down"),
				containerInspectJSON("exited", "2026-10-07T00:00:00Z", "2026-10-07T00:00:01Z", 0),
			},
			inspectErrs: []error{errors.New("daemon down"), nil},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var posts, deletes, runs atomic.Int32
			srv := priorityServer(t, []prJob{
				{ID: 21, RunID: 7, RunStatus: "in_progress", Started: time.Date(2026, 10, 7, 0, 0, 0, 0, time.UTC), Labels: []string{"linux", "run-7"}},
			}, &posts, &deletes)
			defer srv.Close()
			p := loopProfile(t)
			settings, err := validateLoopProfile(p)
			if err != nil {
				t.Fatal(err)
			}
			claims := prClaimsDir(t)
			now := time.Date(2026, 10, 7, 0, 5, 0, 0, time.UTC)
			d := &dockerScript{inspect: tc.inspect, inspectErrs: tc.inspectErrs, logs: [][]byte{[]byte("safe log")}}
			first := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, name string, args ...string) ([]byte, error) {
				switch args[2] {
				case "ps":
					return nil, nil
				case "run":
					runs.Add(1)
					return nil, errors.New("run timeout")
				default:
					return d.Run(ctx, name, args...)
				}
			}))
			first.Now = func() time.Time { return now }
			if _, err := first.runCycle(context.Background(), p, settings); tc.notFound && err == nil {
				t.Fatal("not-found launch must surface the run error")
			}
			if tc.notFound {
				if files := claimFiles(t, claims); len(files) != 0 {
					t.Fatalf("not-found launch kept a stale claim: %+v", files)
				}
				// A second loop may try before the TTL, with the same queue data.
				second := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
					return prDocker(&runs).Run(ctx, "docker", args...)
				}))
				second.Now = func() time.Time { return now.Add(time.Second) }
				got, err := second.runCycle(context.Background(), p, settings)
				if err != nil || got.state != state.LoopSleeping {
					t.Fatalf("second cycle=%+v err=%v", got, err)
				}
				if runs.Load() != 2 {
					t.Fatalf("second loop did not try: runs=%d", runs.Load())
				}
				return
			}

			// Ambiguous: the reservation survives both the failed launch and the
			// next loop's pruning, so no duplicate runner is started.
			if _, ok := claimFiles(t, claims)["21"]; !ok {
				t.Fatal("ambiguous launch lost its claim")
			}
			second := prSupervisor(t, srv.Server, claims, loopRunnerFunc(func(ctx context.Context, _ string, args ...string) ([]byte, error) {
				return prDocker(&runs).Run(ctx, "docker", args...)
			}))
			second.Now = func() time.Time { return now.Add(time.Second) }
			got, err := second.runCycle(context.Background(), p, settings)
			if err != nil || got.state != state.LoopWaitingHost {
				t.Fatalf("second cycle=%+v err=%v", got, err)
			}
			if runs.Load() != 1 {
				t.Fatalf("ambiguous claim must block a second launch: runs=%d", runs.Load())
			}
			if _, ok := claimFiles(t, claims)["21"]; !ok {
				t.Fatal("ambiguous claim was removed by the second loop")
			}
		})
	}
}

func TestPruneRunClaimsRequiresFreshEvidenceForSameRun(t *testing.T) {
	start := time.Date(2026, 11, 30, 12, 0, 0, 0, time.UTC)
	now := start.Add(5 * time.Second)
	for _, tc := range []struct {
		name      string
		scanStart time.Time
		runID     int64
		wantKept  bool
	}{
		{name: "post-claim snapshot", scanStart: start.Add(time.Second), runID: 3},
		{name: "snapshot predates reservation", scanStart: start.Add(-time.Second), runID: 3, wantKept: true},
		{name: "snapshot at reservation instant", scanStart: start, runID: 3, wantKept: true},
		{name: "snapshot without timestamp", runID: 3, wantKept: true},
		{name: "different run", scanStart: start.Add(time.Second), runID: 4, wantKept: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			writeClaim(t, dir, 98, 3, "gha-x", "me/app", start.Add(runClaimTTL))
			s := Supervisor{RunClaimsDir: dir, Now: func() time.Time { return now }}
			active, err := s.pruneRunClaims([]gh.RepoScanEvidence{{
				Repo:               gh.Repository{Owner: "me", Name: "app"},
				ScanStart:          tc.scanStart,
				NonQueuedJobsByRun: map[int64]map[int64]bool{tc.runID: {98: true}},
			}})
			if err != nil {
				t.Fatal(err)
			}
			files := claimFiles(t, dir)
			_, exists := files["98"]
			if exists != tc.wantKept {
				t.Fatalf("claim exists=%t want %t: %+v", exists, tc.wantKept, files)
			}
			if active[98] != tc.wantKept {
				t.Fatalf("active[98]=%t want %t", active[98], tc.wantKept)
			}
		})
	}
}

func TestQueuedThenInProgressKeepsStrongerMetadataWithoutExtraJobs(t *testing.T) {
	t.Setenv("TEST_QUEUED_ACTIVE_TOKEN", "queued-active-token")
	var runsRequests, jobsRequests atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == "/repos/me/app/actions/runs":
			runsRequests.Add(1)
			switch r.URL.Query().Get("status") {
			case "queued":
				fmt.Fprint(w, `{"total_count":1,"workflow_runs":[{"id":100,"status":"queued","run_started_at":"2026-11-30T08:00:00Z"}]}`)
			case "in_progress":
				fmt.Fprint(w, `{"total_count":2,"workflow_runs":[`+
					`{"id":100,"status":"in_progress","run_started_at":"2026-11-30T08:00:00Z"},`+
					`{"id":200,"status":"in_progress","run_started_at":"2026-11-30T10:00:00Z"}]}`)
			case "pending":
				fmt.Fprint(w, `{"total_count":0,"workflow_runs":[]}`)
			default:
				t.Errorf("status: %s", r.URL.Query().Get("status"))
			}
		case r.URL.Path == "/repos/me/app/actions/runs/100/jobs":
			jobsRequests.Add(1)
			fmt.Fprint(w, `{"total_count":1,"jobs":[{"id":101,"status":"queued","labels":["linux"]}]}`)
		case r.URL.Path == "/repos/me/app/actions/runs/200/jobs":
			jobsRequests.Add(1)
			fmt.Fprint(w, `{"total_count":1,"jobs":[{"id":201,"status":"queued","labels":["linux"]}]}`)
		default:
			t.Errorf("path: %s", r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	c := gh.NewClient(srv.URL, "TEST_QUEUED_ACTIVE_TOKEN", "", nil, srv.Client())
	got, err := c.QueuedJobs(context.Background(),
		[]gh.Repository{{Owner: "me", Name: "app"}}, []string{"linux"})
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 2 {
		t.Fatalf("jobs=%+v", got)
	}
	// Run 100 was queued during the first filter and in_progress during the
	// second. It must keep the stronger in_progress metadata, so the older run
	// still sorts ahead of the newer active run 200.
	sortRunCandidates(got)
	if got[0].ID != 101 || got[1].ID != 201 {
		t.Fatalf("order=%d,%d want 101,201 (queued-then-active run must outrank newer active)", got[0].ID, got[1].ID)
	}
	if got[0].RunStatus != "in_progress" || got[1].RunStatus != "in_progress" {
		t.Fatalf("run statuses=%q,%q", got[0].RunStatus, got[1].RunStatus)
	}
	if !got[0].RunStartedAt.Equal(time.Date(2026, 11, 30, 8, 0, 0, 0, time.UTC)) ||
		!got[1].RunStartedAt.Equal(time.Date(2026, 11, 30, 10, 0, 0, 0, time.UTC)) {
		t.Fatalf("start times=%v,%v", got[0].RunStartedAt, got[1].RunStartedAt)
	}
	if runsRequests.Load() != 3 || jobsRequests.Load() != 2 {
		t.Fatalf("requests runs=%d jobs=%d want 3,2 (no re-request of the overlapping run's jobs)",
			runsRequests.Load(), jobsRequests.Load())
	}
}

// The production default must stay on /run and tests must be able to keep it.
func TestRunClaimsDirDefaultsToRunPath(t *testing.T) {
	t.Parallel()
	s := Supervisor{}
	if got := s.runClaimsDir(); got != DefaultRunClaimsDir {
		t.Fatalf("default claim dir=%q", got)
	}
	s.RunClaimsDir = "/tmp/injected"
	if got := s.runClaimsDir(); got != "/tmp/injected" {
		t.Fatalf("injected claim dir=%q", got)
	}
	if !filepath.IsAbs(DefaultRunClaimsDir) || DefaultRunClaimsDir != "/run/gha-runner-tui/run-claims" {
		t.Fatalf("unexpected default: %q", DefaultRunClaimsDir)
	}
}

var _ = dockerpkg.ContainerInfo{}
