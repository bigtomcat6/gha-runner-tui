package github

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// TestQueuedJobsFallbackFindsEligibleWhenFilteredEmpty reproduces the
// bigtomcat6/git-tree-viewer run 46477389870 case: status-filtered runs
// listings report zero queued/in_progress/pending runs, yet the unfiltered
// recent runs list contains a queued run whose jobs are eligible. The loop
// must discover that work through a bounded fallback scan instead of
// reporting idle.
func TestQueuedJobsFallbackFindsEligibleWhenFilteredEmpty(t *testing.T) {
	t.Setenv("TEST_FALLBACK_TOKEN", "fallback-token")
	var requests atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests.Add(1)
		if r.Method != http.MethodGet {
			t.Errorf("method: %s", r.Method)
		}
		switch r.URL.Path {
		case "/repos/me/app/actions/runs":
			status := r.URL.Query().Get("status")
			switch status {
			case "queued", "in_progress", "pending":
				// Filtered scans miss the run entirely, matching the reported
				// GitHub behaviour that triggered this fix.
				fmt.Fprint(w, `{"workflow_runs":[]}`)
			case "":
				// Unfiltered recent listing exposes the queued run so the
				// fallback can recover it without paginating history.
				fmt.Fprint(w, `{"workflow_runs":[{"id":46477389870,"status":"queued","created_at":"2026-11-30T10:00:00Z"}]}`)
			default:
				t.Errorf("unexpected status filter: %q", status)
				http.NotFound(w, r)
			}
		case "/repos/me/app/actions/runs/46477389870/jobs":
			fmt.Fprint(w, `{"jobs":[
				{"id":1,"status":"queued","labels":["self-hosted","Linux"]},
				{"id":2,"status":"queued","labels":["self-hosted","Linux"]},
				{"id":3,"status":"queued","labels":["self-hosted","Linux"]},
				{"id":4,"status":"queued","labels":["self-hosted","Linux"]}]}`)
		default:
			t.Errorf("unexpected path: %s", r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	c := NewClient(srv.URL, "TEST_FALLBACK_TOKEN", "", nil, srv.Client())
	jobs, err := c.QueuedJobs(context.Background(), []Repository{{Owner: "me", Name: "app"}}, []string{"self-hosted", "Linux"})
	if err != nil {
		t.Fatalf("QueuedJobs returned error: %v", err)
	}
	if len(jobs) == 0 {
		t.Fatalf("expected fallback to surface eligible jobs, got none; requests=%d", requests.Load())
	}
	for _, job := range jobs {
		if job.RunID != 46477389870 || job.Status != "queued" || job.RunStatus != "queued" {
			t.Fatalf("unexpected job from fallback: %+v", job)
		}
	}
	if requests.Load() != 5 {
		t.Fatalf("requests=%d want 5 (3 filtered run scans + 1 unfiltered + 1 jobs)", requests.Load())
	}
}

// TestQueuedJobsFallbackKeepsNormalPathFree proves a successful filtered scan
// never pays for the fallback request.
func TestQueuedJobsFallbackKeepsNormalPathFree(t *testing.T) {
	t.Setenv("TEST_FALLBACK_NORMAL_TOKEN", "fallback-normal-token")
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/repos/me/app/actions/runs":
			if r.URL.Query().Get("status") == "" {
				t.Errorf("unfiltered fallback ran although eligible work exists")
				http.NotFound(w, r)
				return
			}
			fmt.Fprint(w, `{"workflow_runs":[{"id":5,"status":"queued"}]}`)
		case "/repos/me/app/actions/runs/5/jobs":
			fmt.Fprint(w, `{"jobs":[{"id":1,"status":"queued","labels":["self-hosted","linux"]}]}`)
		default:
			t.Errorf("unexpected path: %s", r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	c := NewClient(srv.URL, "TEST_FALLBACK_NORMAL_TOKEN", "", nil, srv.Client())
	jobs, err := c.QueuedJobs(context.Background(), []Repository{{Owner: "me", Name: "app"}}, []string{"linux"})
	if err != nil || len(jobs) != 1 || jobs[0].ID != 1 {
		t.Fatalf("jobs=%v err=%v", jobs, err)
	}
}

// TestQueuedJobsFallbackRejectsAssignedOrWrongLabel ensures the fallback does
// not bypass label or assignment safeguards: completed jobs, mismatched labels
// and already-assigned queued jobs must remain excluded even when they appear
// in the unfiltered recent run list.
func TestQueuedJobsFallbackRejectsAssignedOrWrongLabel(t *testing.T) {
	t.Setenv("TEST_FALLBACK_REJECT_TOKEN", "fallback-reject-token")
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet {
			t.Errorf("method: %s", r.Method)
		}
		switch r.URL.Path {
		case "/repos/me/app/actions/runs":
			status := r.URL.Query().Get("status")
			if status == "" {
				fmt.Fprint(w, `{"workflow_runs":[{"id":99,"status":"queued","created_at":"2026-11-30T10:00:00Z"}]}`)
			} else {
				fmt.Fprint(w, `{"workflow_runs":[]}`)
			}
		case "/repos/me/app/actions/runs/99/jobs":
			fmt.Fprint(w, `{"jobs":[
				{"id":1,"status":"completed","labels":["self-hosted","Linux"]},
				{"id":2,"status":"in_progress","labels":["self-hosted","Linux"]},
				{"id":3,"status":"queued","labels":["ubuntu-latest"]},
				{"id":4,"status":"queued","labels":[]},
				{"id":5,"status":"queued","labels":["self-hosted","Linux"],"runner_id":7,"runner_name":"runner-7"},
				{"id":6,"status":"queued","labels":["self-hosted","Linux"]}]}`)
		default:
			t.Errorf("unexpected path: %s", r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	c := NewClient(srv.URL, "TEST_FALLBACK_REJECT_TOKEN", "", nil, srv.Client())
	jobs, err := c.QueuedJobs(context.Background(), []Repository{{Owner: "me", Name: "app"}}, []string{"self-hosted", "Linux"})
	if err != nil {
		t.Fatalf("QueuedJobs returned error: %v", err)
	}
	if len(jobs) != 1 || jobs[0].ID != 6 {
		t.Fatalf("fallback should keep only the eligible unassigned job, got %+v", jobs)
	}
}

// TestQueuedJobsFallbackIsBoundedAndCooledDown ensures one unfiltered page is
// read, at most queueFallbackRunLimit job probes are made, and repeated idle
// polls reuse the shared fallback discovery/observation caches until their
// cooldowns expire.
func TestQueuedJobsFallbackIsBoundedAndCooledDown(t *testing.T) {
	t.Setenv("TEST_FALLBACK_CACHE_TOKEN", "fallback-cache-token")
	var runs, jobs atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == "/repos/me/app/actions/runs" && r.URL.Query().Get("status") != "":
			runs.Add(1)
			fmt.Fprint(w, `{"workflow_runs":[]}`)
		case r.URL.Path == "/repos/me/app/actions/runs":
			runs.Add(1)
			entries := ""
			for i := 1; i <= 20; i++ {
				if i > 1 {
					entries += ","
				}
				entries += fmt.Sprintf(`{"id":%d,"status":"queued","created_at":"2026-11-30T10:00:00Z"}`, i)
			}
			fmt.Fprintf(w, `{"workflow_runs":[%s]}`, entries)
		case strings.HasPrefix(r.URL.Path, "/repos/me/app/actions/runs/") && strings.HasSuffix(r.URL.Path, "/jobs"):
			jobs.Add(1)
			fmt.Fprint(w, `{"jobs":[{"id":1,"status":"queued","labels":["self-hosted","linux"]}]}`)
		default:
			t.Errorf("unexpected request: %s", r.URL)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	dir := t.TempDir()
	now := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	clock := func() time.Time { return now }
	c := newCachedClient(t, srv.URL, "TEST_FALLBACK_CACHE_TOKEN", dir, srv.Client())
	c.now = clock
	c.cache.now = clock
	repos := []Repository{{Owner: "me", Name: "app"}}
	labels := []string{"self-hosted", "linux"}

	got, err := c.QueuedJobs(context.Background(), repos, labels)
	if err != nil || len(got) == 0 {
		t.Fatalf("first fallback jobs=%v err=%v", got, err)
	}
	if runs.Load() != 4 || jobs.Load() != queueFallbackRunLimit {
		t.Fatalf("requests runs=%d jobs=%d want 3 filtered + 1 unfiltered and %d job probes", runs.Load(), jobs.Load(), queueFallbackRunLimit)
	}

	now = now.Add(10 * time.Second)
	got, err = c.QueuedJobs(context.Background(), repos, labels)
	if err != nil || len(got) == 0 {
		t.Fatalf("cached fallback jobs=%v err=%v", got, err)
	}
	if runs.Load() != 4 || jobs.Load() != queueFallbackRunLimit {
		t.Fatalf("cached fallback hit GitHub: runs=%d jobs=%d", runs.Load(), jobs.Load())
	}

	now = now.Add(queueFallbackDiscoveryTTL - 10*time.Second)
	if _, err := c.QueuedJobs(context.Background(), repos, labels); err != nil {
		t.Fatal(err)
	}
	if runs.Load() != 8 || jobs.Load() != 2*queueFallbackRunLimit {
		t.Fatalf("expired fallback was not refreshed: runs=%d jobs=%d", runs.Load(), jobs.Load())
	}
}

// TestQueuedJobsFallbackErrorFailsClosed ensures a fallback network/auth failure
// is never reported as an empty queue, which would hide demand from the loop.
func TestQueuedJobsFallbackErrorFailsClosed(t *testing.T) {
	t.Setenv("TEST_FALLBACK_ERR_TOKEN", "fallback-error-token")
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/repos/me/app/actions/runs" && r.URL.Query().Get("status") == "" {
			http.Error(w, `{"message":"boom"}`, http.StatusInternalServerError)
			return
		}
		fmt.Fprint(w, `{"workflow_runs":[]}`)
	}))
	defer srv.Close()
	c := NewClient(srv.URL, "TEST_FALLBACK_ERR_TOKEN", "", nil, srv.Client())
	jobs, evidence, err := c.QueuedJobsWithSnapshot(context.Background(),
		[]Repository{{Owner: "me", Name: "app"}}, []string{"linux"})
	if err == nil {
		t.Fatal("expected fallback error to fail closed")
	}
	var apiErr *APIError
	if !errors.As(err, &apiErr) || apiErr.StatusCode != http.StatusInternalServerError {
		t.Fatalf("err=%v", err)
	}
	if jobs != nil || evidence != nil {
		t.Fatalf("jobs=%v evidence=%v, want nil outputs on fallback error", jobs, evidence)
	}
}

// TestQueuedJobsFallbackDiscoveryCooldownSurvivesRegistration proves two
// clients share discovery/job caches and a successful registration token does
// not reset the per-repository discovery cooldown. The same still-queued job is
// returned again, so launch capacity does not starve it.
func TestQueuedJobsFallbackDiscoveryCooldownSurvivesRegistration(t *testing.T) {
	t.Setenv("TEST_FALLBACK_SHARED_TOKEN", "fallback-shared-token")
	var filtered, unfiltered, jobs, tokens atomic.Int32
	mux := http.NewServeMux()
	mux.HandleFunc("/repos/me/app/actions/runs", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("status") == "" {
			unfiltered.Add(1)
			fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"queued","created_at":"2026-11-30T10:00:00Z"}]}`)
			return
		}
		filtered.Add(1)
		fmt.Fprint(w, `{"workflow_runs":[]}`)
	})
	mux.HandleFunc("/repos/me/app/actions/runs/9/jobs", func(w http.ResponseWriter, r *http.Request) {
		jobs.Add(1)
		fmt.Fprint(w, `{"jobs":[{"id":21,"status":"queued","labels":["self-hosted","linux"]}]}`)
	})
	mux.HandleFunc("/repos/me/app/actions/runners/registration-token", func(w http.ResponseWriter, r *http.Request) {
		tokens.Add(1)
		fmt.Fprint(w, `{"token":"fake-registration-token"}`)
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	dir := t.TempDir()
	now := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	clock := func() time.Time { return now }
	a := newCachedClient(t, srv.URL, "TEST_FALLBACK_SHARED_TOKEN", dir, srv.Client())
	a.now, a.cache.now = clock, clock
	b := newCachedClient(t, srv.URL, "TEST_FALLBACK_SHARED_TOKEN", dir, srv.Client())
	b.now, b.cache.now = clock, clock
	repos := []Repository{{Owner: "me", Name: "app"}}
	labels := []string{"self-hosted", "linux"}

	for i, c := range []Client{a, b} {
		got, err := c.QueuedJobs(context.Background(), repos, labels)
		if err != nil || len(got) != 1 || got[0].ID != 21 || !got[0].DiscoveredByFallback {
			t.Fatalf("client %d jobs=%+v err=%v", i, got, err)
		}
	}
	if unfiltered.Load() != 1 || jobs.Load() != 1 {
		t.Fatalf("shared fallback caches missed: unfiltered=%d jobs=%d", unfiltered.Load(), jobs.Load())
	}

	if _, err := a.CreateRegistrationToken(context.Background(), "me", "app"); err != nil {
		t.Fatal(err)
	}
	now = now.Add(5 * time.Second)
	got, err := b.QueuedJobs(context.Background(), repos, labels)
	if err != nil || len(got) != 1 || got[0].ID != 21 {
		t.Fatalf("still-queued fallback job lost after registration: jobs=%+v err=%v", got, err)
	}
	if unfiltered.Load() != 1 {
		t.Fatalf("registration reset the discovery cooldown: unfiltered=%d", unfiltered.Load())
	}
	if jobs.Load() != 2 {
		t.Fatalf("repo registration should refresh only job observations: jobs=%d", jobs.Load())
	}
}

// TestQueuedJobsFallbackDropsCachedJobAfterNewerNormalObservation covers the
// stale-cache case: a newer normal scan proves the cached fallback job is now
// in_progress, so a cache hit must not return it.
func TestQueuedJobsFallbackDropsCachedJobAfterNewerNormalObservation(t *testing.T) {
	t.Setenv("TEST_FALLBACK_STALE_TOKEN", "fallback-stale-token")
	var active atomic.Bool
	var unfiltered, runJobs atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/repos/me/app/actions/runs":
			switch r.URL.Query().Get("status") {
			case "":
				unfiltered.Add(1)
				fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"queued","created_at":"2026-11-30T10:00:00Z"}]}`)
			case "in_progress":
				if active.Load() {
					fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"in_progress","created_at":"2026-11-30T10:00:00Z"}]}`)
				} else {
					fmt.Fprint(w, `{"workflow_runs":[]}`)
				}
			default:
				fmt.Fprint(w, `{"workflow_runs":[]}`)
			}
		case "/repos/me/app/actions/runs/9/jobs":
			runJobs.Add(1)
			status := "queued"
			if active.Load() {
				status = "in_progress"
			}
			fmt.Fprintf(w, `{"jobs":[{"id":21,"status":%q,"labels":["self-hosted","linux"]}]}`, status)
		default:
			t.Errorf("unexpected path: %s", r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	dir := t.TempDir()
	now := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	clock := func() time.Time { return now }
	c := newCachedClient(t, srv.URL, "TEST_FALLBACK_STALE_TOKEN", dir, srv.Client())
	c.now, c.cache.now = clock, clock
	repos := []Repository{{Owner: "me", Name: "app"}}
	labels := []string{"self-hosted", "linux"}

	got, err := c.QueuedJobs(context.Background(), repos, labels)
	if err != nil || len(got) != 1 || got[0].ID != 21 {
		t.Fatalf("first jobs=%+v err=%v", got, err)
	}
	active.Store(true)
	now = now.Add(25 * time.Second) // normal scan expired, fallback observations still fresh
	got, err = c.QueuedJobs(context.Background(), repos, labels)
	if err != nil || len(got) != 0 {
		t.Fatalf("stale fallback job returned after newer normal observation: jobs=%+v err=%v", got, err)
	}
	if unfiltered.Load() != 1 || runJobs.Load() != 2 {
		t.Fatalf("unexpected probes: unfiltered=%d runJobs=%d", unfiltered.Load(), runJobs.Load())
	}
}

// TestQueuedJobsFallbackDiscoveryErrorCoolsDown verifies a failed discovery
// fails closed without reissuing the request each poll, including across an
// organization registration invalidation, and never exposes response bodies.
func TestQueuedJobsFallbackDiscoveryErrorCoolsDown(t *testing.T) {
	t.Setenv("TEST_FALLBACK_DISCOVERY_ERR_TOKEN", "fallback-discovery-error-token")
	var unfiltered, orgTokens atomic.Int32
	mux := http.NewServeMux()
	mux.HandleFunc("/repos/me/app/actions/runs", func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Query().Get("status") == "" {
			unfiltered.Add(1)
			http.Error(w, `{"message":"{{SECRET_response_body_secret}}"}`, http.StatusInternalServerError)
			return
		}
		fmt.Fprint(w, `{"workflow_runs":[]}`)
	})
	mux.HandleFunc("/orgs/acme/actions/runners/registration-token", func(w http.ResponseWriter, r *http.Request) {
		orgTokens.Add(1)
		fmt.Fprint(w, `{"token":"fake-registration-token"}`)
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	dir := t.TempDir()
	now := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	clock := func() time.Time { return now }
	c := newCachedClient(t, srv.URL, "TEST_FALLBACK_DISCOVERY_ERR_TOKEN", dir, srv.Client())
	c.now, c.cache.now = clock, clock
	repos := []Repository{{Owner: "me", Name: "app"}}

	_, _, first := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"})
	if first == nil || unfiltered.Load() != 1 {
		t.Fatalf("first err=%v unfiltered=%d", first, unfiltered.Load())
	}
	if _, err := c.CreateOrgRegistrationToken(context.Background(), "acme"); err != nil || orgTokens.Load() != 1 {
		t.Fatalf("org token err=%v count=%d", err, orgTokens.Load())
	}
	_, _, second := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"})
	if second == nil || unfiltered.Load() != 1 {
		t.Fatalf("cached discovery error retried: err=%v unfiltered=%d", second, unfiltered.Load())
	}
	if !errors.Is(second, errFallbackDiscovery) {
		t.Fatalf("cached discovery error=%v, want fail-closed marker", second)
	}
	for _, err := range []error{first, second} {
		if strings.Contains(err.Error(), "{{SECRET_response_body_secret}}") ||
			strings.Contains(err.Error(), "fallback-discovery-error-token") {
			t.Fatalf("error leaked credentials or response body: %v", err)
		}
	}

	now = now.Add(queueFallbackDiscoveryTTL + time.Second)
	if _, _, err := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"}); err == nil || unfiltered.Load() != 2 {
		t.Fatalf("discovery error did not retry after cooldown: err=%v unfiltered=%d", err, unfiltered.Load())
	}
}

// TestQueuedJobsFallbackJobErrorCoolsDown verifies job observation failures
// also fail closed without a per-poll retry storm.
func TestQueuedJobsFallbackJobErrorCoolsDown(t *testing.T) {
	t.Setenv("TEST_FALLBACK_JOB_ERR_TOKEN", "fallback-job-error-token")
	var jobs, tokens atomic.Int32
	var normalHidesRun10 atomic.Bool
	mux := http.NewServeMux()
	mux.HandleFunc("/repos/me/app/actions/runs", func(w http.ResponseWriter, r *http.Request) {
		switch status := r.URL.Query().Get("status"); {
		case status == "":
			fmt.Fprint(w, `{"workflow_runs":[{"id":9,"status":"queued"},{"id":10,"status":"queued"}]}`)
		case status == "queued" && !normalHidesRun10.Load():
			fmt.Fprint(w, `{"workflow_runs":[{"id":10,"status":"queued"}]}`)
		default:
			fmt.Fprint(w, `{"workflow_runs":[]}`)
		}
	})
	mux.HandleFunc("/repos/me/app/actions/runs/10/jobs", func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, `{"jobs":[]}`)
	})
	mux.HandleFunc("/repos/me/app/actions/runs/9/jobs", func(w http.ResponseWriter, r *http.Request) {
		jobs.Add(1)
		http.Error(w, `{"message":"{{SECRET_job_body_secret}}"}`, http.StatusInternalServerError)
	})
	mux.HandleFunc("/repos/me/app/actions/runners/registration-token", func(w http.ResponseWriter, r *http.Request) {
		tokens.Add(1)
		fmt.Fprint(w, `{"token":"fake-registration-token"}`)
	})
	mux.HandleFunc("/orgs/acme/actions/runners/registration-token", func(w http.ResponseWriter, r *http.Request) {
		tokens.Add(1)
		fmt.Fprint(w, `{"token":"fake-registration-token"}`)
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	dir := t.TempDir()
	now := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	clock := func() time.Time { return now }
	c := newCachedClient(t, srv.URL, "TEST_FALLBACK_JOB_ERR_TOKEN", dir, srv.Client())
	c.now, c.cache.now = clock, clock
	repos := []Repository{{Owner: "me", Name: "app"}}

	_, _, first := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"})
	if first == nil || jobs.Load() != 1 {
		t.Fatalf("first err=%v jobs=%d", first, jobs.Load())
	}
	// Registration unlinks this path without the scan lock. A failure must
	// never be written there, even while a registration is in flight.
	key := c.fallbackJobsKey("fallback-job-error-token", repos[0])
	if _, err := os.Stat(filepath.Join(dir, "fallback-jobs", key+".json")); !errors.Is(err, os.ErrNotExist) {
		t.Errorf("failure occupied the invalidatable observation path: stat err=%v", err)
	}
	if _, err := c.CreateRegistrationToken(context.Background(), "me", "app"); err != nil {
		t.Fatal(err)
	}
	if _, err := c.CreateOrgRegistrationToken(context.Background(), "acme"); err != nil || tokens.Load() != 2 {
		t.Fatalf("registration tokens err=%v count=%d", err, tokens.Load())
	}
	_, _, second := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"})
	if second == nil || jobs.Load() != 1 {
		t.Fatalf("cached job error retried after registrations: err=%v jobs=%d", second, jobs.Load())
	}
	if !errors.Is(second, errFallbackJobs) {
		t.Fatalf("cached job error=%v, want fail-closed marker", second)
	}
	for _, err := range []error{first, second} {
		if strings.Contains(err.Error(), "{{SECRET_job_body_secret}}") ||
			strings.Contains(err.Error(), "fallback-job-error-token") {
			t.Fatalf("error leaked credentials or response body: %v", err)
		}
	}

	// The refreshed normal scan no longer sees run 10, so fallback's candidate
	// set grows from [9] to [9, 10]. Run 9 must remain on cooldown.
	normalHidesRun10.Store(true)
	now = now.Add(queueShareTTL)
	got, evidence, changedErr := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"})
	if !errors.Is(changedErr, errFallbackJobs) || jobs.Load() != 1 || got != nil || evidence != nil {
		t.Fatalf("changed candidates broke cooldown: err=%v run 9 probes=%d jobs=%v evidence=%v", changedErr, jobs.Load(), got, evidence)
	}

	now = now.Add(queueFallbackIdleTTL - queueShareTTL)
	if _, _, err := c.QueuedJobsWithSnapshot(context.Background(), repos, []string{"linux"}); err == nil || jobs.Load() != 2 {
		t.Fatalf("job error did not retry after cooldown: err=%v run 9 probes=%d", err, jobs.Load())
	}
}

// TestFallbackJobSuperseded checks the newer-normal-observation rule directly.
func TestFallbackJobSuperseded(t *testing.T) {
	observed := time.Date(2026, 11, 30, 14, 0, 0, 0, time.UTC)
	job := Job{ID: 21, RunID: 9}
	for _, tc := range []struct {
		name   string
		normal queueScan
		want   bool
	}{
		{name: "newer nonqueued evidence", normal: queueScan{ScanStart: observed.Add(time.Second), NonQueuedJobsByRun: map[int64]map[int64]bool{9: {21: true}}}, want: true},
		{name: "older nonqueued evidence", normal: queueScan{ScanStart: observed.Add(-time.Second), NonQueuedJobsByRun: map[int64]map[int64]bool{9: {21: true}}}},
		{name: "newer scanned run", normal: queueScan{ScanStart: observed.Add(time.Second), ScannedRuns: map[int64]bool{9: true}}, want: true},
		{name: "newer normal job", normal: queueScan{ScanStart: observed.Add(time.Second), Jobs: []Job{{ID: 21}}}, want: true},
		{name: "same instant", normal: queueScan{ScanStart: observed, ScannedRuns: map[int64]bool{9: true}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := fallbackJobSuperseded(job, tc.normal, observed); got != tc.want {
				t.Fatalf("fallbackJobSuperseded()=%t want %t", got, tc.want)
			}
		})
	}
}

// TestQueuedJobStillEligible verifies the pre-registration revalidation rules.
func TestQueuedJobStillEligible(t *testing.T) {
	t.Setenv("TEST_FALLBACK_REVALIDATE_TOKEN", "fallback-revalidate-token")
	for _, tc := range []struct {
		name      string
		jobStatus string
		labels    []string
		runnerID  int64
		runner    string
		missing   bool
		want      bool
	}{
		{name: "still queued", jobStatus: "queued", labels: []string{"self-hosted", "linux"}, want: true},
		{name: "in progress", jobStatus: "in_progress", labels: []string{"self-hosted", "linux"}},
		{name: "assigned", jobStatus: "queued", labels: []string{"self-hosted", "linux"}, runnerID: 7, runner: "runner-7"},
		{name: "wrong label", jobStatus: "queued", labels: []string{"ubuntu-latest"}},
		{name: "no labels", jobStatus: "queued", labels: nil},
		{name: "job gone", missing: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path != "/repos/me/app/actions/runs/9/jobs" {
					t.Errorf("unexpected path: %s", r.URL.Path)
					http.NotFound(w, r)
					return
				}
				if tc.missing {
					fmt.Fprint(w, `{"jobs":[]}`)
					return
				}
				fmt.Fprintf(w, `{"jobs":[{"id":21,"status":%q,"labels":%s,"runner_id":%d,"runner_name":%q}]}`,
					tc.jobStatus, mustJSON(t, tc.labels), tc.runnerID, tc.runner)
			}))
			defer srv.Close()
			c := NewClient(srv.URL, "TEST_FALLBACK_REVALIDATE_TOKEN", "", nil, srv.Client())
			got, err := c.QueuedJobStillEligible(context.Background(),
				Job{ID: 21, RunID: 9, Repository: Repository{Owner: "me", Name: "app"}}, []string{"self-hosted", "linux"})
			if err != nil || got != tc.want {
				t.Fatalf("eligible=%t err=%v want %t", got, err, tc.want)
			}
		})
	}
}

func mustJSON(t *testing.T, value any) string {
	t.Helper()
	data, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

// identical to the primary scan: explicit in_progress/completed jobs from a
// fallback run are recorded after the fallback became active.
func TestQueuedJobsFallbackReportsClaimEvidence(t *testing.T) {
	t.Setenv("TEST_FALLBACK_EVIDENCE_TOKEN", "fallback-evidence-token")
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/repos/me/app/actions/runs":
			if r.URL.Query().Get("status") == "" {
				fmt.Fprint(w, `{"workflow_runs":[{"id":42,"status":"queued","created_at":"2026-11-30T10:00:00Z"}]}`)
			} else {
				fmt.Fprint(w, `{"workflow_runs":[]}`)
			}
		case "/repos/me/app/actions/runs/42/jobs":
			fmt.Fprint(w, `{"jobs":[
				{"id":1,"status":"in_progress","labels":["self-hosted","linux"]},
				{"id":2,"status":"completed","labels":["self-hosted","linux"]},
				{"id":3,"status":"queued","labels":["self-hosted","linux"]}]}`)
		default:
			t.Errorf("unexpected path: %s", r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()
	c := NewClient(srv.URL, "TEST_FALLBACK_EVIDENCE_TOKEN", "", nil, srv.Client())
	jobs, evidence, err := c.QueuedJobsWithSnapshot(context.Background(),
		[]Repository{{Owner: "me", Name: "app"}}, []string{"linux"})
	if err != nil || len(jobs) != 1 || jobs[0].ID != 3 {
		t.Fatalf("jobs=%v err=%v", jobs, err)
	}
	if len(evidence) != 2 {
		t.Fatalf("evidence=%+v, want normal plus fallback entries", evidence)
	}
	fallback := evidence[1]
	if fallback.ScanStart.IsZero() || fallback.FallbackFound != 1 ||
		len(fallback.NonQueuedJobsByRun[42]) != 2 ||
		!fallback.NonQueuedJobsByRun[42][1] || !fallback.NonQueuedJobsByRun[42][2] {
		t.Fatalf("fallback evidence=%+v", fallback)
	}
}
