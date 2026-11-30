//! Read-only GitHub Actions job discovery for F2.
//!
//! The center polls the repositories from the node status snapshots, keeps
//! conditional-response state for every endpoint it has already read and
//! returns only queued/in-progress jobs that carry the `self-hosted` label.
//!
//! GitHub is the only origin this module talks to (a debug build may point it
//! at a local mock). Redirects are never followed and pagination links are only
//! accepted when they stay on the configured origin and inside that
//! repository's Actions API. The token only travels in the `Authorization`
//! header; it is never logged, embedded in a URL or returned in an error.
//!
//! Rate-limit policy:
//! - normal: 60 seconds between complete scans;
//! - below 1000 remaining: one scan every 5 minutes;
//! - below 300 remaining: stop issuing requests until the reset and return an
//!   error for the interrupted scan (a partial scan is never presented as a
//!   complete one);
//! - HTTP 403/429 or any other transport/parse error: back off for a bounded
//!   interval instead of retrying immediately.
//!
//! The cache stores parsed, filtered pages rather than raw response bodies. It
//! is bounded by entry count, byte estimate and a maximum age so a removed
//! repository or an unreachable run cannot keep cache entries forever.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ureq::http::HeaderMap;

use crate::time::{format_rfc3339, parse_rfc3339};

pub const DEFAULT_API_BASE: &str = "https://api.github.com";
/// Debug builds may point the client at a local mock server. Release builds
/// always use `DEFAULT_API_BASE`, so an environment variable cannot redirect
/// the token.
pub const API_BASE_ENV: &str = "GHA_FLEET_GITHUB_API_BASE";

pub const BASE_INTERVAL_SECONDS: u64 = 60;
pub const LOW_BUDGET_INTERVAL_SECONDS: u64 = 5 * 60;
pub const LOW_BUDGET_REMAINING: u64 = 1000;
pub const CRITICAL_BUDGET_REMAINING: u64 = 300;
pub const ERROR_BACKOFF_SECONDS: u64 = 5 * 60;
pub const MAX_RESET_WAIT_SECONDS: u64 = 60 * 60;
const MIN_PAUSE_SECONDS: u64 = 60;
const HOURLY_REPORT_SECONDS: u64 = 60 * 60;

const REQUEST_TIMEOUT_SECONDS: u64 = 15;
/// GitHub returns at most 100 items per page; keep one page comfortably below
/// a megabyte so a response can never grow the process without bound.
const PAGE_SIZE: usize = 100;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 256;
const CACHE_MAX_AGE_SECONDS: u64 = 6 * 60 * 60;
const MAX_PAGES_PER_REQUEST: usize = 10;
const MAX_REQUESTS_PER_SCAN: usize = 250;
const MAX_REPOS: usize = 100;
const MAX_RUNS_PER_SCAN: usize = 200;
const MAX_JOBS_PER_SCAN: usize = 1000;
const MAX_PAGE_ITEMS: usize = 500;
const MAX_URL_CHARS: usize = 2048;
const MAX_ETAG_CHARS: usize = 256;
const MAX_LINK_HEADERS: usize = 8;
const MAX_LINK_HEADER_BYTES: usize = 8 * 1024;

/// One queued or running job as reported by GitHub. Timestamps are normalized
/// to UTC RFC 3339 strings so the command and any snapshot agree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubJob {
    pub id: u64,
    /// The workflow run that owns this job. It comes from the same run listing
    /// that already drives the jobs request, so it is authoritative. Older
    /// snapshots do not have it; `None` means a numeric `run-<id>` label cannot
    /// be verified.
    #[serde(default)]
    pub run_id: Option<u64>,
    pub repo: String,
    pub workflow: String,
    pub name: String,
    pub status: JobStatus,
    pub labels: Vec<String>,
    pub runner_name: Option<String>,
    pub started_at: Option<String>,
    pub queued_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    InProgress,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::InProgress => "in_progress",
        }
    }
}

/// A snapshot of what GitHub's rate-limit headers last said. Only sanitized
/// numeric metadata is kept; no raw header or body is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateInfo {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_at: Option<String>,
    pub observed_at: Option<String>,
    pub paused_until: Option<String>,
    pub next_poll_at: Option<String>,
}

/// Collects GitHub jobs. The struct deliberately has no `Debug` derive: the
/// manual implementation below redacts the token.
pub struct JobPoller {
    token: String,
    base: String,
    base_error: Option<String>,
    agent: ureq::Agent,
    cache: BTreeMap<String, CacheEntry>,
    cache_bytes: usize,
    generation: u64,
    requests_this_scan: usize,
    rate: RateState,
    last_complete_at: Option<SystemTime>,
    next_poll_at: Option<SystemTime>,
    paused_until: Option<SystemTime>,
    last_hourly_report_at: Option<SystemTime>,
}

impl fmt::Debug for JobPoller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobPoller")
            .field("base", &self.base)
            .field("token", &"[redacted]")
            .field("cache_entries", &self.cache.len())
            .field("rate_remaining", &self.rate.remaining)
            .field("paused_until", &self.paused_until)
            .finish_non_exhaustive()
    }
}

impl JobPoller {
    /// Production constructor. In release builds the base is always
    /// `https://api.github.com`; a debug build may set `API_BASE_ENV` for local
    /// tests.
    pub fn new(token: String) -> Self {
        match base_url() {
            Ok(base) => Self::build(token, base),
            Err(message) => {
                let mut poller = Self::build(token, DEFAULT_API_BASE.to_string());
                poller.base_error = Some(message);
                poller
            }
        }
    }

    /// Test-only constructor that accepts a local mock origin. The same origin
    /// and path checks still apply to every pagination link.
    #[cfg(any(debug_assertions, test))]
    pub fn with_base(token: String, base: &str) -> Result<Self, String> {
        Ok(Self::build(token, validate_base(base)?))
    }

