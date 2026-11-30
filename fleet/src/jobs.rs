//! F2 job view: a small worker inside `serve` and the cached `jobs` command.
//!
//! The worker is deliberately separate from F1. F1 keeps collecting the slow
//! node snapshots every few minutes; this worker wakes once a minute, reads
//! those snapshots, probes the Instabox machine state without waking anything,
//! and asks [`crate::jobs_github::JobPoller`] for queued/in-progress jobs.
//!
//! A failed or skipped GitHub poll never replaces the previous jobs and never
//! stamps a new success time. A node that does not publish the F2 status fields
//! is reported as needing an upgrade; the center never parses profile YAML as a
//! fallback.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api;
use crate::config::{FleetConfig, HostConfig};
use crate::jobs_github::{GithubJob, JobPoller, JobStatus};
use crate::state;
use crate::time::{format_age, format_rfc3339, now_seconds, parse_rfc3339};

/// F2 cadence. F1 keeps its own, slower `--interval-seconds` cadence.
pub const INTERVAL_SECONDS: u64 = 60;
pub const SNAPSHOT_VERSION: u32 = 1;
const SNAPSHOT_FILE: &str = "jobs.json";
const GITHUB_STALE_SECONDS: i64 = 3 * 60;
/// The F2 worker probes the machine every minute. An older machine observation
/// cannot justify a free slot, though it can still describe last-known
/// asleep/cooling capability.
const MACHINE_STALE_SECONDS: i64 = 3 * INTERVAL_SECONDS as i64;