    fn build(token: String, base: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(REQUEST_TIMEOUT_SECONDS)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build()
            .into();
        Self {
            token: token.trim().to_string(),
            base,
            base_error: None,
            agent,
            cache: BTreeMap::new(),
            cache_bytes: 0,
            generation: 0,
            requests_this_scan: 0,
            rate: RateState::default(),
            last_complete_at: None,
            next_poll_at: None,
            paused_until: None,
            last_hourly_report_at: None,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Poll every repository. `Ok(None)` means the poller is not due yet or is
    /// paused; `Ok(Some(jobs))` is a complete successful scan (304 responses
    /// reuse their parsed pages). Any transport, HTTP, decoding or pagination
    /// problem is an error, so a partial result is never presented as fresh.
    pub fn poll(
        &mut self,
        repos: &[String],
        now: SystemTime,
    ) -> Result<Option<Vec<GithubJob>>, String> {
        if let Some(message) = &self.base_error {
            return Err(message.clone());
        }
        if self.token.is_empty() {
            return Err("GitHub token is not configured".into());
        }
        if !self.token_valid() {
            return Err("GitHub token contains invalid characters".into());
        }

        self.prune_expired_cache(now);
        if let Some(paused) = self.paused_until {
            if now < paused {
                return Ok(None);
            }
            self.paused_until = None;
        }
        if let Some(next) = self.next_poll_at {
            if now < next {
                return Ok(None);
            }
        }

        let repos = normalize_repos(repos)?;
        self.generation = self.generation.wrapping_add(1).max(1);
        self.requests_this_scan = 0;
        match self.scan(&repos, now) {
            Ok(jobs) => {
                self.finish_success(now);
                Ok(Some(jobs))
            }
            Err(message) => {
                self.record_failure(now);
                Err(message)
            }
        }
    }

    /// The time of the last complete successful scan, for the command's
    /// "collected at" line.
    pub fn last_complete_at(&self) -> Option<SystemTime> {
        self.last_complete_at
    }

    /// `last_complete_at` already formatted as UTC RFC 3339, for output and
    /// snapshots.
    pub fn last_complete_rfc3339(&self) -> Option<String> {
        self.last_complete_at.and_then(format_system_time)
    }

    pub fn next_poll_at(&self) -> Option<SystemTime> {
        self.next_poll_at
    }

    pub fn paused_until(&self) -> Option<SystemTime> {
        self.paused_until
    }

    pub fn is_paused(&self, now: SystemTime) -> bool {
        self.paused_until
            .map(|paused| now < paused)
            .unwrap_or(false)
    }

    /// Current sanitized rate metadata. The command may print `remaining` every
    /// hour; raw headers never leave this module.
    pub fn rate_info(&self) -> RateInfo {
        RateInfo {
            limit: self.rate.limit,
            remaining: self.rate.remaining,
            reset_at: self.rate.reset_at.and_then(format_system_time),
            observed_at: self.rate.observed_at.and_then(format_system_time),
            paused_until: self.paused_until.and_then(format_system_time),
            next_poll_at: self.next_poll_at.and_then(format_system_time),
        }
    }

    /// Return the rate summary at most once per hour. The caller owns logging;
    /// this module never writes the token or headers to a log.
    pub fn take_hourly_rate_report(&mut self, now: SystemTime) -> Option<RateInfo> {
        self.rate.observed_at?;
        if let Some(last) = self.last_hourly_report_at {
            match now.duration_since(last) {
                Ok(elapsed) if elapsed.as_secs() >= HOURLY_REPORT_SECONDS => {}
                _ => return None,
            }
        }
        self.last_hourly_report_at = Some(now);
        Some(self.rate_info())
    }

    fn token_valid(&self) -> bool {
        self.token.len() <= 1024
            && !self
                .token
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
    }

    fn scan(&mut self, repos: &[String], now: SystemTime) -> Result<Vec<GithubJob>, String> {
        let mut jobs: BTreeMap<(String, u64), GithubJob> = BTreeMap::new();
        let mut runs_seen = 0usize;
        for repo in repos {
            let mut runs: BTreeMap<u64, RunSummary> = BTreeMap::new();
            for status in ["queued", "in_progress"] {
                let url = runs_url(&self.base, repo, status);
                let listed = self.fetch_runs(&url, repo, now)?;
                for run in listed {
                    if !run.is_active() {
                        continue;
                    }
                    if !runs.contains_key(&run.id) {
                        runs_seen += 1;
                        if runs_seen > MAX_RUNS_PER_SCAN {
                            return Err(format!(
                                "GitHub reported more than {MAX_RUNS_PER_SCAN} active runs"
                            ));
                        }
                    }
                    runs.insert(run.id, run);
                }
            }
            for run in runs.values() {
                let url = jobs_url(&self.base, repo, run.id);
                for job in self.fetch_jobs(&url, repo, run.id, run.workflow.as_deref(), now)? {
                    let key = (job.repo.clone(), job.id);
                    if !jobs.contains_key(&key) && jobs.len() >= MAX_JOBS_PER_SCAN {
                        return Err(format!(
                            "GitHub reported more than {MAX_JOBS_PER_SCAN} queued/running jobs"
                        ));
                    }
                    jobs.insert(key, job);
                }
            }
        }
        let mut jobs: Vec<GithubJob> = jobs.into_values().collect();
        jobs.sort_by(|a, b| {
            (a.repo.as_str(), a.workflow.as_str(), a.name.as_str(), a.id).cmp(&(
                b.repo.as_str(),
                b.workflow.as_str(),
                b.name.as_str(),
                b.id,
            ))
        });
        Ok(jobs)
    }

    fn fetch_runs(
        &mut self,
        first_url: &str,
        repo: &str,
        now: SystemTime,
    ) -> Result<Vec<RunSummary>, String> {
        let mut runs = Vec::new();
        let mut url = first_url.to_string();
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_PAGES_PER_REQUEST {
            if !seen.insert(url.clone()) {
                return Err(format!("GitHub pagination for {repo} repeats a page URL"));
            }
            let page = self.fetch_page(&url, PageKind::Runs, repo, 0, None, now)?;
            let PagePayload::Runs(page_runs) = page.payload else {
                return Err("GitHub returned a mismatched cached page".into());
            };
            runs.extend(page_runs);
            if runs.len() > MAX_RUNS_PER_SCAN {
                return Err(format!(
                    "GitHub reported more than {MAX_RUNS_PER_SCAN} active runs"
                ));
            }
            match page.next {
                Some(next) => url = next,
                None => return Ok(runs),
            }
        }
        Err(format!(
            "GitHub pagination for {repo} exceeded {MAX_PAGES_PER_REQUEST} pages"
        ))
    }

    fn fetch_jobs(
        &mut self,
        first_url: &str,
        repo: &str,
        run_id: u64,
        run_workflow: Option<&str>,
        now: SystemTime,
    ) -> Result<Vec<GithubJob>, String> {
        let mut jobs = Vec::new();
        let mut url = first_url.to_string();
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_PAGES_PER_REQUEST {
            if !seen.insert(url.clone()) {
                return Err(format!("GitHub pagination for {repo} repeats a page URL"));
            }
            let page = self.fetch_page(&url, PageKind::Jobs, repo, run_id, run_workflow, now)?;
            let PagePayload::Jobs(page_jobs) = page.payload else {
                return Err("GitHub returned a mismatched cached page".into());
            };
            jobs.extend(page_jobs);
            if jobs.len() > MAX_JOBS_PER_SCAN {
                return Err(format!(
                    "GitHub reported more than {MAX_JOBS_PER_SCAN} queued/running jobs"
                ));
            }
            match page.next {
                Some(next) => url = next,
                None => return Ok(jobs),
            }
        }
        Err(format!(
            "GitHub pagination for {repo} exceeded {MAX_PAGES_PER_REQUEST} pages"
        ))
    }

    /// Fetch one page. Every known URL is sent with its cached `If-None-Match`;
    /// a 304 reuses the cache entry's parsed, already-filtered items.
    fn fetch_page(
        &mut self,
        url: &str,
        kind: PageKind,
        repo: &str,
        run_id: u64,
        run_workflow: Option<&str>,
        now: SystemTime,
    ) -> Result<Page, String> {
        self.requests_this_scan += 1;
        if self.requests_this_scan > MAX_REQUESTS_PER_SCAN {
            return Err(format!(
                "GitHub scan exceeded {MAX_REQUESTS_PER_SCAN} requests"
            ));
        }
        let if_none_match = self.cache.get(url).and_then(|entry| entry.etag.clone());
        let mut request = self
            .agent
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "gha-fleet-jobs/0.1")
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(etag) = if_none_match.as_deref() {
            request = request.header("If-None-Match", etag);
        }
        let response = request
            .call()
            .map_err(|_| format!("GitHub request for {repo} failed"))?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let etag = read_etag(headers);
        let links = read_link_headers(headers);
        let rate_headers = read_rate_headers(headers);
        self.observe_rate(&rate_headers, now);

        if status == 403 || status == 429 {
            return Err(self.rate_limit_pause(now, status, &rate_headers));
        }
        if self
            .rate
            .remaining
            .map(|remaining| remaining < CRITICAL_BUDGET_REMAINING)
            .unwrap_or(false)
        {
            return Err(self.critical_budget_pause(now));
        }

        if status == 304 {
            let generation = self.generation;
            let Some(entry) = self.cache.get_mut(url) else {
                return Err(format!(
                    "GitHub returned 304 for an uncached request in {repo}"
                ));
            };
            if entry.kind != kind {
                return Err("GitHub returned a mismatched cached page".into());
            }
            entry.last_seen = now;
            entry.generation = generation;
            return Ok(Page {
                payload: entry.payload.clone(),
                next: entry.next.clone(),
            });
        }
        if status != 200 {
            return Err(format!("GitHub returned HTTP {status} for {repo}"));
        }

        let mut body = Vec::new();
        response
            .into_body()
            .as_reader()
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| format!("GitHub response for {repo} could not be read"))?;
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(format!(
                "GitHub response for {repo} exceeded {MAX_RESPONSE_BYTES} bytes"
            ));
        }
        let text = std::str::from_utf8(&body)
            .map_err(|_| format!("GitHub response for {repo} is not UTF-8"))?;
        let links = links?;
        let next = next_link(&links, &self.base, repo)?;
        let payload = match kind {
            PageKind::Runs => PagePayload::Runs(decode_runs(text)?),
            PageKind::Jobs => PagePayload::Jobs(decode_jobs(text, repo, run_id, run_workflow)?),
        };
        self.store_page(
            url.to_string(),
            kind,
            etag,
            next.clone(),
            payload.clone(),
            now,
        );
        Ok(Page { payload, next })
    }

    fn store_page(
        &mut self,
        url: String,
        kind: PageKind,
        etag: Option<String>,
        next: Option<String>,
        payload: PagePayload,
        now: SystemTime,
    ) {
        if let Some(old) = self.cache.remove(&url) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes);
        }
        let bytes = url
            .len()
            .saturating_add(etag.as_ref().map_or(0, String::len))
            .saturating_add(next.as_ref().map_or(0, String::len))
            .saturating_add(payload.estimated_bytes())
            .saturating_add(64);
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        let entry = CacheEntry {
            kind,
            etag,
            next,
            payload,
            bytes,
            last_seen: now,
            generation: self.generation,
        };
        self.cache_bytes = self.cache_bytes.saturating_add(entry.bytes);
        self.cache.insert(url, entry);
        self.enforce_cache_limits();
    }

    fn enforce_cache_limits(&mut self) {
        while self.cache.len() > MAX_CACHE_ENTRIES || self.cache_bytes > MAX_CACHE_BYTES {
            let Some(victim) = self
                .cache
                .iter()
                .min_by(|a, b| {
                    (a.1.generation, a.1.last_seen, a.0.as_str()).cmp(&(
                        b.1.generation,
                        b.1.last_seen,
                        b.0.as_str(),
                    ))
                })
                .map(|(url, _)| url.clone())
            else {
                break;
            };
            if let Some(old) = self.cache.remove(&victim) {
                self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes);
            }
        }
    }

    fn prune_unseen_cache(&mut self) {
        let generation = self.generation;
        self.cache.retain(|_, entry| entry.generation == generation);
        self.cache_bytes = self.cache.values().map(|entry| entry.bytes).sum();
    }

    fn prune_expired_cache(&mut self, now: SystemTime) {
        let stale: Vec<String> = self
            .cache
            .iter()
            .filter(|(_, entry)| {
                now.duration_since(entry.last_seen)
                    .map(|elapsed| elapsed.as_secs() > CACHE_MAX_AGE_SECONDS)
                    .unwrap_or(false)
            })
            .map(|(url, _)| url.clone())
            .collect();
        for url in stale {
            if let Some(old) = self.cache.remove(&url) {
                self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes);
            }
        }
    }

    fn finish_success(&mut self, now: SystemTime) {
        self.paused_until = None;
        self.last_complete_at = Some(now);
        self.prune_unseen_cache();
        let interval = if self
            .rate
            .remaining
            .map(|remaining| remaining < LOW_BUDGET_REMAINING)
            .unwrap_or(false)
        {
            LOW_BUDGET_INTERVAL_SECONDS
        } else {
            BASE_INTERVAL_SECONDS
        };
        self.next_poll_at = Some(now + Duration::from_secs(interval));
    }

    fn record_failure(&mut self, now: SystemTime) {
        let backoff = now + Duration::from_secs(ERROR_BACKOFF_SECONDS);
        let next = match self.paused_until {
            Some(paused) if paused > now => paused,
            _ => backoff,
        };
        self.next_poll_at = Some(match self.next_poll_at {
            Some(existing) if existing > next => existing,
            _ => next,
        });
        self.enforce_cache_limits();
    }

    fn observe_rate(&mut self, headers: &RateHeaders, now: SystemTime) {
        let mut observed = false;
        if let Some(limit) = headers.limit {
            self.rate.limit = Some(limit);
            observed = true;
        }
        if let Some(remaining) = headers.remaining {
            self.rate.remaining = Some(remaining);
            observed = true;
        }
        if let Some(reset) = headers
            .reset_epoch
            .and_then(|epoch| bounded_reset(epoch, now))
        {
            self.rate.reset_at = Some(reset);
            observed = true;
        }
        if observed {
            self.rate.observed_at = Some(now);
        }
    }

    fn rate_limit_pause(&mut self, now: SystemTime, status: u16, headers: &RateHeaders) -> String {
        let mut seconds = self
            .rate
            .reset_at
            .and_then(|reset| reset.duration_since(now).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        if let Some(retry_after) = headers.retry_after_seconds {
            seconds = seconds.max(retry_after);
        }
        if seconds == 0 {
            seconds = ERROR_BACKOFF_SECONDS;
        }
        let seconds = seconds.clamp(MIN_PAUSE_SECONDS, MAX_RESET_WAIT_SECONDS);
        self.paused_until = Some(now + Duration::from_secs(seconds));
        format!("GitHub rate limit exceeded (HTTP {status}); paused for {seconds}s")
    }

    fn critical_budget_pause(&mut self, now: SystemTime) -> String {
        let seconds = self
            .rate
            .reset_at
            .and_then(|reset| reset.duration_since(now).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(ERROR_BACKOFF_SECONDS)
            .clamp(MIN_PAUSE_SECONDS, MAX_RESET_WAIT_SECONDS);
        self.paused_until = Some(now + Duration::from_secs(seconds));
        let remaining = self.rate.remaining.unwrap_or(0);
        format!("GitHub rate limit remaining {remaining}; paused for {seconds}s")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageKind {
    Runs,
    Jobs,
}

#[derive(Debug, Clone)]
struct Page {
    payload: PagePayload,
    next: Option<String>,
}

#[derive(Debug, Clone)]
enum PagePayload {
    Runs(Vec<RunSummary>),
    Jobs(Vec<GithubJob>),
}

impl PagePayload {
    fn estimated_bytes(&self) -> usize {
        match self {
            PagePayload::Runs(runs) => runs
                .iter()
                .map(|run| {
                    64 + run.status.len() + run.workflow.as_ref().map_or(0, |name| 24 + name.len())
                })
                .sum(),
            PagePayload::Jobs(jobs) => jobs
                .iter()
                .map(|job| {
                    136 + job.repo.len()
                        + job.workflow.len()
                        + job.name.len()
                        + job
                            .labels
                            .iter()
                            .map(|label| 24 + label.len())
                            .sum::<usize>()
                        + job.runner_name.as_ref().map_or(0, |name| 24 + name.len())
                        + job.started_at.as_ref().map_or(0, |at| 24 + at.len())
                        + job.queued_at.as_ref().map_or(0, |at| 24 + at.len())
                })
                .sum(),
        }
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    kind: PageKind,
    etag: Option<String>,
    next: Option<String>,
    payload: PagePayload,
    bytes: usize,
    last_seen: SystemTime,
    generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunSummary {
    id: u64,
    status: String,
    workflow: Option<String>,
}

impl RunSummary {
    fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "in_progress")
    }
}

#[derive(Debug, Clone, Default)]
struct RateState {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset_at: Option<SystemTime>,
    observed_at: Option<SystemTime>,
}

#[derive(Debug, Clone, Default)]
struct RateHeaders {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset_epoch: Option<u64>,
    retry_after_seconds: Option<u64>,
}

pub fn base_url() -> Result<String, String> {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var(API_BASE_ENV) {
        let value = value.trim();
        if !value.is_empty() {
            return validate_base(value);
        }
    }
    validate_base(DEFAULT_API_BASE)
}

pub fn validate_base(base: &str) -> Result<String, String> {
    let value = base.trim().trim_end_matches('/');
    if !(value.starts_with("https://") || value.starts_with("http://")) {
        return Err(format!(
            "GitHub API base {base:?} must start with http:// or https://"
        ));
    }
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!("GitHub API base {base:?} contains whitespace"));
    }
    let (_, authority, path) =
        split_url(value).ok_or_else(|| format!("GitHub API base {base:?} is invalid"))?;
    if authority.contains('@') {
        return Err(format!(
            "GitHub API base {base:?} must not contain credentials"
        ));
    }
    if !path.is_empty() || authority.contains(['?', '#']) {
        return Err(format!(
            "GitHub API base {base:?} must be only scheme://host[:port]"
        ));
    }
    Ok(value.to_string())
}

/// Validate `owner/name`. The value is used as a URL path segment, so any
/// character that could change the path or query is refused.
fn validate_repo(repo: &str) -> Result<(), String> {
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(format!("repository {repo:?} must be owner/name"));
    };
    if owner.is_empty()
        || name.is_empty()
        || name.contains('/')
        || owner == "."
        || owner == ".."
        || name == "."
        || name == ".."
        || owner.len() > 100
        || name.len() > 100
        || !owner
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(format!("repository {repo:?} is not a safe owner/name"));
    }
    Ok(())
}

fn normalize_repos(repos: &[String]) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    for repo in repos {
        validate_repo(repo)?;
        seen.insert(repo.clone());
    }
    if seen.len() > MAX_REPOS {
        return Err(format!(
            "GitHub job view supports at most {MAX_REPOS} repositories"
        ));
    }
    Ok(seen.into_iter().collect())
}

fn runs_url(base: &str, repo: &str, status: &str) -> String {
    format!("{base}/repos/{repo}/actions/runs?status={status}&per_page={PAGE_SIZE}")
}

/// GitHub's default `filter=latest` returns the jobs of the current run
/// attempt. The returned statuses are authoritative; this module never infers
/// an attempt's state from a previous one.
fn jobs_url(base: &str, repo: &str, run_id: u64) -> String {
    format!("{base}/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page={PAGE_SIZE}")
}

fn split_url(url: &str) -> Option<(&str, &str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    Some((scheme, authority, path))
}

/// Accept a `Link rel=next` target only on the configured origin and inside
/// that repository's Actions API. This is what stops a token from being sent
/// to another host and what keeps the scan read-only.
fn validate_next_url(base: &str, repo: &str, url: &str) -> Result<String, String> {
    let value = url.trim();
    if value.is_empty()
        || value.len() > MAX_URL_CHARS
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\\' || ch == '#')
    {
        return Err("GitHub pagination link is invalid".into());
    }
    let (base_scheme, base_authority, _) =
        split_url(base).ok_or_else(|| "GitHub API base is invalid".to_string())?;
    let (scheme, authority, path) =
        split_url(value).ok_or_else(|| "GitHub pagination link is invalid".to_string())?;
    if authority.contains('@') {
        return Err("GitHub pagination link is invalid".into());
    }
    if !scheme.eq_ignore_ascii_case(base_scheme) || !authority.eq_ignore_ascii_case(base_authority)
    {
        return Err("GitHub pagination link points to another origin".into());
    }
    let path_only = path.split('?').next().unwrap_or(path);
    if path_only.starts_with("/repos/") {
        let prefix = format!("/repos/{repo}/");
        if !path_only.starts_with(&prefix) {
            return Err("GitHub pagination link points to another repository".into());
        }
        if !path_only[prefix.len()..].starts_with("actions/") {
            return Err("GitHub pagination link is not an Actions endpoint".into());
        }
    } else if let Some(rest) = path_only.strip_prefix("/repositories/") {
        let Some((id, tail)) = rest.split_once('/') else {
            return Err("GitHub pagination link is not an Actions endpoint".into());
        };
        if id.is_empty()
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || !tail.starts_with("actions/")
        {
            return Err("GitHub pagination link is not an Actions endpoint".into());
        }
    } else {
        return Err("GitHub pagination link is not an Actions endpoint".into());
    }
    Ok(value.to_string())
}