const MAX_PROFILES_PER_HOST: usize = 256;
const MAX_HOLDERS_PER_HOST: usize = 256;
const MAX_LABELS_PER_PROFILE: usize = 64;
const MAX_ISSUES_PER_HOST: usize = 8;
const MAX_TEXT_CHARS: usize = 160;
const MAX_REPO_CHARS: usize = 200;
const MAX_RUNNER_CHARS: usize = 256;
const MAX_JOB_LABELS: usize = 32;
const MAX_JOBS_IN_SNAPSHOT: usize = 1000;
const MAX_MACHINE_BODY_BYTES: u64 = 64 * 1024;
const MAX_LOGGED_ERRORS: usize = 32;
const WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobsSnapshot {
    pub version: u32,
    pub observed_at: String,
    pub github: GithubView,
    pub hosts: Vec<HostView>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubView {
    pub token_configured: bool,
    /// Last complete successful scan. A failed or skipped poll never changes
    /// this field.
    pub jobs: Vec<GithubJob>,
    pub last_success_at: Option<String>,
    pub last_error: Option<String>,
    pub error_at: Option<String>,
    pub rate_remaining: Option<u64>,
    pub rate_limit: Option<u64>,
    pub rate_reset_at: Option<String>,
    pub paused_until: Option<String>,
    pub next_poll_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineKind {
    Running,
    Asleep,
    Cooling,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MachineView {
    pub kind: MachineKind,
    pub state: String,
    pub cooldown_until: Option<String>,
    pub cooldown_reason: Option<String>,
    pub observed_at: String,
    pub error: Option<String>,
}

impl Default for MachineView {
    fn default() -> Self {
        Self {
            kind: MachineKind::Unknown,
            state: "unknown".into(),
            cooldown_until: None,
            cooldown_reason: None,
            observed_at: String::new(),
            error: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostStatusView {
    pub observed_at: Option<String>,
    pub stale: bool,
    pub error: Option<String>,
    pub upgrade_required: bool,
    pub issues: Vec<String>,
    pub max_jobs: Option<u64>,
    pub occupied: Option<u64>,
    pub free: Option<u64>,
    pub capacity_error: Option<String>,
    pub slot_error: Option<String>,
    pub holders: Vec<HolderView>,
    pub profiles: Vec<ProfileView>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HolderView {
    pub profile: String,
    pub runner: String,
    pub state: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileView {
    pub name: String,
    pub repo: Option<String>,
    pub runner_name_prefix: String,
    pub labels: Vec<String>,
    pub managed_by: String,
    pub service_active: String,
    pub service_enabled: bool,
    pub admission_mode: Option<u8>,
    pub delay_seconds: Option<u64>,
    pub loop_state: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostView {
    pub name: String,
    pub machine: MachineView,
    pub status: HostStatusView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    Eligible {
        profile: String,
        free: u64,
        max: u64,
    },
    Full {
        max: u64,
    },
    AsleepCapable,
    CoolingCapable {
        until: Option<String>,
    },
    Paused,
    Delayed {
        age: Option<i64>,
        delay: u64,
    },
    Stale,
    RunIdUnavailable,
    Upgrade,
    Unknown(String),
    NoProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerMatch {
    Host { host: String, profile: String },
    Unmapped,
    Ambiguous,
}

pub fn snapshot_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SNAPSHOT_FILE)
}

pub fn load_snapshot(state_dir: &Path) -> Result<Option<JobsSnapshot>, String> {
    let path = snapshot_path(state_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let snapshot: JobsSnapshot =
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if snapshot.version != SNAPSHOT_VERSION {
        return Err(format!(
            "unsupported jobs snapshot version {} in {}",
            snapshot.version,
            path.display()
        ));
    }
    Ok(Some(snapshot))
}

pub fn write_snapshot(state_dir: &Path, snapshot: &JobsSnapshot) -> Result<(), String> {
    state::write_json_atomic(state_dir, SNAPSHOT_FILE, snapshot)
}

/// Start the detached F2 worker. The existing serve process has no signal
/// framework; the worker therefore lives for the process lifetime and is
/// terminated by the same process exit that ends F1. Its tick is scheduled
/// start-to-start, and a tick that overruns is skipped rather than replayed.
pub fn spawn_worker(config: FleetConfig, api_base: String) {
    let program = env!("CARGO_PKG_NAME");
    let builder = std::thread::Builder::new()
        .name("fleet-jobs".into())
        .stack_size(WORKER_STACK_BYTES);
    if let Err(error) = builder.spawn(move || run_worker(config, api_base)) {
        eprintln!("{program} serve: jobs worker could not start: {error}");
    }
}

fn run_worker(config: FleetConfig, api_base: String) {
    let program = env!("CARGO_PKG_NAME");
    let state_dir = config.state_dir.clone();
    let previous = match load_snapshot(&state_dir) {
        Ok(snapshot) => snapshot,
        Err(message) => {
            eprintln!("{program} serve: jobs: {message}; starting without previous job data");
            None
        }
    };
    let mut github = GithubWorker::new(
        previous
            .as_ref()
            .map(|s| s.github.clone())
            .unwrap_or_default(),
    );
    if github.view.token_configured {
        eprintln!(
            "{program} serve: jobs: GitHub token configured; polling every {INTERVAL_SECONDS}s"
        );
    } else {
        eprintln!(
            "{program} serve: jobs: GitHub token is not configured; queued/running jobs are unavailable"
        );
    }
    let stale_after = crate::serve::stale_after_seconds(state::load_serve_interval(&state_dir));
    let mut log = WorkerLog::default();
    let interval = Duration::from_secs(INTERVAL_SECONDS);
    let mut next_start = Instant::now();
    loop {
        let now_i = now_seconds();
        let now = SystemTime::now();
        let hosts = collect_hosts(&config, &api_base, now_i, stale_after);
        let repos = repositories(&hosts);
        let changed = github.update(&repos, now, now_i, &mut log);
        let snapshot = JobsSnapshot {
            version: SNAPSHOT_VERSION,
            observed_at: format_rfc3339(now_i),
            github: github.view.clone(),
            hosts,
        };
        if let Err(message) = write_snapshot(&state_dir, &snapshot) {
            log.once(format!("jobs: write snapshot: {message}"));
        }
        for host in &snapshot.hosts {
            if host.status.upgrade_required {
                log.once(format!(
                    "jobs: host {}: node status needs the F2 fields; upgrade the node",
                    host.name
                ));
            }
        }
        if changed {
            eprintln!(
                "{program} serve: jobs: collected {} job(s) from {} repo(s)",
                snapshot.github.jobs.len(),
                repos.len()
            );
        }
        // Start-to-start with missed ticks skipped: after an overrun, wait a
        // whole fresh interval instead of replaying the backlog.
        next_start += interval;
        let now = Instant::now();
        if next_start > now {
            std::thread::sleep(next_start - now);
        } else {
            next_start = now + interval;
            std::thread::sleep(interval);
        }
    }
}

struct GithubWorker {
    view: GithubView,
    poller: Option<JobPoller>,
}

impl GithubWorker {
    fn new(previous: GithubView) -> Self {
        let token = std::env::var("GITHUB_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let mut view = previous;
        view.token_configured = token.is_some();
        Self {
            view,
            poller: token.map(JobPoller::new),
        }
    }

    /// True only for a complete successful scan.
    fn update(
        &mut self,
        repos: &[String],
        now: SystemTime,
        now_i: i64,
        log: &mut WorkerLog,
    ) -> bool {
        let Some(poller) = self.poller.as_mut() else {
            return false;
        };
        if repos.is_empty() {
            self.view.last_error =
                Some("no repositories in node status; the node needs the F2 status fields".into());
            self.view.error_at = Some(format_rfc3339(now_i));
            self.update_rate();
            return false;
        }
        let result = poller.poll(repos, now);
        let changed = merge_poll_result(&mut self.view, result, now_i);
        let report = poller.take_hourly_rate_report(now);
        self.update_rate();
        if let Some(report) = report {
            let remaining = report
                .remaining
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".into());
            let reset = report.reset_at.unwrap_or_else(|| "?".into());
            eprintln!(
                "{} serve: jobs: GitHub rate remaining {remaining}, resets {reset}",
                env!("CARGO_PKG_NAME")
            );
        }
        if let Some(error) = self.view.last_error.clone() {
            log.once(format!("jobs: GitHub poll: {error}"));
        }
        changed
    }

    fn update_rate(&mut self) {
        let Some(poller) = self.poller.as_ref() else {
            return;
        };
        let rate = poller.rate_info();
        self.view.rate_remaining = rate.remaining;
        self.view.rate_limit = rate.limit;
        self.view.rate_reset_at = rate.reset_at;
        self.view.paused_until = rate.paused_until;
        self.view.next_poll_at = rate.next_poll_at;
    }
}

/// Merge one poller answer. A failed or skipped poll keeps both the previous
/// jobs and the previous success timestamp; only `Ok(Some(_))` is fresh.
fn merge_poll_result(
    view: &mut GithubView,
    result: Result<Option<Vec<GithubJob>>, String>,
    now_i: i64,
) -> bool {
    match result {
        Ok(Some(jobs)) => {
            view.jobs = compact_jobs(jobs);
            view.last_success_at = Some(format_rfc3339(now_i));
            view.last_error = None;
            view.error_at = None;
            true
        }
        Ok(None) => false,
        Err(message) => {
            view.last_error = Some(clean_text(&message, 240));
            view.error_at = Some(format_rfc3339(now_i));
            false
        }
    }
}

/// Keep the local snapshot small even when GitHub returns long metadata. The
/// poller already caps count and page bytes; these text caps protect the JSON
/// written every minute and the terminal output.
fn compact_jobs(mut jobs: Vec<GithubJob>) -> Vec<GithubJob> {
    if jobs.len() > MAX_JOBS_IN_SNAPSHOT {
        jobs.truncate(MAX_JOBS_IN_SNAPSHOT);
    }
    for job in &mut jobs {
        job.repo = clean_text(&job.repo, MAX_REPO_CHARS);
        job.workflow = clean_text(&job.workflow, MAX_TEXT_CHARS);
        job.name = clean_text(&job.name, MAX_TEXT_CHARS);
        if let Some(name) = job.runner_name.as_mut() {
            *name = clean_text(name, MAX_RUNNER_CHARS);
        }
        if let Some(value) = job.started_at.as_mut() {
            *value = clean_text(value, 40);
        }
        if let Some(value) = job.queued_at.as_mut() {
            *value = clean_text(value, 40);
        }
        job.labels = job
            .labels
            .drain(..)
            .take(MAX_JOB_LABELS)
            .map(|label| clean_text(&label, MAX_TEXT_CHARS))
            .collect();
    }
    jobs
}

fn repositories(hosts: &[HostView]) -> Vec<String> {
    let mut repos = BTreeSet::new();
    for host in hosts {
        for profile in &host.status.profiles {
            if let Some(repo) = profile.repo.as_deref().map(str::trim) {
                if !repo.is_empty() {
                    repos.insert(repo.to_string());
                }
            }
        }
    }
    repos.into_iter().collect()
}

fn collect_hosts(
    config: &FleetConfig,
    api_base: &str,
    now: i64,
    stale_after: i64,
) -> Vec<HostView> {
    let mut hosts = Vec::with_capacity(config.hosts.len());
    for host in config.hosts.values() {
        let machine = probe_machine(host, api_base, now);
        let status = match state::load_snapshot(&config.state_dir, &host.name) {
            Ok(Some(snapshot)) => status_view(&snapshot, now, stale_after),
            Ok(None) => HostStatusView {
                error: Some("no node status snapshot yet".into()),
                stale: true,
                ..HostStatusView::default()
            },
            Err(message) => HostStatusView {
                error: Some(message),
                stale: true,
                ..HostStatusView::default()
            },
        };
        hosts.push(HostView {
            name: host.name.clone(),
            machine,
            status,
        });
    }
    hosts
}

fn status_view(snapshot: &state::Snapshot, now: i64, stale_after: i64) -> HostStatusView {
    let Some(ok) = snapshot.last_ok.as_ref() else {
        return HostStatusView {
            error: Some("no successful node status yet".into()),
            stale: true,
            ..HostStatusView::default()
        };
    };
    let observed_at = parse_rfc3339(&ok.observed_at);
    let too_old = observed_at
        .map(|observed| now.saturating_sub(observed) > stale_after)
        .unwrap_or(true);
    // F1 keeps `last_ok` across failed rounds. A newer asleep/unknown/error
    // attempt means the last successful status is not current, even while it is
    // still inside the age window: its capacity cannot be trusted. The profiles
    // remain available as last-known asleep/cooling capability.
    let stale = too_old || newer_non_ok_attempt(snapshot, &ok.observed_at);
    let Some(status) = ok.status.as_ref() else {
        return HostStatusView {
            observed_at: Some(ok.observed_at.clone()),
            stale,
            error: Some("node status snapshot has no status object".into()),
            ..HostStatusView::default()
        };
    };
    parse_node_status(status, Some(ok.observed_at.clone()), stale)
}

fn newer_non_ok_attempt(snapshot: &state::Snapshot, last_ok_at: &str) -> bool {
    let Some(attempt) = snapshot.last_attempt.as_ref() else {
        return false;
    };
    if attempt.reachability == "ok" {
        return false;
    }
    match (parse_rfc3339(&attempt.at), parse_rfc3339(last_ok_at)) {
        (Some(attempt_at), Some(ok_at)) => attempt_at > ok_at,
        _ => false,
    }
}

fn parse_node_status(status: &Value, observed_at: Option<String>, stale: bool) -> HostStatusView {
    let mut view = HostStatusView {
        observed_at,
        stale,
        ..HostStatusView::default()
    };
    let Some(object) = status.as_object() else {
        view.error = Some("node status is not a JSON object".into());
        return view;
    };

    match object.get("max_jobs") {
        None => issue(&mut view, "status has no max_jobs"),
        Some(Value::Null) => {
            view.capacity_error = Some("node reported max_jobs=null".into());
        }
        Some(value) => match value.as_u64().filter(|value| *value > 0) {
            Some(max) => view.max_jobs = Some(max),
            None => {
                view.capacity_error = Some("node max_jobs is not a positive integer".into());
                issue(&mut view, "status has an invalid max_jobs");
            }
        },
    }

    match object.get("slot_error") {
        None => {
            view.capacity_error = Some("status has no slot_error".into());
            issue(&mut view, "status has no slot_error");
        }
        Some(Value::Null) => {}
        Some(Value::String(message)) if message.trim().is_empty() => {}
        Some(Value::String(message)) => {
            view.slot_error = Some(clean_text(message, MAX_TEXT_CHARS));
            view.capacity_error = Some(format!(
                "slot state unavailable: {}",
                view.slot_error.as_deref().unwrap_or("unknown")
            ));
        }
        Some(_) => {
            view.capacity_error = Some("node slot_error is not a string".into());
            issue(&mut view, "status has an invalid slot_error");
        }
    }

    let mut occupied = 0u64;
    let mut holder_states_known = true;
    match object.get("slot_holders") {
        None => {
            holder_states_known = false;
            view.capacity_error = Some("status has no slot_holders".into());
            issue(&mut view, "status has no slot_holders");
        }
        Some(Value::Array(holders)) => {
            if holders.len() > MAX_HOLDERS_PER_HOST {
                issue(&mut view, "status has too many slot holders");
            }
            for holder in holders.iter().take(MAX_HOLDERS_PER_HOST) {
                let Some(holder) = holder.as_object() else {
                    holder_states_known = false;
                    continue;
                };
                let state = holder
                    .get("state")
                    .and_then(Value::as_str)
                    .map(|value| clean_text(value, MAX_TEXT_CHARS))
                    .unwrap_or_default();
                match state.as_str() {
                    "created" | "running" | "restarting" | "paused" => occupied += 1,
                    "exited" | "dead" | "removing" | "none" => {}
                    _ => holder_states_known = false,
                }
                view.holders.push(HolderView {
                    profile: holder
                        .get("profile")
                        .and_then(Value::as_str)
                        .map(|value| clean_text(value, MAX_TEXT_CHARS))
                        .unwrap_or_default(),
                    runner: holder
                        .get("runner")
                        .and_then(Value::as_str)
                        .map(|value| clean_text(value, MAX_TEXT_CHARS))
                        .unwrap_or_default(),
                    state,
                });
            }
        }
        Some(_) => {
            holder_states_known = false;
            view.capacity_error = Some("node slot_holders is not an array".into());
            issue(&mut view, "status has an invalid slot_holders");
        }
    }
    if holder_states_known {
        view.occupied = Some(occupied);
    } else {
        view.capacity_error = Some(view.capacity_error.take().unwrap_or_else(|| {
            "a slot holder has an unknown state; not treating it as free".into()
        }));
    }

    match object.get("profiles") {
        None => issue(&mut view, "status has no profiles"),
        Some(Value::Array(profiles)) => {
            if profiles.len() > MAX_PROFILES_PER_HOST {
                issue(&mut view, "status has too many profiles");
            }
            for profile in profiles.iter().take(MAX_PROFILES_PER_HOST) {
                match parse_profile(profile) {
                    Ok(profile) => view.profiles.push(profile),
                    Err(message) => issue(&mut view, message),
                }
            }
        }
        Some(_) => issue(&mut view, "status profiles is not an array"),
    }

    view.upgrade_required = !view.issues.is_empty();
    if view.stale {
        view.capacity_error.get_or_insert_with(|| {
            "node status snapshot is stale; not claiming a free slot".into()
        });
    }
    if view.capacity_error.is_some() {
        view.free = None;
    } else if let (Some(max), Some(occupied)) = (view.max_jobs, view.occupied) {
        view.free = Some(max.saturating_sub(occupied));
    }
    view
}

fn parse_profile(value: &Value) -> Result<ProfileView, String> {
    let Some(object) = value.as_object() else {
        return Err("status contains a profile that is not an object".into());
    };
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(|value| clean_text(value, MAX_TEXT_CHARS))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "status contains a profile without a name".to_string())?;

    let repo = match object.get("repo") {
        None => return Err(format!("profile {name}: status has no repo")),
        Some(Value::Null) => None,
        Some(Value::String(repo)) if repo.trim().is_empty() => None,
        Some(Value::String(repo)) => Some(clean_text(repo, MAX_REPO_CHARS)),
        Some(_) => return Err(format!("profile {name}: repo is not a string or null")),
    };
    let runner_name_prefix = match object.get("runner_name_prefix") {
        None => return Err(format!("profile {name}: status has no runner_name_prefix")),
        Some(Value::String(prefix)) => clean_text(prefix, MAX_RUNNER_CHARS),
        Some(_) => {
            return Err(format!(
                "profile {name}: runner_name_prefix is not a string"
            ))
        }
    };
    let labels = match object.get("labels") {
        None => return Err(format!("profile {name}: status has no labels")),
        Some(Value::Array(labels)) => {
            if labels.len() > MAX_LABELS_PER_PROFILE {
                return Err(format!("profile {name}: status has too many labels"));
            }
            let mut out = Vec::with_capacity(labels.len());
            for label in labels {
                let Some(label) = label.as_str() else {
                    return Err(format!("profile {name}: labels contains a non-string"));
                };
                out.push(clean_text(label, MAX_TEXT_CHARS));
            }
            out
        }
        Some(_) => return Err(format!("profile {name}: labels is not an array")),
    };
    let managed_by = match object.get("managed_by") {
        None => return Err(format!("profile {name}: status has no managed_by")),
        Some(Value::String(value)) if value == "fleet" || value == "local" => value.clone(),
        Some(_) => return Err(format!("profile {name}: managed_by is not fleet or local")),
    };
    let service = object
        .get("service")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("profile {name}: status has no service state"))?;
    let service_active = service
        .get("active")
        .and_then(Value::as_str)
        .map(|value| clean_text(value, MAX_TEXT_CHARS))
        .ok_or_else(|| format!("profile {name}: service.active is missing"))?;
    let service_enabled = service
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("profile {name}: service.enabled is missing"))?;

    let mut admission_mode = None;
    let mut delay_seconds = None;
    if let Some(admission) = object.get("admission").and_then(Value::as_object) {
        admission_mode = admission
            .get("mode")
            .and_then(Value::as_u64)
            .and_then(|mode| u8::try_from(mode).ok())
            .filter(|mode| *mode <= 2);
        delay_seconds = admission
            .get("delay_seconds")
            .and_then(Value::as_u64)
            .filter(|delay| *delay > 0);
    }
    let loop_state = object
        .get("loop")
        .and_then(Value::as_object)
        .and_then(|loop_state| loop_state.get("state"))
        .and_then(Value::as_str)
        .map(|value| clean_text(value, MAX_TEXT_CHARS));

    Ok(ProfileView {
        name,
        repo,
        runner_name_prefix,
        labels,
        managed_by,
        service_active,
        service_enabled,
        admission_mode,
        delay_seconds,
        loop_state,
    })
}

fn issue(view: &mut HostStatusView, message: impl Into<String>) {
    if view.issues.len() < MAX_ISSUES_PER_HOST {
        view.issues.push(message.into());
    }
}

fn probe_machine(host: &HostConfig, base: &str, now: i64) -> MachineView {
    let observed_at = format_rfc3339(now);
    let Some(machine_id) = host.instabox_machine_id.as_deref() else {
        return machine_error("host has no instabox_machine_id", observed_at);
    };
    let key = match api::api_key(host) {
        Ok(key) => key,
        Err(message) => return machine_error(&message, observed_at),
    };
    let url = format!("{base}/v1/machines/{machine_id}");
    let agent = api::agent(Duration::from_secs(api::MACHINE_TIMEOUT_SECONDS));
    let response = agent.get(&url).header("X-API-Key", &key).call();
    let mut response = match response {
        Ok(response) => response,
        Err(error) => {
            return machine_error(
                &format!("instabox API request failed: {error}"),
                observed_at,
            )
        }
    };
    let status = response.status().as_u16();
    if status != 200 {
        return machine_error(&format!("instabox API returned HTTP {status}"), observed_at);
    }
    let mut bytes = Vec::new();
    if let Err(error) = response
        .body_mut()
        .as_reader()
        .take(MAX_MACHINE_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        return machine_error(&format!("read instabox response: {error}"), observed_at);
    }
    if bytes.len() as u64 > MAX_MACHINE_BODY_BYTES {
        return machine_error("instabox response is too large", observed_at);
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            return machine_error(
                &format!("instabox response is not valid JSON: {error}"),
                observed_at,
            )
        }
    };
    decode_machine(&value, machine_id, now, observed_at)
}

fn decode_machine(value: &Value, machine_id: &str, now: i64, observed_at: String) -> MachineView {
    let Some(object) = value.as_object() else {
        return machine_error("instabox response is not a JSON object", observed_at);
    };
    match object.get("id").and_then(Value::as_str) {
        Some(id) if id == machine_id => {}
        Some(_) => return machine_error("instabox response machine id mismatch", observed_at),
        None => return machine_error("instabox response has no machine id", observed_at),
    }
    let state = match object.get("state").and_then(Value::as_str) {
        Some(state) if !state.trim().is_empty() => clean_text(state, MAX_TEXT_CHARS),
        _ => return machine_error("instabox response has no string state", observed_at),
    };
    let cooldown_until = object
        .get("cooldownUntil")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| clean_text(value, MAX_TEXT_CHARS));
    let cooldown_reason = object
        .get("cooldownReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| clean_text(value, MAX_TEXT_CHARS));
    let kind = if state == "running" {
        // A running machine is awake regardless of cooldown metadata. Some
        // platforms publish a cooldown for the next stop; that is not evidence
        // that this run is unavailable now.
        MachineKind::Running
    } else if cooldown_reason.is_some() {
        // The controller blocks on any nonempty reason, even when
        // cooldownUntil is absent, invalid or already past.
        MachineKind::Cooling
    } else if let Some(until) = cooldown_until.as_deref() {
        match parse_rfc3339(until) {
            // The controller refuses to act on an unreadable expiry, so it
            // cannot prove that cooldown has passed.
            None => MachineKind::Cooling,
            Some(epoch) if epoch > now => MachineKind::Cooling,
            Some(_) => MachineKind::Asleep,
        }
    } else {
        MachineKind::Asleep
    };
    MachineView {
        kind,
        state,
        cooldown_until,
        cooldown_reason,
        observed_at,
        error: None,
    }
}

fn machine_error(message: &str, observed_at: String) -> MachineView {
    MachineView {
        kind: MachineKind::Unknown,
        state: "unknown".into(),
        cooldown_until: None,
        cooldown_reason: None,
        observed_at,
        error: Some(clean_text(message, MAX_TEXT_CHARS)),
    }
}

fn clean_text(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect()
}

// ---------------------------------------------------------------------------
// Eligibility and runner-name mapping

pub fn has_numeric_run_label(job: &GithubJob) -> bool {
    job.labels
        .iter()
        .any(|label| numeric_run_suffix(label).is_some())
}

fn numeric_run_suffix(label: &str) -> Option<&str> {
    let prefix = "run-";
    let head = label.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let digits = label.get(prefix.len()..)?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(digits)
}

/// Exact label matching: every ordinary label must be in the profile's labels
/// (case-insensitively), `self-hosted` is always implicit, and a numeric
/// `run-<id>` label is accepted only when it is the one canonical tag for the
/// job's authoritative positive `run_id`. Nonnumeric `run-*` labels are
/// ordinary labels, exactly like the Go runner. An older snapshot without a
/// run id cannot verify a numeric tag and is reported as such rather than
/// guessed.
fn profile_matches_job(profile: &ProfileView, job: &GithubJob) -> ProfileMatch {
    let Some(repo) = profile.repo.as_deref() else {
        return ProfileMatch::NoRepo;
    };
    if !repo.eq_ignore_ascii_case(job.repo.trim()) {
        return ProfileMatch::RepoMismatch;
    }
    if job.labels.is_empty() {
        return ProfileMatch::LabelMismatch;
    }
    let mut allowed = BTreeSet::new();
    allowed.insert("self-hosted".to_string());
    for label in &profile.labels {
        allowed.insert(label.to_lowercase());
    }
    let mut numeric = Vec::new();
    for label in &job.labels {
        if let Some(digits) = numeric_run_suffix(label) {
            numeric.push(digits);
            continue;
        }
        if !allowed.contains(&label.to_lowercase()) {
            return ProfileMatch::LabelMismatch;
        }
    }
    if numeric.is_empty() {
        return ProfileMatch::Match;
    }
    if numeric.len() != 1 {
        return ProfileMatch::LabelMismatch;
    }
    let Some(run_id) = job.run_id.filter(|id| *id > 0) else {
        return ProfileMatch::RunIdUnavailable;
    };
    let digits = numeric[0];
    let Ok(id) = digits.parse::<u64>() else {
        return ProfileMatch::LabelMismatch;
    };
    // Numeric run labels never fall back to the ordinary allowlist: a
    // mismatched, noncanonical or nonpositive tag stays invalid even if the
    // profile lists that exact text.
    if id != run_id || id.to_string() != digits {
        return ProfileMatch::LabelMismatch;
    }
    ProfileMatch::Match
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileMatch {
    Match,
    NoRepo,
    RepoMismatch,
    LabelMismatch,
    RunIdUnavailable,
}

/// What one host can do for one queued job. `Awake` evaluations require a
/// fresh status snapshot and a known capacity; stale or unknown evidence never
/// becomes a free slot.
pub fn host_eligibility(host: &HostView, job: &GithubJob, now: i64) -> Eligibility {
    if host.status.upgrade_required {
        return Eligibility::Upgrade;
    }
    let mut matches = 0usize;
    let mut run_unavailable = false;
    let mut profiles = Vec::new();
    for profile in &host.status.profiles {
        match profile_matches_job(profile, job) {
            ProfileMatch::Match => {
                matches += 1;
                profiles.push(profile);
            }
            ProfileMatch::RunIdUnavailable => {
                matches += 1;
                run_unavailable = true;
            }
            ProfileMatch::NoRepo | ProfileMatch::RepoMismatch | ProfileMatch::LabelMismatch => {}
        }
    }
    if matches == 0 {
        return Eligibility::NoProfile;
    }

    match host.machine.kind {
        MachineKind::Unknown => {
            return Eligibility::Unknown(
                host.machine
                    .error
                    .clone()
                    .unwrap_or_else(|| "machine state is unknown".into()),
            )
        }
        MachineKind::Asleep | MachineKind::Cooling => {
            if run_unavailable && profiles.is_empty() {
                return Eligibility::RunIdUnavailable;
            }
            let capable = profiles
                .iter()
                .any(|profile| profile_looks_capable(profile));
            let paused = profiles
                .iter()
                .any(|profile| profile.admission_mode == Some(0));
            if capable {
                return match host.machine.kind {
                    MachineKind::Cooling => Eligibility::CoolingCapable {
                        until: future_cooldown(&host.machine, now),
                    },
                    _ => Eligibility::AsleepCapable,
                };
            }
            return if paused {
                Eligibility::Paused
            } else {
                Eligibility::Unknown("last-known profile state is not accepting".into())
            };
        }
        MachineKind::Running => {}
    }

    if host.status.stale {
        return Eligibility::Stale;
    }
    if let Some(error) = host
        .status
        .error
        .as_ref()
        .or(host.status.capacity_error.as_ref())
    {
        return Eligibility::Unknown(error.clone());
    }
    let Some(free) = host.status.free else {
        return Eligibility::Unknown("host capacity is unknown".into());
    };
    let Some(max) = host.status.max_jobs else {
        return Eligibility::Unknown("host max_jobs is unknown".into());
    };
    if free == 0 {
        return Eligibility::Full { max };
    }
    if run_unavailable && profiles.is_empty() {
        return Eligibility::RunIdUnavailable;
    }

    let mut delayed = None;
    let mut paused = false;
    let mut inactive = false;
    for profile in profiles {
        if profile.service_active != "active" || !profile.service_enabled {
            inactive = true;
            continue;
        }
        if profile.loop_state.as_deref() == Some("failed") {
            inactive = true;
            continue;
        }
        match profile.admission_mode {
            Some(0) => paused = true,
            Some(1) => {
                return Eligibility::Eligible {
                    profile: profile.name.clone(),
                    free,
                    max,
                }
            }
            Some(2) => {
                // Delayed mode starts its per-job grace when the node first
                // sees the job, not when GitHub queued it. Queue age can never
                // prove local readiness, so keep the profile eligible in
                // principle but never claim a free slot from this alone.
                let delay = profile.delay_seconds.unwrap_or(60);
                let age = job
                    .queued_at
                    .as_deref()
                    .and_then(parse_rfc3339)
                    .map(|queued| now.saturating_sub(queued));
                delayed = Some(Eligibility::Delayed { age, delay });
            }
            _ => inactive = true,
        }
    }
    if let Some(delayed) = delayed {
        return delayed;
    }
    if paused {
        return Eligibility::Paused;
    }
    if inactive {
        return Eligibility::Unknown("matching profile is not active".into());
    }
    Eligibility::NoProfile
}

fn profile_looks_capable(profile: &ProfileView) -> bool {
    profile.service_active == "active"
        && profile.service_enabled
        && profile.loop_state.as_deref() != Some("failed")
        && !matches!(profile.admission_mode, Some(0) | None)
}

/// A published expiry is only displayed while it is still in the future. A
/// nonempty reason blocks independently of the timestamp.
fn future_cooldown(machine: &MachineView, now: i64) -> Option<String> {
    machine
        .cooldown_until
        .as_deref()
        .filter(|until| {
            parse_rfc3339(until)
                .map(|epoch| epoch > now)
                .unwrap_or(false)
        })
        .map(str::to_string)
}

/// Exact holder names win. Without one, only a unambiguous
/// `<prefix>-YYYYMMDD-HHMMSS` match against the job's repo is accepted.
pub fn map_running_job(snapshot: &JobsSnapshot, job: &GithubJob) -> RunnerMatch {
    let Some(runner_name) = job.runner_name.as_deref().map(str::trim) else {
        return RunnerMatch::Unmapped;
    };
    if runner_name.is_empty() {
        return RunnerMatch::Unmapped;
    }

    let mut exact = BTreeSet::new();
    for host in &snapshot.hosts {
        for holder in &host.status.holders {
            if holder.runner != runner_name {
                continue;
            }
            if let Some(profile) = host
                .status
                .profiles
                .iter()
                .find(|profile| profile.name == holder.profile)
            {
                if profile_repo_matches(profile, job) {
                    exact.insert((host.name.clone(), profile.name.clone()));
                }
            }
        }
    }
    if exact.len() == 1 {
        let (host, profile) = exact.into_iter().next().unwrap();
        return RunnerMatch::Host { host, profile };
    }
    if exact.len() > 1 {
        return RunnerMatch::Ambiguous;
    }

    let mut prefix = BTreeSet::new();
    for host in &snapshot.hosts {
        for profile in &host.status.profiles {
            if !profile_repo_matches(profile, job) {
                continue;
            }
            let candidate_prefix = if profile.runner_name_prefix.is_empty() {
                profile.name.as_str()
            } else {
                profile.runner_name_prefix.as_str()
            };
            if runner_name_matches_prefix(candidate_prefix, runner_name) {
                prefix.insert((host.name.clone(), profile.name.clone()));
            }
        }
    }
    match prefix.len() {
        0 => RunnerMatch::Unmapped,
        1 => {
            let (host, profile) = prefix.into_iter().next().unwrap();
            RunnerMatch::Host { host, profile }
        }
        _ => RunnerMatch::Ambiguous,
    }
}

fn profile_repo_matches(profile: &ProfileView, job: &GithubJob) -> bool {
    profile
        .repo
        .as_deref()
        .map(|repo| repo.eq_ignore_ascii_case(job.repo.trim()))
        .unwrap_or(false)
}

fn runner_name_matches_prefix(prefix: &str, name: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let Some(stamp) = rest.strip_prefix('-') else {
        return false;
    };
    valid_runner_stamp(stamp)
}

/// The node uses `UTC yyyymmdd-hhmmss`, exactly 15 characters.
fn valid_runner_stamp(stamp: &str) -> bool {
    let bytes = stamp.as_bytes();
    if bytes.len() != 15 || bytes[8] != b'-' {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if index != 8 && !byte.is_ascii_digit() {
            return false;
        }
    }
    let date = format!(
        "{}-{}-{}T{}:{}:{}Z",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15]
    );
    parse_rfc3339(&date).is_some()
}

// ---------------------------------------------------------------------------
// `jobs` command

pub fn command(config: &FleetConfig) -> i32 {
    match load_snapshot(&config.state_dir) {
        Ok(None) => {
            println!("no job snapshot yet (serve has not collected the job view)");
            0
        }
        Err(message) => {
            eprintln!("{}: {message}", env!("CARGO_PKG_NAME"));
            1
        }
        Ok(Some(mut snapshot)) => {
            let now = now_seconds();
            let stale_after =
                crate::serve::stale_after_seconds(state::load_serve_interval(&config.state_dir));
            refresh_cached_hosts(&mut snapshot, now, stale_after);
            print_job_view(&snapshot, now);
            0
        }
    }
}

/// `jobs` may read a snapshot long after the F2 worker wrote it. Recheck both
/// the node-status age and the machine-probe age instead of trusting the
/// `stale`/`free` values recorded at collection time. Profiles stay intact so
/// an asleep/cooling host still shows last-known capability; only current
/// capacity becomes unknown.
fn refresh_cached_hosts(snapshot: &mut JobsSnapshot, now: i64, stale_after: i64) {
    for host in &mut snapshot.hosts {
        let status_stale = timestamp_age(host.status.observed_at.as_deref(), now)
            .map(|age| age > stale_after)
            .unwrap_or(true);
        if status_stale {
            host.status.stale = true;
            host.status.free = None;
            host.status.capacity_error.get_or_insert_with(|| {
                "node status snapshot is stale; not claiming a free slot".into()
            });
        }
        let machine_stale = timestamp_age(Some(host.machine.observed_at.as_str()), now)
            .map(|age| age > MACHINE_STALE_SECONDS)
            .unwrap_or(true);
        if machine_stale {
            // Keep the last-known kind/profiles: asleep/cooling capability is
            // a separate, historical classification. A running machine whose
            // probe is old has no current evidence for a free slot.
            host.status.free = None;
            host.status.capacity_error.get_or_insert_with(|| {
                "machine state observation is stale; capacity is unknown".into()
            });
        }
    }
}

fn print_job_view(snapshot: &JobsSnapshot, now: i64) {
    let github = &snapshot.github;
    let has_success = github.last_success_at.is_some();
    let data_available = has_success || !github.jobs.is_empty();

    if !github.token_configured {
        println!("GitHub: token is not configured in the serve environment");
    }
    if let Some(success) = &github.last_success_at {
        let age = timestamp_age(Some(success), now);
        println!(
            "GitHub data: {success}{}{}",
            age.map(|age| format!(" ({})", format_age(age)))
                .unwrap_or_default(),
            if age.map(|age| age > GITHUB_STALE_SECONDS).unwrap_or(true) {
                " (stale)"
            } else {
                ""
            }
        );
    } else if github.token_configured {
        println!("GitHub data: no successful poll yet");
    }
    if let Some(error) = &github.last_error {
        let at = github.error_at.as_deref().unwrap_or("unknown time");
        println!("GitHub error: {error} (at {at})");
    }
    if let Some(paused) = &github.paused_until {
        println!("GitHub paused until: {paused}");
    }

    println!();
    println!("RUNNING JOBS");
    print_running(snapshot, data_available);
    println!();
    println!("QUEUED JOBS");
    print_queued(snapshot, now, data_available);

    let upgrades: Vec<&str> = snapshot
        .hosts
        .iter()
        .filter(|host| host.status.upgrade_required)
        .map(|host| host.name.as_str())
        .collect();
    if !upgrades.is_empty() {
        println!();
        println!(
            "node upgrade needed: {} (status lacks the F2 fields)",
            upgrades.join(", ")
        );
    }

    println!();
    let age = timestamp_age(Some(snapshot.observed_at.as_str()), now);
    println!(
        "snapshot: {}{}",
        if snapshot.observed_at.is_empty() {
            "unknown".to_string()
        } else {
            snapshot.observed_at.clone()
        },
        age.map(|age| format!(" ({} ago)", format_age(age)))
            .unwrap_or_default()
    );
    if github.rate_remaining.is_some() || github.rate_limit.is_some() {
        println!(
            "GitHub rate: {}/{} remaining{}",
            github
                .rate_remaining
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".into()),
            github
                .rate_limit
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".into()),
            github
                .rate_reset_at
                .as_deref()
                .map(|reset| format!(", resets {reset}"))
                .unwrap_or_default()
        );
    }
}

fn print_running(snapshot: &JobsSnapshot, data_available: bool) {
    let jobs: Vec<&GithubJob> = snapshot
        .github
        .jobs
        .iter()
        .filter(|job| job.status == JobStatus::InProgress)
        .collect();
    if jobs.is_empty() {
        if data_available {
            println!("(none)");
        } else {
            println!("(not available)");
        }
        return;
    }
    println!("REPO\tWORKFLOW / JOB\tRUNNER\tHOST\tSTARTED");
    for job in jobs {
        let host = match map_running_job(snapshot, job) {
            RunnerMatch::Host { host, profile } => format!("{host}/{profile}"),
            RunnerMatch::Unmapped => "? (unmapped)".into(),
            RunnerMatch::Ambiguous => "? (ambiguous)".into(),
        };
        println!(
            "{}\t{}\t{}\t{}\t{}",
            short(&job.repo),
            short(&job_title(job)),
            short(job.runner_name.as_deref().unwrap_or("-")),
            host,
            job.started_at.as_deref().unwrap_or("-")
        );
    }
}

fn print_queued(snapshot: &JobsSnapshot, now: i64, data_available: bool) {
    let jobs: Vec<&GithubJob> = snapshot
        .github
        .jobs
        .iter()
        .filter(|job| job.status == JobStatus::Queued)
        .collect();
    if jobs.is_empty() {
        if data_available {
            println!("(none)");
        } else {
            println!("(not available)");
        }
        return;
    }
    println!("REPO\tWORKFLOW / JOB\tLABELS\tQUEUED\tHOSTS");
    for job in jobs {
        let age = job
            .queued_at
            .as_deref()
            .and_then(parse_rfc3339)
            .map(|queued| now.saturating_sub(queued));
        let mut hosts = Vec::new();
        for host in &snapshot.hosts {
            match host_eligibility(host, job, now) {
                Eligibility::NoProfile => {}
                other => hosts.push(format!("{}: {}", host.name, describe_eligibility(&other))),
            }
        }
        if hosts.is_empty() {
            let repo_known = snapshot.hosts.iter().any(|host| {
                host.status
                    .profiles
                    .iter()
                    .any(|profile| profile_repo_matches(profile, job))
            });
            if repo_known && has_numeric_run_label(job) {
                let reason = if job.run_id.filter(|id| *id > 0).is_some() {
                    "run-targeted job; no matching runner"
                } else {
                    "run id unknown in this snapshot"
                };
                hosts.push(format!("no eligible host ({reason})"));
            } else {
                hosts.push("no matching fleet profile".into());
            }
        }
        println!(
            "{}\t{}\t{}\t{}\t{}",
            short(&job.repo),
            short(&job_title(job)),
            short(&job.labels.join(", ")),
            age.map(format_age).unwrap_or_else(|| "?".into()),
            hosts.join("; ")
        );
    }
}

fn describe_eligibility(eligibility: &Eligibility) -> String {
    match eligibility {
        Eligibility::Eligible { profile, free, max } => {
            format!("free {free}/{max} via {profile}")
        }
        Eligibility::Full { max } => format!("full {max}/{max}"),
        Eligibility::AsleepCapable => "asleep; may accept when awake".into(),
        Eligibility::CoolingCapable { until } => match until {
            Some(until) => format!("cooling until {until}; may accept later"),
            None => "cooling; may accept later".into(),
        },
        Eligibility::Paused => "paused".into(),
        Eligibility::Delayed { age, delay } => {
            let age = age
                .map(|age| format!("{}s", age.max(0)))
                .unwrap_or_else(|| "?".into());
            format!("delayed; queue age {age}, delay {delay}s, local readiness unverified")
        }
        Eligibility::Stale => "awake; status stale, not free".into(),
        Eligibility::RunIdUnavailable => "run-targeted; run id not available".into(),
        Eligibility::Upgrade => "node upgrade needed".into(),
        Eligibility::Unknown(message) => format!("unknown ({message})"),
        Eligibility::NoProfile => "no matching profile".into(),
    }
}

fn job_title(job: &GithubJob) -> String {
    if job.workflow.trim().is_empty() {
        job.name.clone()
    } else if job.name.trim().is_empty() {
        job.workflow.clone()
    } else {
        format!("{} / {}", job.workflow, job.name)
    }
}

fn short(value: &str) -> String {
    clean_text(value, MAX_TEXT_CHARS)
}

fn timestamp_age(value: Option<&str>, now: i64) -> Option<i64> {
    value
        .and_then(parse_rfc3339)
        .map(|timestamp| now.saturating_sub(timestamp))
}

#[derive(Default)]
struct WorkerLog {
    seen: Vec<String>,
}

impl WorkerLog {
    fn once(&mut self, message: String) {
        if self.seen.iter().any(|seen| seen == &message) {
            return;
        }
        if self.seen.len() >= MAX_LOGGED_ERRORS {
            self.seen.remove(0);
        }
        self.seen.push(message.clone());
        eprintln!("{} serve: {message}", env!("CARGO_PKG_NAME"));
    }
}

// Keep the rate view constructor honest if the updater is refactored.
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::UNIX_EPOCH;

    const NOW: i64 = 1_800_000_000;

    fn profile(name: &str, repo: &str, labels: &[&str]) -> ProfileView {
        ProfileView {
            name: name.into(),
            repo: Some(repo.into()),
            runner_name_prefix: name.into(),
            labels: labels.iter().map(|label| label.to_string()).collect(),
            managed_by: "fleet".into(),
            service_active: "active".into(),
            service_enabled: true,
            admission_mode: Some(1),
            delay_seconds: Some(60),
            loop_state: Some("sleeping".into()),
        }
    }

    fn host(name: &str, machine: MachineKind, status: HostStatusView) -> HostView {
        HostView {
            name: name.into(),
            machine: MachineView {
                kind: machine,
                state: match machine {
                    MachineKind::Running => "running",
                    MachineKind::Asleep => "suspended",
                    MachineKind::Cooling => "suspended",
                    MachineKind::Unknown => "unknown",
                }
                .into(),
                observed_at: format_rfc3339(NOW),
                ..MachineView::default()
            },
            status,
        }
    }

    fn fresh_status(profiles: Vec<ProfileView>, max_jobs: u64, occupied: u64) -> HostStatusView {
        HostStatusView {
            observed_at: Some(format_rfc3339(NOW)),
            max_jobs: Some(max_jobs),
            occupied: Some(occupied),
            free: Some(max_jobs.saturating_sub(occupied)),
            profiles,
            ..HostStatusView::default()
        }
    }

    fn f2_status() -> Value {
        json!({
            "max_jobs": 2,
            "slot_error": null,
            "slot_holders": [],
            "profiles": [{
                "name": "alpha",
                "repo": "me/app",
                "runner_name_prefix": "alpha",
                "labels": ["linux"],
                "managed_by": "fleet",
                "service": {"active": "active", "enabled": true},
                "admission": {"mode": 1, "delay_seconds": 60},
                "loop": {"state": "sleeping"}
            }]
        })
    }

    fn job(labels: &[&str], repo: &str) -> GithubJob {
        GithubJob {
            id: 7,
            run_id: None,
            repo: repo.into(),
            workflow: "ci".into(),
            name: "build".into(),
            status: JobStatus::Queued,
            labels: labels.iter().map(|label| label.to_string()).collect(),
            runner_name: None,
            started_at: None,
            queued_at: Some(format_rfc3339(NOW - 120)),
        }
    }

    #[test]
    fn ordinary_labels_match_case_insensitively_with_implicit_self_hosted() {
        let profile = profile("alpha", "me/app", &["linux"]);
        assert_eq!(
            profile_matches_job(&profile, &job(&["SELF-HOSTED", "Linux"], "me/app")),
            ProfileMatch::Match
        );
        assert_eq!(
            profile_matches_job(&profile, &job(&["self-hosted", "linux", "gpu"], "me/app")),
            ProfileMatch::LabelMismatch
        );
        assert_eq!(
            profile_matches_job(&profile, &job(&["self-hosted"], "other/app")),
            ProfileMatch::RepoMismatch
        );
        let mut local = profile.clone();
        local.managed_by = "local".into();
        assert_eq!(
            profile_matches_job(&local, &job(&["self-hosted", "linux"], "me/app")),
            ProfileMatch::Match
        );
    }

    #[test]
    fn canonical_run_label_matches_only_the_owning_positive_run_id() {
        let alpha = profile("alpha", "me/app", &["linux"]);
        let mut target = job(&["self-hosted", "linux", "run-42"], "me/app");
        target.run_id = Some(42);
        assert_eq!(profile_matches_job(&alpha, &target), ProfileMatch::Match);

        // Labels are case-insensitive like ordinary labels.
        target.labels[2] = "RUN-42".into();
        assert_eq!(profile_matches_job(&alpha, &target), ProfileMatch::Match);

        // Only the canonical spelling of the owning positive id is accepted.
        target.labels[2] = "run-0042".into();
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::LabelMismatch
        );
        target.labels[2] = "run-0".into();
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::LabelMismatch
        );
        target.labels[2] = "run-43".into();
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::LabelMismatch
        );
        target.labels[2] = "run-99999999999999999999".into();
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::LabelMismatch
        );

        // A missing run id (older snapshot) cannot verify a numeric tag.
        target.labels[2] = "run-42".into();
        target.run_id = None;
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::RunIdUnavailable
        );
        target.run_id = Some(0);
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::RunIdUnavailable
        );

        // More than one numeric tag is always invalid.
        target.run_id = Some(42);
        target.labels = vec!["self-hosted".into(), "run-42".into(), "run-43".into()];
        assert_eq!(
            profile_matches_job(&alpha, &target),
            ProfileMatch::LabelMismatch
        );

        // A nonnumeric run-* label is just another ordinary exact label.
        assert_eq!(
            profile_matches_job(
                &alpha,
                &job(&["self-hosted", "linux", "run-nightly"], "me/app")
            ),
            ProfileMatch::LabelMismatch
        );
        let nightly = profile("alpha", "me/app", &["linux", "run-nightly"]);
        assert_eq!(
            profile_matches_job(
                &nightly,
                &job(&["self-hosted", "linux", "run-nightly"], "me/app")
            ),
            ProfileMatch::Match
        );
        let bare = profile("alpha", "me/app", &["linux", "run-"]);
        assert_eq!(
            profile_matches_job(&bare, &job(&["self-hosted", "linux", "run-"], "me/app")),
            ProfileMatch::Match
        );

        // Numeric tags never fall back to the profile allowlist.
        let allowlisted = profile("alpha", "me/app", &["linux", "run-0042"]);
        let mut noncanonical = job(&["self-hosted", "linux", "run-0042"], "me/app");
        noncanonical.run_id = Some(42);
        assert_eq!(
            profile_matches_job(&allowlisted, &noncanonical),
            ProfileMatch::LabelMismatch
        );
        assert_eq!(numeric_run_suffix("RUN-42"), Some("42"));
        assert_eq!(numeric_run_suffix("éé"), None);
        assert_eq!(numeric_run_suffix("run-"), None);
    }

    #[test]
    fn eligibility_requires_fresh_capacity_and_an_active_profile() {
        let job = job(&["self-hosted", "linux"], "me/app");
        let ready = host(
            "s1",
            MachineKind::Running,
            fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 0),
        );
        assert_eq!(
            host_eligibility(&ready, &job, NOW),
            Eligibility::Eligible {
                profile: "alpha".into(),
                free: 1,
                max: 1
            }
        );

        let mut full = ready.clone();
        full.status = fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 1);
        assert_eq!(
            host_eligibility(&full, &job, NOW),
            Eligibility::Full { max: 1 }
        );

        let mut stale = ready.clone();
        stale.status.stale = true;
        stale.status.free = None;
        stale.status.capacity_error = Some("node status snapshot is stale".into());
        assert_eq!(host_eligibility(&stale, &job, NOW), Eligibility::Stale);

        let mut unknown_slot = ready.clone();
        unknown_slot.status.free = None;
        unknown_slot.status.capacity_error = Some("slot unknown".into());
        assert!(matches!(
            host_eligibility(&unknown_slot, &job, NOW),
            Eligibility::Unknown(_)
        ));

        let mut inactive = ready.clone();
        inactive.status.profiles[0].service_active = "inactive".into();
        assert!(matches!(
            host_eligibility(&inactive, &job, NOW),
            Eligibility::Unknown(_)
        ));

        let mut disabled = ready.clone();
        disabled.status.profiles[0].service_enabled = false;
        assert!(matches!(
            host_eligibility(&disabled, &job, NOW),
            Eligibility::Unknown(_)
        ));
    }

    #[test]
    fn delayed_mode_never_claims_readiness_from_github_queue_age() {
        let mut delayed = profile("alpha", "me/app", &["linux"]);
        delayed.admission_mode = Some(2);
        delayed.delay_seconds = Some(300);
        let queued = job(&["self-hosted", "linux"], "me/app");
        let running = host(
            "s1",
            MachineKind::Running,
            fresh_status(vec![delayed.clone()], 1, 0),
        );
        assert_eq!(
            host_eligibility(&running, &queued, NOW),
            Eligibility::Delayed {
                age: Some(120),
                delay: 300
            }
        );

        // The node's per-job grace starts when the node sees the job. Even a
        // GitHub queue age beyond the configured delay is not local evidence.
        let mut old = queued.clone();
        old.queued_at = Some(format_rfc3339(NOW - 301));
        assert_eq!(
            host_eligibility(&running, &old, NOW),
            Eligibility::Delayed {
                age: Some(301),
                delay: 300
            }
        );
        assert!(matches!(
            host_eligibility(&running, &old, NOW),
            Eligibility::Delayed { .. }
        ));
        let text = describe_eligibility(&host_eligibility(&running, &old, NOW));
        assert!(text.contains("delayed"), "{text}");
        assert!(text.contains("queue age 301s"), "{text}");
        assert!(text.contains("unverified"), "{text}");
        assert!(!text.contains("free"), "{text}");

        // A normal-mode profile on the same host still supplies local evidence.
        let mut normal = delayed.clone();
        normal.admission_mode = Some(1);
        let ready = host(
            "s1",
            MachineKind::Running,
            fresh_status(vec![delayed, normal], 1, 0),
        );
        assert!(matches!(
            host_eligibility(&ready, &old, NOW),
            Eligibility::Eligible { .. }
        ));
    }

    #[test]
    fn sleeping_host_keeps_last_known_capability_but_awake_stale_does_not() {
        let job = job(&["self-hosted", "linux"], "me/app");
        let mut status = fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 0);
        status.stale = true;
        status.free = None;
        let asleep = host("s2", MachineKind::Asleep, status.clone());
        assert_eq!(
            host_eligibility(&asleep, &job, NOW),
            Eligibility::AsleepCapable
        );

        let awake = host("s2", MachineKind::Running, status);
        assert_eq!(host_eligibility(&awake, &job, NOW), Eligibility::Stale);

        let mut cooling = asleep.clone();
        cooling.machine.kind = MachineKind::Cooling;
        cooling.machine.cooldown_until = Some(format_rfc3339(NOW + 600));
        assert!(matches!(
            host_eligibility(&cooling, &job, NOW),
            Eligibility::CoolingCapable { .. }
        ));
    }

    #[test]
    fn newer_non_ok_attempt_invalidates_capacity_but_keeps_last_known_profiles() {
        let ok = state::SnapshotOk {
            observed_at: format_rfc3339(NOW - 10),
            status: Some(f2_status()),
        };
        for reachability in ["asleep", "unreachable", "unknown", "error"] {
            let snapshot = state::Snapshot {
                last_ok: Some(ok.clone()),
                last_attempt: Some(state::SnapshotAttempt {
                    at: format_rfc3339(NOW - 5),
                    reachability: reachability.into(),
                    error: Some("not fresh".into()),
                }),
            };
            let view = status_view(&snapshot, NOW, 900);
            assert!(view.stale, "{reachability}");
            assert_eq!(view.free, None, "{reachability}");
            assert!(view.capacity_error.is_some(), "{reachability}");
            assert_eq!(view.max_jobs, Some(2), "{reachability}");
            assert_eq!(view.profiles.len(), 1, "{reachability}");
        }

        // An older non-ok observation is history, not evidence that the newer
        // successful status is stale.
        let snapshot = state::Snapshot {
            last_ok: Some(ok.clone()),
            last_attempt: Some(state::SnapshotAttempt {
                at: format_rfc3339(NOW - 20),
                reachability: "asleep".into(),
                error: Some("old sleep".into()),
            }),
        };
        let view = status_view(&snapshot, NOW, 900);
        assert!(!view.stale);
        assert_eq!(view.free, Some(2));

        // A newer ok attempt leaves the successful status current.
        let snapshot = state::Snapshot {
            last_ok: Some(ok),
            last_attempt: Some(state::SnapshotAttempt {
                at: format_rfc3339(NOW - 5),
                reachability: "ok".into(),
                error: None,
            }),
        };
        let view = status_view(&snapshot, NOW, 900);
        assert!(!view.stale);
        assert_eq!(view.free, Some(2));
    }

    #[test]
    fn cached_read_rechecks_node_and_machine_age() {
        let job = job(&["self-hosted", "linux"], "me/app");
        let profiles = vec![profile("alpha", "me/app", &["linux"])];

        let mut old_status = fresh_status(profiles.clone(), 1, 0);
        old_status.observed_at = Some(format_rfc3339(NOW - 1000));
        let mut snapshot = JobsSnapshot {
            hosts: vec![host("s1", MachineKind::Running, old_status)],
            ..JobsSnapshot::default()
        };
        refresh_cached_hosts(&mut snapshot, NOW, 900);
        assert!(snapshot.hosts[0].status.stale);
        assert_eq!(snapshot.hosts[0].status.free, None);
        assert_eq!(snapshot.hosts[0].status.profiles.len(), 1);
        assert_eq!(
            host_eligibility(&snapshot.hosts[0], &job, NOW),
            Eligibility::Stale
        );

        let mut old_machine = host(
            "s2",
            MachineKind::Running,
            fresh_status(profiles.clone(), 1, 0),
        );
        old_machine.machine.observed_at = format_rfc3339(NOW - 1000);
        let mut snapshot = JobsSnapshot {
            hosts: vec![old_machine],
            ..JobsSnapshot::default()
        };
        refresh_cached_hosts(&mut snapshot, NOW, 900);
        assert!(!snapshot.hosts[0].status.stale);
        assert_eq!(snapshot.hosts[0].status.free, None);
        assert!(snapshot.hosts[0]
            .status
            .capacity_error
            .as_deref()
            .unwrap()
            .contains("machine state observation is stale"));
        assert!(matches!(
            host_eligibility(&snapshot.hosts[0], &job, NOW),
            Eligibility::Unknown(message) if message.contains("machine state observation is stale")
        ));

        // Last-known asleep capability survives an old machine probe, but it
        // still never becomes free.
        let mut asleep = host("s3", MachineKind::Asleep, fresh_status(profiles, 1, 0));
        asleep.machine.observed_at = format_rfc3339(NOW - 1000);
        let mut snapshot = JobsSnapshot {
            hosts: vec![asleep],
            ..JobsSnapshot::default()
        };
        refresh_cached_hosts(&mut snapshot, NOW, 900);
        assert_eq!(
            host_eligibility(&snapshot.hosts[0], &job, NOW),
            Eligibility::AsleepCapable
        );
    }

    #[test]
    fn runner_names_map_by_exact_holder_then_unambiguous_prefix() {
        let runner_name = "alpha-20261130-120000";
        let mut snapshot = JobsSnapshot::default();
        let mut status = fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 1);
        status.holders.push(HolderView {
            profile: "alpha".into(),
            runner: runner_name.into(),
            state: "running".into(),
        });
        snapshot
            .hosts
            .push(host("s1", MachineKind::Running, status));
        let mut running = job(&["self-hosted"], "me/app");
        running.status = JobStatus::InProgress;
        running.runner_name = Some(runner_name.into());
        assert_eq!(
            map_running_job(&snapshot, &running),
            RunnerMatch::Host {
                host: "s1".into(),
                profile: "alpha".into()
            }
        );

        // Without a holder, the actual prefix pattern is enough when unique.
        snapshot.hosts[0].status.holders.clear();
        assert_eq!(
            map_running_job(&snapshot, &running),
            RunnerMatch::Host {
                host: "s1".into(),
                profile: "alpha".into()
            }
        );

        // Two profiles sharing the prefix are ambiguous, not a guess.
        snapshot.hosts.push(host(
            "s2",
            MachineKind::Running,
            fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 0),
        ));
        assert_eq!(map_running_job(&snapshot, &running), RunnerMatch::Ambiguous);

        running.runner_name = Some("alpha-20261330-120000".into());
        assert_eq!(map_running_job(&snapshot, &running), RunnerMatch::Unmapped);
    }

    #[test]
    fn machine_cooldown_is_only_cooling_when_verified_and_not_running() {
        let observed = format_rfc3339(NOW);
        let running = decode_machine(
            &json!({"id":"m1","state":"running","cooldownUntil":format_rfc3339(NOW + 600)}),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(running.kind, MachineKind::Running);

        let cooling = decode_machine(
            &json!({"id":"m1","state":"suspended","cooldownUntil":format_rfc3339(NOW + 600)}),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(cooling.kind, MachineKind::Cooling);

        let past = decode_machine(
            &json!({"id":"m1","state":"suspended","cooldownUntil":format_rfc3339(NOW - 1)}),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(past.kind, MachineKind::Asleep);

        // The controller refuses on an unreadable expiry, so it cannot be
        // treated as already passed.
        let invalid = decode_machine(
            &json!({"id":"m1","state":"suspended","cooldownUntil":"not a time"}),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(invalid.kind, MachineKind::Cooling);

        let reason_only = decode_machine(
            &json!({"id":"m1","state":"suspended","cooldownReason":"abuse_cpu"}),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(reason_only.kind, MachineKind::Cooling);

        // A nonempty reason blocks even when the published expiry is past.
        let reason_past = decode_machine(
            &json!({
                "id":"m1",
                "state":"suspended",
                "cooldownUntil":format_rfc3339(NOW - 1),
                "cooldownReason":"abuse_cpu"
            }),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(reason_past.kind, MachineKind::Cooling);

        // Running overrides all cooldown metadata.
        let running_reason = decode_machine(
            &json!({
                "id":"m1",
                "state":"running",
                "cooldownUntil":format_rfc3339(NOW - 1),
                "cooldownReason":"abuse_cpu"
            }),
            "m1",
            NOW,
            observed.clone(),
        );
        assert_eq!(running_reason.kind, MachineKind::Running);

        let mismatch = decode_machine(&json!({"id":"m2","state":"running"}), "m1", NOW, observed);
        assert_eq!(mismatch.kind, MachineKind::Unknown);
    }

    #[test]
    fn cooldown_expiry_is_displayed_only_while_it_is_in_the_future() {
        let job = job(&["self-hosted", "linux"], "me/app");
        let status = fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 0);
        let mut future = host("s1", MachineKind::Cooling, status.clone());
        future.machine.cooldown_until = Some(format_rfc3339(NOW + 600));
        future.machine.cooldown_reason = Some("abuse_cpu".into());
        assert_eq!(
            host_eligibility(&future, &job, NOW),
            Eligibility::CoolingCapable {
                until: Some(format_rfc3339(NOW + 600))
            }
        );
        assert!(
            describe_eligibility(&host_eligibility(&future, &job, NOW)).contains("cooling until")
        );

        let mut past = future.clone();
        past.machine.cooldown_until = Some(format_rfc3339(NOW - 1));
        assert_eq!(
            host_eligibility(&past, &job, NOW),
            Eligibility::CoolingCapable { until: None }
        );
        let text = describe_eligibility(&host_eligibility(&past, &job, NOW));
        assert!(text.contains("cooling"), "{text}");
        assert!(!text.contains("until"), "{text}");
    }

    #[test]
    fn missing_f2_status_fields_require_a_node_upgrade() {
        let legacy = json!({
            "slot_error": null,
            "slot_holders": [],
            "profiles": [{
                "name": "alpha",
                "service": {"active": "active", "enabled": true}
            }]
        });
        let view = parse_node_status(&legacy, Some(format_rfc3339(NOW)), false);
        assert!(view.upgrade_required);
        assert!(view.issues.iter().any(|issue| issue.contains("max_jobs")));
        assert!(view.issues.iter().any(|issue| issue.contains("repo")));

        let complete = json!({
            "max_jobs": 2,
            "slot_error": null,
            "slot_holders": [
                {"profile": "alpha", "runner": "alpha-1", "state": "running"},
                {"profile": "beta", "runner": "beta-1", "state": "exited"},
                {"profile": "gamma", "runner": "gamma-1", "state": "created"}
            ],
            "profiles": [{
                "name": "alpha",
                "repo": "me/app",
                "runner_name_prefix": "alpha",
                "labels": ["linux"],
                "managed_by": "fleet",
                "service": {"active": "active", "enabled": true},
                "admission": {"mode": 1, "delay_seconds": 60},
                "loop": {"state": "sleeping"}
            }]
        });
        let view = parse_node_status(&complete, Some(format_rfc3339(NOW)), false);
        assert!(!view.upgrade_required, "{:?}", view.issues);
        assert_eq!(view.max_jobs, Some(2));
        assert_eq!(view.occupied, Some(2));
        assert_eq!(view.free, Some(0));

        let mut unknown = complete.clone();
        unknown["slot_holders"][0]["state"] = json!("mystery");
        let view = parse_node_status(&unknown, Some(format_rfc3339(NOW)), false);
        assert_eq!(view.free, None);
        assert!(view.capacity_error.is_some());

        let view = parse_node_status(&complete, Some(format_rfc3339(NOW)), true);
        assert_eq!(view.free, None);
        assert!(view.capacity_error.is_some());
    }

    #[test]
    fn failed_or_skipped_polls_keep_previous_jobs_and_success_time() {
        let old = job(&["self-hosted"], "me/app");
        let mut view = GithubView {
            token_configured: true,
            jobs: vec![old.clone()],
            last_success_at: Some(format_rfc3339(NOW - 60)),
            ..GithubView::default()
        };
        assert!(!merge_poll_result(
            &mut view,
            Err("GitHub returned HTTP 500".into()),
            NOW
        ));
        assert_eq!(view.jobs, vec![old.clone()]);
        assert_eq!(view.last_success_at, Some(format_rfc3339(NOW - 60)));
        assert_eq!(view.last_error.as_deref(), Some("GitHub returned HTTP 500"));
        assert_eq!(view.error_at, Some(format_rfc3339(NOW)));

        assert!(!merge_poll_result(&mut view, Ok(None), NOW + 60));
        assert_eq!(view.jobs, vec![old.clone()]);
        assert_eq!(view.last_success_at, Some(format_rfc3339(NOW - 60)));

        // A complete successful empty scan is a real zero, not a failure.
        assert!(merge_poll_result(
            &mut view,
            Ok(Some(Vec::new())),
            NOW + 120
        ));
        assert!(view.jobs.is_empty());
        assert_eq!(view.last_success_at, Some(format_rfc3339(NOW + 120)));
        assert!(view.last_error.is_none());
    }

    #[test]
    fn snapshot_round_trips_compactly() {
        let dir = temp_dir("jobs-snapshot");
        let mut snapshot = JobsSnapshot {
            version: SNAPSHOT_VERSION,
            observed_at: format_rfc3339(NOW),
            github: GithubView {
                token_configured: true,
                jobs: vec![job(&["self-hosted"], "me/app")],
                last_success_at: Some(format_rfc3339(NOW)),
                ..GithubView::default()
            },
            hosts: vec![host(
                "s1",
                MachineKind::Running,
                fresh_status(vec![profile("alpha", "me/app", &["linux"])], 1, 0),
            )],
        };
        snapshot.hosts[0].status.holders.push(HolderView {
            profile: "alpha".into(),
            runner: "alpha-20261130-120000".into(),
            state: "running".into(),
        });
        write_snapshot(&dir, &snapshot).unwrap();
        let loaded = load_snapshot(&dir).unwrap().unwrap();
        assert_eq!(loaded.github.jobs.len(), 1);
        assert_eq!(loaded.hosts[0].status.free, Some(1));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{}-{tag}-{nanos}", env!("CARGO_PKG_NAME")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