fn next_link(links: &[String], base: &str, repo: &str) -> Result<Option<String>, String> {
    let mut next = None;
    for header in links {
        for part in header.split(',') {
            let part = part.trim();
            let Some(open) = part.find('<') else {
                continue;
            };
            let Some(close) = part[open + 1..].find('>').map(|offset| open + 1 + offset) else {
                continue;
            };
            let target = &part[open + 1..close];
            let params = &part[close + 1..];
            if !rel_is_next(params) {
                continue;
            }
            if next.is_some() {
                return Err("GitHub returned more than one next page link".into());
            }
            next = Some(validate_next_url(base, repo, target)?);
        }
    }
    Ok(next)
}

fn rel_is_next(params: &str) -> bool {
    for param in params.split(';') {
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("rel") {
            let value = value.trim().trim_matches('"');
            return value
                .split_whitespace()
                .any(|token| token.eq_ignore_ascii_case("next"));
        }
    }
    false
}

fn read_etag(headers: &HeaderMap) -> Option<String> {
    headers
        .get("etag")
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= MAX_ETAG_CHARS
                && value.chars().all(|ch| ch.is_ascii_graphic())
        })
        .map(str::to_string)
}

fn read_link_headers(headers: &HeaderMap) -> Result<Vec<String>, String> {
    let mut links = Vec::new();
    for value in headers.get_all("link").iter() {
        if links.len() >= MAX_LINK_HEADERS {
            return Err("GitHub returned too many Link headers".into());
        }
        if let Ok(text) = value.to_str() {
            if text.len() > MAX_LINK_HEADER_BYTES {
                return Err("GitHub Link header is too large".into());
            }
            if !text.is_empty() {
                links.push(text.to_string());
            }
        }
    }
    Ok(links)
}

fn read_rate_headers(headers: &HeaderMap) -> RateHeaders {
    RateHeaders {
        limit: header_u64(headers, "x-ratelimit-limit"),
        remaining: header_u64(headers, "x-ratelimit-remaining"),
        reset_epoch: header_u64(headers, "x-ratelimit-reset"),
        retry_after_seconds: header_u64(headers, "retry-after"),
    }
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

fn bounded_reset(epoch: u64, now: SystemTime) -> Option<SystemTime> {
    if epoch == 0 {
        return None;
    }
    let now_seconds = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let bounded = epoch.min(now_seconds.saturating_add(MAX_RESET_WAIT_SECONDS));
    UNIX_EPOCH.checked_add(Duration::from_secs(bounded))
}

fn format_system_time(time: SystemTime) -> Option<String> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok().map(format_rfc3339)
}

fn decode_runs(text: &str) -> Result<Vec<RunSummary>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "GitHub runs page is not valid JSON".to_string())?;
    let items = value
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| "GitHub runs page has no workflow_runs array".to_string())?;
    if items.len() > MAX_PAGE_ITEMS {
        return Err("GitHub runs page has too many items".into());
    }
    let mut runs = Vec::with_capacity(items.len());
    for item in items {
        let object = item
            .as_object()
            .ok_or_else(|| "GitHub runs page has an invalid run".to_string())?;
        let id = object
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| "GitHub runs page has a run without an id".to_string())?;
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| "GitHub runs page has a run without a status".to_string())?;
        if !matches!(status, "queued" | "in_progress") {
            continue;
        }
        let workflow = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        runs.push(RunSummary {
            id,
            status: status.to_string(),
            workflow,
        });
    }
    Ok(runs)
}

fn decode_jobs(
    text: &str,
    repo: &str,
    run_id: u64,
    run_workflow: Option<&str>,
) -> Result<Vec<GithubJob>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "GitHub jobs page is not valid JSON".to_string())?;
    let items = value
        .get("jobs")
        .and_then(Value::as_array)
        .ok_or_else(|| "GitHub jobs page has no jobs array".to_string())?;
    if items.len() > MAX_PAGE_ITEMS {
        return Err("GitHub jobs page has too many items".into());
    }
    let mut jobs = Vec::new();
    for item in items {
        let object = item
            .as_object()
            .ok_or_else(|| "GitHub jobs page has an invalid job".to_string())?;
        let id = object
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| "GitHub jobs page has a job without an id".to_string())?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "GitHub jobs page has a job without a name".to_string())?;
        let status = match object.get("status").and_then(Value::as_str) {
            Some("queued") => JobStatus::Queued,
            Some("in_progress") => JobStatus::InProgress,
            // Completed, waiting and unknown statuses are not part of the view.
            _ => continue,
        };
        let labels: Vec<String> = object
            .get("labels")
            .and_then(Value::as_array)
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !labels.iter().any(|label| label == "self-hosted") {
            continue;
        }
        let workflow = object
            .get("workflow_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .or(run_workflow)
            .unwrap_or("")
            .to_string();
        jobs.push(GithubJob {
            id,
            run_id: Some(run_id),
            repo: repo.to_string(),
            workflow,
            name: name.to_string(),
            status,
            labels,
            runner_name: object
                .get("runner_name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
            started_at: normalize_time(object.get("started_at").and_then(Value::as_str)),
            queued_at: normalize_time(object.get("created_at").and_then(Value::as_str)),
        });
    }
    Ok(jobs)
}

fn normalize_time(value: Option<&str>) -> Option<String> {
    let seconds = parse_rfc3339(value?)?;
    Some(format_rfc3339(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{Read as IoRead, Write as IoWrite};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    const T0_SECONDS: u64 = 1_800_000_000;

    fn at(offset: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(T0_SECONDS + offset)
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: String,
    }

    #[derive(Debug, Clone)]
    struct Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Reply {
        fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
            }
        }

        fn json(body: &str) -> Self {
            Self::new(200, body)
        }

        fn header(mut self, name: &str, value: impl Into<String>) -> Self {
            self.headers.push((name.to_string(), value.into()));
            self
        }

        fn rate(mut self, remaining: u64, reset_epoch: u64) -> Self {
            self.headers
                .push(("X-RateLimit-Limit".into(), "5000".into()));
            self.headers
                .push(("X-RateLimit-Remaining".into(), remaining.to_string()));
            self.headers
                .push(("X-RateLimit-Reset".into(), reset_epoch.to_string()));
            self
        }
    }

    struct MockGithub {
        base: String,
        replies: Arc<Mutex<VecDeque<Reply>>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockGithub {
        fn start(replies: Vec<Reply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock github");
            let address = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&requests);
            let queue = Arc::clone(&replies);
            let stopped = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            if let Some(request) = read_request(&mut stream) {
                                seen.lock().unwrap().push(request);
                            }
                            let reply = queue
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or_else(|| Reply::new(500, "unexpected request"));
                            let body = if reply.status == 304 {
                                ""
                            } else {
                                reply.body.as_str()
                            };
                            let mut response = format!(
                                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n",
                                reply.status,
                                reason(reply.status),
                                body.len()
                            );
                            for (name, value) in &reply.headers {
                                response.push_str(name);
                                response.push_str(": ");
                                response.push_str(value);
                                response.push_str("\r\n");
                            }
                            response.push_str("\r\n");
                            response.push_str(body);
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base: format!("http://{address}"),
                replies,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn push(&self, replies: Vec<Reply>) {
            self.replies.lock().unwrap().extend(replies);
        }
    }

    impl Drop for MockGithub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn reason(status: u16) -> &'static str {
        match status {
            200 => "OK",
            302 => "Found",
            304 => "Not Modified",
            403 => "Forbidden",
            429 => "Too Many Requests",
            404 => "Not Found",
            _ => "Internal Server Error",
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
                break position + 4;
            }
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = headers.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        Some(RecordedRequest {
            method: parts.next()?.to_string(),
            path: parts.next()?.to_string(),
            headers,
        })
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn request_header(request: &RecordedRequest, name: &str) -> Option<String> {
        request.headers.lines().find_map(|line| {
            let (header_name, value) = line.split_once(':')?;
            header_name
                .trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    fn run_json(id: u64, status: &str, workflow: &str) -> Value {
        serde_json::json!({"id": id, "status": status, "name": workflow})
    }

    fn runs_body(runs: &[Value]) -> String {
        serde_json::json!({"total_count": runs.len(), "workflow_runs": runs}).to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn job_json(
        id: u64,
        name: &str,
        status: &str,
        labels: &[&str],
        runner: Option<&str>,
        started: Option<&str>,
        created: Option<&str>,
        workflow: Option<&str>,
    ) -> Value {
        serde_json::json!({
            "id": id,
            "name": name,
            "status": status,
            "labels": labels,
            "runner_name": runner,
            "started_at": started,
            "created_at": created,
            "workflow_name": workflow,
        })
    }

    fn jobs_body(jobs: &[Value]) -> String {
        serde_json::json!({"total_count": jobs.len(), "jobs": jobs}).to_string()
    }

    #[test]
    fn etag_304_reuses_parsed_results_and_marks_conditional_requests() {
        let first_jobs = jobs_body(&[job_json(
            9001,
            "build",
            "queued",
            &["self-hosted", "linux"],
            None,
            None,
            Some("2026-11-30T10:00:00Z"),
            Some("CI"),
        )]);
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[run_json(501, "queued", "CI")]))
                .header("ETag", "\"runs-q\"")
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[]))
                .header("ETag", "\"runs-i\"")
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&first_jobs)
                .header("ETag", "\"jobs\"")
                .rate(4999, T0_SECONDS + 3600),
        ]);
        let mut poller = JobPoller::with_base("token-123".into(), &server.base).unwrap();
        let first = poller.poll(&["acme/app".into()], at(0)).unwrap().unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, 9001);
        assert_eq!(first[0].status, JobStatus::Queued);
        assert_eq!(poller.last_complete_at(), Some(at(0)));
        assert_eq!(
            poller.last_complete_rfc3339(),
            Some(format_rfc3339(T0_SECONDS as i64))
        );
        assert_eq!(poller.next_poll_at(), Some(at(60)));

        let initial_requests = server.requests();
        assert_eq!(initial_requests.len(), 3);
        for request in &initial_requests {
            assert_eq!(request.method, "GET");
            assert_eq!(
                request_header(request, "Authorization").as_deref(),
                Some("Bearer token-123")
            );
            assert!(request_header(request, "If-None-Match").is_none());
        }

        server.push(vec![
            Reply::new(304, "")
                .header("ETag", "\"runs-q\"")
                .rate(4800, T0_SECONDS + 3600),
            Reply::new(304, "")
                .header("ETag", "\"runs-i\"")
                .rate(4800, T0_SECONDS + 3600),
            Reply::new(304, "")
                .header("ETag", "\"jobs\"")
                .rate(4800, T0_SECONDS + 3600),
        ]);
        let second = poller.poll(&["acme/app".into()], at(61)).unwrap().unwrap();
        assert_eq!(second, first);
        let all_requests = server.requests();
        assert_eq!(all_requests.len(), 6);
        let etags: Vec<_> = all_requests[3..]
            .iter()
            .map(|request| request_header(request, "If-None-Match").unwrap())
            .collect();
        assert_eq!(etags, vec!["\"runs-q\"", "\"runs-i\"", "\"jobs\""]);
        assert_eq!(poller.next_poll_at(), Some(at(121)));
        assert_eq!(poller.rate_info().remaining, Some(4800));
    }

    #[test]
    fn low_budget_schedules_five_minutes_without_extra_requests() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[])).rate(500, T0_SECONDS + 1800),
            Reply::json(&runs_body(&[])).rate(500, T0_SECONDS + 1800),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        assert!(poller
            .poll(&["acme/app".into()], at(0))
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(poller.next_poll_at(), Some(at(300)));
        assert!(poller.poll(&["acme/app".into()], at(61)).unwrap().is_none());
        assert_eq!(server.requests().len(), 2);
        assert_eq!(poller.rate_info().remaining, Some(500));
    }

    #[test]
    fn critical_budget_mid_scan_pauses_until_reset_then_recovers() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[])).rate(4000, T0_SECONDS + 1200),
            Reply::json(&runs_body(&[])).rate(200, T0_SECONDS + 120),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("remaining 200"), "{error}");
        assert_eq!(poller.paused_until(), Some(at(120)));
        assert_eq!(server.requests().len(), 2);

        assert!(poller.poll(&["acme/app".into()], at(60)).unwrap().is_none());
        assert_eq!(server.requests().len(), 2);

        server.push(vec![
            Reply::json(&runs_body(&[])).rate(4000, T0_SECONDS + 1200),
            Reply::json(&runs_body(&[])).rate(4000, T0_SECONDS + 1200),
        ]);
        assert!(poller
            .poll(&["acme/app".into()], at(121))
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(server.requests().len(), 4);
        assert_eq!(poller.paused_until(), None);
        assert_eq!(poller.next_poll_at(), Some(at(181)));
    }

    #[test]
    fn forbidden_and_throttled_responses_use_bounded_reset_without_hammering() {
        let token = "secret-token-value";
        let server = MockGithub::start(vec![Reply::new(403, "forbidden")
            .header("Retry-After", "120")
            .header("X-RateLimit-Remaining", "0")]);
        let mut poller = JobPoller::with_base(token.into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(!error.contains(token), "{error}");
        assert_eq!(poller.paused_until(), Some(at(120)));
        assert_eq!(server.requests().len(), 1);
        assert!(poller
            .poll(&["acme/app".into()], at(119))
            .unwrap()
            .is_none());
        assert_eq!(server.requests().len(), 1);

        server.push(vec![Reply::new(429, "throttled")
            .header("Retry-After", "999999")
            .header("X-RateLimit-Remaining", "0")]);
        let error = poller.poll(&["acme/app".into()], at(120)).unwrap_err();
        assert!(error.contains("HTTP 429"), "{error}");
        assert_eq!(poller.paused_until(), Some(at(120 + 3600)));
        assert_eq!(server.requests().len(), 2);

        server.push(vec![
            Reply::json(&runs_body(&[])).rate(4000, T0_SECONDS + 5000),
            Reply::json(&runs_body(&[])).rate(4000, T0_SECONDS + 5000),
        ]);
        assert!(poller
            .poll(&["acme/app".into()], at(120 + 3600))
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(server.requests().len(), 4);
    }

    #[test]
    fn malformed_and_missing_rate_headers_are_ignored() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[]))
                .header("X-RateLimit-Remaining", "many")
                .header("X-RateLimit-Reset", "soon"),
            Reply::json(&runs_body(&[])),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        assert!(poller
            .poll(&["acme/app".into()], at(0))
            .unwrap()
            .unwrap()
            .is_empty());
        let rate = poller.rate_info();
        assert_eq!(rate.remaining, None);
        assert_eq!(rate.reset_at, None);
        assert_eq!(rate.observed_at, None);
        assert_eq!(poller.next_poll_at(), Some(at(60)));
    }

    #[test]
    fn a_304_without_a_cached_page_is_an_error_and_backs_off() {
        let server = MockGithub::start(vec![Reply::new(304, "")]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("304"), "{error}");
        assert_eq!(server.requests().len(), 1);
        assert_eq!(poller.next_poll_at(), Some(at(300)));
        assert!(poller.poll(&["acme/app".into()], at(61)).unwrap().is_none());
    }

    #[test]
    fn pagination_follows_the_link_inside_the_repository_and_dedupes_jobs() {
        let server = MockGithub::start(Vec::new());
        let next = format!(
            "{}/repos/acme/app/actions/runs?status=queued&per_page=100&page=2",
            server.base
        );
        let link = format!("<{next}>; rel=\"next\", <{}>; rel=\"last\"", server.base);
        server.push(vec![
            Reply::json(&runs_body(&[run_json(501, "queued", "CI")]))
                .header("ETag", "rq1")
                .header("Link", &link)
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[
                run_json(501, "queued", "CI"),
                run_json(502, "queued", "Deploy"),
            ]))
            .header("ETag", "rq2")
            .rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[]))
                .header("ETag", "ri")
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&jobs_body(&[job_json(
                9001,
                "build",
                "queued",
                &["self-hosted"],
                None,
                None,
                Some("2026-11-30T10:00:00Z"),
                None,
            )]))
            .header("ETag", "j1")
            .rate(4999, T0_SECONDS + 3600),
            Reply::json(&jobs_body(&[
                job_json(
                    9001,
                    "build",
                    "in_progress",
                    &["self-hosted"],
                    Some("tokyo-s1-1"),
                    Some("2026-11-30T10:02:00Z"),
                    Some("2026-11-30T10:00:00Z"),
                    Some("Deploy"),
                ),
                job_json(
                    9002,
                    "test",
                    "queued",
                    &["self-hosted"],
                    None,
                    None,
                    Some("2026-11-30T10:01:00Z"),
                    Some("CI"),
                ),
            ]))
            .header("ETag", "j2")
            .rate(4999, T0_SECONDS + 3600),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        let jobs = poller.poll(&["acme/app".into()], at(0)).unwrap().unwrap();
        assert_eq!(jobs.len(), 2);
        let build = jobs.iter().find(|job| job.id == 9001).unwrap();
        let test = jobs.iter().find(|job| job.id == 9002).unwrap();
        assert_eq!(build.status, JobStatus::InProgress);
        assert_eq!(build.workflow, "Deploy");
        assert_eq!(build.run_id, Some(502));
        assert_eq!(test.workflow, "CI");
        assert_eq!(test.run_id, Some(502));
        let requests = server.requests();
        assert_eq!(requests.len(), 5);
        assert!(requests[1].path.contains("page=2"), "{}", requests[1].path);
        assert!(requests[3].path.contains("/runs/501/jobs"));
        assert!(requests[4].path.contains("/runs/502/jobs"));
    }

    #[test]
    fn repeated_pagination_url_is_refused() {
        let server = MockGithub::start(Vec::new());
        let current = format!(
            "{}/repos/acme/app/actions/runs?status=queued&per_page=100",
            server.base
        );
        server.push(vec![
            Reply::json(&runs_body(&[])).header("Link", format!("<{current}>; rel=\"next\""))
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("repeats"), "{error}");
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn a_304_reuses_the_cached_next_link() {
        let server = MockGithub::start(Vec::new());
        let next = format!(
            "{}/repos/acme/app/actions/runs?status=queued&per_page=100&page=2",
            server.base
        );
        server.push(vec![
            Reply::json(&runs_body(&[]))
                .header("ETag", "rq1")
                .header("Link", format!("<{next}>; rel=\"next\""))
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[]))
                .header("ETag", "rq2")
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[]))
                .header("ETag", "ri")
                .rate(4999, T0_SECONDS + 3600),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        poller.poll(&["acme/app".into()], at(0)).unwrap().unwrap();
        assert_eq!(server.requests().len(), 3);

        server.push(vec![
            Reply::new(304, "").rate(4800, T0_SECONDS + 3600),
            Reply::new(304, "").rate(4800, T0_SECONDS + 3600),
            Reply::new(304, "").rate(4800, T0_SECONDS + 3600),
        ]);
        poller.poll(&["acme/app".into()], at(61)).unwrap().unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 6);
        assert!(requests[4].path.contains("page=2"), "{}", requests[4].path);
    }

    #[test]
    fn cross_origin_or_cross_repository_pagination_is_refused() {
        let server = MockGithub::start(Vec::new());
        let foreign = "http://127.0.0.1:9/repos/acme/app/actions/runs?page=2".to_string();
        server.push(vec![Reply::json(&runs_body(&[run_json(
            501, "queued", "CI",
        )]))
        .header("Link", format!("<{foreign}>; rel=\"next\""))]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("origin"), "{error}");
        assert!(!error.contains("token"), "{error}");
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn next_link_validation_stays_on_the_configured_origin_and_actions_path() {
        let base = "https://api.github.com";
        assert!(validate_next_url(
            base,
            "acme/app",
            "https://api.github.com/repos/acme/app/actions/runs?page=2"
        )
        .is_ok());
        assert!(validate_next_url(
            base,
            "acme/app",
            "https://api.github.com/repositories/123/actions/runs?page=2"
        )
        .is_ok());
        for bad in [
            "https://evil.example/repos/acme/app/actions/runs?page=2",
            "https://api.github.com/repos/acme/other/actions/runs?page=2",
            "https://api.github.com/repos/acme/app/issues?page=2",
            "https://user@api.github.com/repos/acme/app/actions/runs?page=2",
            "https://api.github.com/repositories/abc/actions/runs?page=2",
            "https://api.github.com/repos/acme/app/actions/runs#fragment",
        ] {
            assert!(
                validate_next_url(base, "acme/app", bad).is_err(),
                "{bad} was accepted"
            );
        }
    }

    #[test]
    fn jobs_are_filtered_to_self_hosted_active_and_timestamps_are_normalized() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[run_json(501, "queued", "CI")])).rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[run_json(502, "in_progress", "Deploy")]))
                .rate(4999, T0_SECONDS + 3600),
            Reply::json(&jobs_body(&[
                job_json(
                    1,
                    "build",
                    "queued",
                    &["self-hosted", "linux"],
                    None,
                    None,
                    Some("2026-11-30T10:00:00+00:00"),
                    Some("CI"),
                ),
                job_json(
                    2,
                    "run",
                    "in_progress",
                    &["self-hosted"],
                    Some("tokyo-s1-1"),
                    Some("2026-11-30T10:01:00.123Z"),
                    Some("2026-11-30T10:00:30Z"),
                    Some("CI"),
                ),
                job_json(
                    3,
                    "other",
                    "queued",
                    &["ubuntu-latest"],
                    None,
                    None,
                    Some("2026-11-30T10:00:00Z"),
                    Some("CI"),
                ),
                job_json(
                    4,
                    "done",
                    "completed",
                    &["self-hosted"],
                    None,
                    Some("2026-11-30T10:00:00Z"),
                    Some("2026-11-30T09:00:00Z"),
                    Some("CI"),
                ),
                job_json(
                    5,
                    "fallback",
                    "queued",
                    &["self-hosted"],
                    None,
                    None,
                    Some("not a timestamp"),
                    None,
                ),
            ]))
            .rate(4999, T0_SECONDS + 3600),
            Reply::json(&jobs_body(&[job_json(
                6,
                "deploy",
                "queued",
                &["self-hosted", "linux"],
                None,
                None,
                Some("2026-11-30T11:00:00Z"),
                Some("Deploy"),
            )]))
            .rate(4999, T0_SECONDS + 3600),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        let jobs = poller.poll(&["acme/app".into()], at(0)).unwrap().unwrap();
        assert_eq!(jobs.len(), 4);
        assert!(jobs.iter().all(|job| job.repo == "acme/app"));
        let build = jobs.iter().find(|job| job.id == 1).unwrap();
        assert_eq!(build.workflow, "CI");
        assert_eq!(build.run_id, Some(501));
        assert_eq!(build.queued_at.as_deref(), Some("2026-11-30T10:00:00Z"));
        assert_eq!(build.status, JobStatus::Queued);
        let run = jobs.iter().find(|job| job.id == 2).unwrap();
        assert_eq!(run.status, JobStatus::InProgress);
        assert_eq!(run.started_at.as_deref(), Some("2026-11-30T10:01:00Z"));
        assert_eq!(run.queued_at.as_deref(), Some("2026-11-30T10:00:30Z"));
        assert_eq!(run.runner_name.as_deref(), Some("tokyo-s1-1"));
        assert_eq!(run.run_id, Some(501));
        let fallback = jobs.iter().find(|job| job.id == 5).unwrap();
        assert_eq!(fallback.workflow, "CI");
        assert_eq!(fallback.queued_at, None);
        assert_eq!(fallback.run_id, Some(501));
        let deploy = jobs.iter().find(|job| job.id == 6).unwrap();
        assert_eq!(deploy.workflow, "Deploy");
        assert_eq!(deploy.run_id, Some(502));
        assert!(jobs.iter().all(|job| job.id != 3 && job.id != 4));

        let encoded = serde_json::to_string(&jobs).unwrap();
        assert!(encoded.contains("\"in_progress\""), "{encoded}");
        let decoded: Vec<GithubJob> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, jobs);
    }

    #[test]
    fn older_snapshots_without_a_run_id_decode_as_unknown() {
        let old: GithubJob = serde_json::from_value(serde_json::json!({
            "id": 7,
            "repo": "acme/app",
            "workflow": "CI",
            "name": "build",
            "status": "queued",
            "labels": ["self-hosted", "run-42"],
            "runner_name": null,
            "started_at": null,
            "queued_at": "2026-11-30T10:00:00Z"
        }))
        .unwrap();
        assert_eq!(old.run_id, None);
        let run_id: GithubJob = serde_json::from_value(serde_json::json!({
            "id": 8,
            "run_id": 42,
            "repo": "acme/app",
            "workflow": "CI",
            "name": "build",
            "status": "queued",
            "labels": ["self-hosted", "run-42"]
        }))
        .unwrap();
        assert_eq!(run_id.run_id, Some(42));
    }

    #[test]
    fn unsafe_repositories_and_missing_tokens_are_rejected_before_network() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
        ]);
        for repo in [
            "",
            "acme",
            "acme/app/extra",
            "../app",
            "acme/..",
            "acme/app?x=1",
            "acme/app#fragment",
            "acme/app with-space",
        ] {
            let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
            assert!(
                poller.poll(&[repo.to_string()], at(0)).is_err(),
                "{repo:?} was accepted"
            );
        }
        assert!(server.requests().is_empty());

        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        assert!(poller
            .poll(&["acme/app".into(), "acme/app".into()], at(0))
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(server.requests().len(), 2);

        let mut empty = JobPoller::with_base(String::new(), &server.base).unwrap();
        let error = empty.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("not configured"), "{error}");
        assert_eq!(server.requests().len(), 2);

        for base in [
            "ftp://api.github.com",
            "https://api.github.com/evil",
            "https://user@api.github.com",
            "https://api github.com",
        ] {
            assert!(
                JobPoller::with_base("token".into(), base).is_err(),
                "{base}"
            );
        }
    }

    #[test]
    fn redirects_are_not_followed_and_errors_never_contain_the_token() {
        let token = "secret-token-value";
        let server = MockGithub::start(vec![
            Reply::new(302, token).header("Location", "http://127.0.0.1:9/elsewhere")
        ]);
        let mut poller = JobPoller::with_base(token.into(), &server.base).unwrap();
        let debug = format!("{poller:?}");
        assert!(!debug.contains(token), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("HTTP 302"), "{error}");
        assert!(!error.contains(token), "{error}");
        assert_eq!(server.requests().len(), 1);

        let server = MockGithub::start(vec![Reply::new(500, format!("token {token} body"))]);
        let mut poller = JobPoller::with_base(token.into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(!error.contains(token), "{error}");
        assert!(!error.contains("body"), "{error}");
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn hourly_rate_report_is_returned_once_per_hour() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        poller.poll(&["acme/app".into()], at(0)).unwrap().unwrap();
        let report = poller.take_hourly_rate_report(at(0)).unwrap();
        assert_eq!(report.remaining, Some(4999));
        assert!(report.reset_at.is_some());
        assert!(report.observed_at.is_some());
        assert!(poller.take_hourly_rate_report(at(1800)).is_none());
        assert!(poller.take_hourly_rate_report(at(3600)).is_some());
    }

    #[test]
    fn a_complete_scan_prunes_cache_entries_for_removed_repositories() {
        let server = MockGithub::start(vec![
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
            Reply::json(&runs_body(&[])).rate(4999, T0_SECONDS + 3600),
        ]);
        let mut poller = JobPoller::with_base("token".into(), &server.base).unwrap();
        poller
            .poll(&["acme/a".into(), "acme/b".into()], at(0))
            .unwrap()
            .unwrap();
        assert_eq!(poller.cache.len(), 4);
        server.push(vec![
            Reply::new(304, "").rate(4999, T0_SECONDS + 3600),
            Reply::new(304, "").rate(4999, T0_SECONDS + 3600),
        ]);
        poller.poll(&["acme/a".into()], at(61)).unwrap().unwrap();
        assert_eq!(poller.cache.len(), 2);
        assert!(poller
            .cache
            .keys()
            .all(|url| url.contains("/repos/acme/a/")));
        assert_eq!(server.requests().len(), 6);
    }

    #[test]
    fn malformed_json_is_an_error_without_leaking_the_body() {
        let token = "secret-token-value";
        let server = MockGithub::start(vec![Reply::json(&format!("{{\"token\":\"{token}\""))]);
        let mut poller = JobPoller::with_base(token.into(), &server.base).unwrap();
        let error = poller.poll(&["acme/app".into()], at(0)).unwrap_err();
        assert!(error.contains("JSON"), "{error}");
        assert!(!error.contains(token), "{error}");
        assert_eq!(server.requests().len(), 1);
    }
}
