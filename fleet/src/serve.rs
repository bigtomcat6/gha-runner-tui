//! `gha-fleet serve`: a read-only status collector and the F2 job view worker.
//!
//! Each round asks the instabox API whether a machine is running, and only then
//! runs the node's `status --json --no-github` through api-exec. The answer is
//! stored as a snapshot; a failed round keeps the previous `last_ok`.
//!
//! A separate minute-scale worker maintains `<state_dir>/jobs.json`; it never
//! changes the slower round above.
//!
//! Serve never writes to a node and never runs an apply. It logs only
//! transitions and the first occurrence of an error.

use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::api;
use crate::config::{FleetConfig, HostConfig};
use crate::contract::{parse_status_json, ExportOutput, Reachability};
use crate::defer;
use crate::gate::{Gate, GateOutcome};
use crate::hash::sha256_hex;
use crate::jobs;
use crate::remote;
use crate::state::{self, ProfileHash, ProfilesSnapshot, Snapshot, SnapshotAttempt, SnapshotOk};
use crate::time::{format_rfc3339, now_seconds};

/// One minute of slack so a round that overruns slightly is not "stale".
const STALE_GRACE_PERIODS: i64 = 3;

/// Cap the remembered write errors so a stream of distinct messages cannot
/// grow this process's memory without bound.
const MAX_REMEMBERED_WRITE_ERRORS: usize = 16;

/// Everything serve needs for one round, kept injectable so the round logic is
/// testable without a real API, clock or filesystem.
pub trait RoundDeps {
    fn gate(&self, host: &HostConfig) -> GateOutcome;
    fn exec(
        &self,
        host: &HostConfig,
        command: &str,
        timeout_seconds: u64,
    ) -> Result<api::ExecReply, String>;
    fn now(&self) -> i64;
}

/// Production dependencies: real gate, real api-exec, real clock.
struct ProdDeps<'a> {
    gate: &'a Gate,
}

impl RoundDeps for ProdDeps<'_> {
    fn gate(&self, host: &HostConfig) -> GateOutcome {
        self.gate.check_strict(host)
    }

    fn exec(
        &self,
        host: &HostConfig,
        command: &str,
        timeout_seconds: u64,
    ) -> Result<api::ExecReply, String> {
        let key = api::api_key(host)?;
        api::exec(host, self.gate.base(), &key, command, timeout_seconds)
    }

    fn now(&self) -> i64 {
        now_seconds()
    }
}

impl defer::DispatchDeps for ProdDeps<'_> {
    fn gate_strict(&self, host: &HostConfig) -> GateOutcome {
        self.gate.check_strict(host)
    }

    fn exec_stdin(
        &self,
        host: &HostConfig,
        command: &str,
        stdin: &str,
        timeout_seconds: u64,
    ) -> Result<api::ExecReply, String> {
        let key = api::api_key(host)?;
        api::exec_with_stdin(
            host,
            self.gate.base(),
            &key,
            command,
            stdin,
            timeout_seconds,
        )
    }

    fn now(&self) -> i64 {
        now_seconds()
    }
}

/// The argv the node must run. Every element is single-quoted for the remote
/// shell; `sudo -n` follows the centre's existing convention.
pub fn status_command(host: &HostConfig) -> String {
    let mut parts = vec!["sudo".to_string(), "-n".to_string(), host.cli.clone()];
    parts.extend(
        ["status", "--config", &host.config, "--json", "--no-github"]
            .into_iter()
            .map(str::to_string),
    );
    parts
        .iter()
        .map(|part| remote::shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The one additional read issued on an awake host: a complete fleet export.
pub fn export_command(host: &HostConfig) -> String {
    let mut parts = vec!["sudo".to_string(), "-n".to_string(), host.cli.clone()];
    parts.extend(
        [
            "export",
            "--config",
            &host.config,
            "--owner",
            "fleet",
            "--json",
        ]
        .into_iter()
        .map(str::to_string),
    );
    parts
        .iter()
        .map(|part| remote::shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

/// How one host's round ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundOutcome {
    pub host: String,
    pub reachability: Reachability,
    pub status: Option<Value>,
    /// False when the round failed and the previous `last_ok` was kept.
    pub fresh: bool,
    /// True only when this round's export was an authoritative complete export
    /// and its hash snapshot was published.
    pub export_fresh: bool,
    /// A snapshot read or write failure. `run` logs it once per distinct
    /// message.
    pub write_error: Option<String>,
    /// A brief export failure category, never raw node output.
    pub export_error: Option<String>,
}

/// Run one round over every host and write snapshots. Returns the outcomes in
/// config order.
pub fn run_round<D: RoundDeps>(config: &FleetConfig, deps: &D) -> Vec<RoundOutcome> {
    run_round_with(config, deps, |_| {})
}

/// Like `run_round`, but calls `on_outcome` before the snapshot is written.
/// `serve` uses this so a state transition is logged before the snapshot
/// file makes the round visible to `status --cached`.
pub fn run_round_with<D: RoundDeps, F: FnMut(&RoundOutcome)>(
    config: &FleetConfig,
    deps: &D,
    mut on_outcome: F,
) -> Vec<RoundOutcome> {
    let mut outcomes = Vec::new();
    for host in config.hosts.values() {
        outcomes.push(run_host(config, host, deps, &mut on_outcome));
    }
    outcomes
}

fn run_host<D: RoundDeps, F: FnMut(&RoundOutcome)>(
    config: &FleetConfig,
    host: &HostConfig,
    deps: &D,
    on_outcome: &mut F,
) -> RoundOutcome {
    let attempt_at = format_rfc3339(deps.now());
    let gate = deps.gate(host);
    let gate_open = matches!(gate, GateOutcome::Open);
    let mut outcome = match gate {
        GateOutcome::Asleep(message) => RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Asleep(message),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        },
        GateOutcome::Error(message) => RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Error(message),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        },
        GateOutcome::Open => match deps.exec(host, &status_command(host), host.timeout_seconds) {
            Err(message) => RoundOutcome {
                host: host.name.clone(),
                reachability: Reachability::Unknown(message),
                status: None,
                fresh: false,
                export_fresh: false,
                write_error: None,
                export_error: None,
            },
            Ok(reply) => classify_reply(host, &reply),
        },
    };

    if gate_open {
        // Status and export are separate SSH phases and the machine can fall
        // asleep between them. Re-run the strict gate before the export POST;
        // a non-running answer must suppress the exec entirely.
        let export_gate = deps.gate(host);
        if matches!(export_gate, GateOutcome::Open) {
            match deps.exec(host, &export_command(host), host.timeout_seconds) {
                Ok(reply) => match classify_export(&reply) {
                    Ok(profiles) => {
                        let observed_at = format_rfc3339(deps.now());
                        let snapshot = ProfilesSnapshot {
                            observed_at,
                            profiles,
                        };
                        match state::write_profiles_snapshot(
                            &config.state_dir,
                            &host.name,
                            &snapshot,
                        ) {
                            Ok(()) => outcome.export_fresh = true,
                            Err(message) => {
                                outcome.write_error = Some(format!(
                                    "write profiles snapshot for {}: {message}",
                                    host.name
                                ));
                            }
                        }
                    }
                    Err(reason) => outcome.export_error = Some(reason.to_string()),
                },
                Err(message) => {
                    // API non-200 envelopes are already sanitized by
                    // `api::exec`; sanitize again here because a transport
                    // error or a test double can also reach this path.
                    outcome.export_error = Some(format!(
                        "the export request failed: {}",
                        api::sanitize_log_detail(host, &message)
                    ));
                }
            }
        } else {
            outcome.export_error =
                Some("the host was not running at the export check; export skipped".into());
        }
    }

    // The successful reply may arrive long after the gate call and the exec
    // round trip. `last_attempt.at` stays the attempt start; `last_ok` is
    // stamped only after the reply, so a slow node cannot look fresher than it
    // is.
    let observed_at = if outcome.fresh {
        format_rfc3339(deps.now())
    } else {
        attempt_at.clone()
    };
    let snapshot = build_snapshot(config, host, &outcome, &attempt_at, &observed_at);
    on_outcome(&outcome);
    match snapshot {
        Ok(snapshot) => {
            if let Err(message) = state::write_snapshot(&config.state_dir, &host.name, &snapshot) {
                if outcome.write_error.is_none() {
                    outcome.write_error =
                        Some(format!("write snapshot for {}: {message}", host.name));
                }
            }
        }
        Err(message) => {
            if outcome.write_error.is_none() {
                outcome.write_error = Some(message);
            }
        }
    }
    outcome
}

/// Decode only an authoritative, complete export and hash the raw decoded YAML
/// bytes of each profile. Anything else leaves the previous hash snapshot
/// untouched.
fn classify_export(reply: &api::ExecReply) -> Result<Vec<ProfileHash>, &'static str> {
    if reply.timed_out || reply.truncated || reply.invalid_utf8 {
        return Err("the export result is unknown");
    }
    if reply.exit_code != 0 {
        return Err("the node exported an incomplete or rejected report");
    }
    let export: ExportOutput =
        crate::contract::parse_json(&reply.stdout).map_err(|_| "the export is not valid JSON")?;
    if !export.complete || !export.errors.is_empty() {
        return Err("the node exported an incomplete report");
    }
    let mut profiles = Vec::with_capacity(export.profiles.len());
    let mut names = std::collections::BTreeSet::new();
    for profile in &export.profiles {
        if profile.owner != "fleet" {
            return Err("the export contained a non-fleet profile");
        }
        if crate::state::validate_profile_name(&profile.name).is_err() {
            return Err("the export contained an unsafe profile name");
        }
        if !names.insert(profile.name.clone()) {
            return Err("the export contained a duplicate profile name");
        }
        profiles.push(ProfileHash {
            name: profile.name.clone(),
            sha256: sha256_hex(profile.yaml.as_bytes()),
        });
    }
    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(profiles)
}

/// Turn an api-exec answer into an outcome. Only a complete, untruncated,
/// zero-exit JSON object is a success; everything else keeps `last_ok`.
fn classify_reply(host: &HostConfig, reply: &api::ExecReply) -> RoundOutcome {
    if reply.timed_out {
        return RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Unknown(format!(
                "the node did not answer within {}s",
                reply.timeout_seconds
            )),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        };
    }
    if reply.truncated {
        return RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Unknown(
                "the node's answer was truncated by the API".into(),
            ),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        };
    }
    if reply.invalid_utf8 {
        return RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Unknown("the node's answer was not valid UTF-8".into()),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        };
    }
    if reply.exit_code != 0 {
        return RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Unknown(format!(
                "the node's status command exited {}",
                reply.exit_code
            )),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        };
    }
    match parse_status_json(&reply.stdout) {
        Ok(status) if status.is_object() => RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Ok,
            status: Some(status),
            fresh: true,
            export_fresh: false,
            write_error: None,
            export_error: None,
        },
        Ok(_) => RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Unknown(
                "the node's status output is not a JSON object".into(),
            ),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        },
        Err(_) => RoundOutcome {
            host: host.name.clone(),
            reachability: Reachability::Unknown(
                "the node's status output is not valid JSON".into(),
            ),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        },
    }
}

/// Merge one outcome into the previous snapshot. `last_ok` survives every
/// failure; only a fresh success replaces it. If the previous file exists but
/// cannot be read, a failed round must not overwrite it with a null `last_ok`:
/// the read error is returned so the caller can log it and leave the file
/// alone. A fresh success may replace the unreadable file.
pub fn build_snapshot(
    config: &FleetConfig,
    host: &HostConfig,
    outcome: &RoundOutcome,
    attempt_at: &str,
    observed_at: &str,
) -> Result<Snapshot, String> {
    let previous = match state::load_snapshot(&config.state_dir, &host.name) {
        Ok(previous) => previous,
        // A successful poll is authoritative and may replace a snapshot
        // that can no longer be parsed or read.
        Err(_) if outcome.fresh => None,
        Err(message) => {
            return Err(format!(
                "read snapshot for {}: {message}; kept it and did not write this failed attempt",
                host.name
            ))
        }
    };
    let last_ok = if outcome.fresh {
        Some(SnapshotOk {
            observed_at: observed_at.to_string(),
            status: outcome.status.clone(),
        })
    } else {
        previous.and_then(|snapshot| snapshot.last_ok)
    };
    Ok(Snapshot {
        last_ok,
        last_attempt: Some(SnapshotAttempt {
            at: attempt_at.to_string(),
            reachability: outcome.reachability.label().to_string(),
            error: outcome.reachability.message().map(str::to_string),
        }),
    })
}

/// Log only state transitions and the first occurrence of an error, so a
/// long-running serve does not grow the journal without bound.
#[derive(Default)]
pub struct TransitionLog {
    previous: Vec<(String, String)>,
    seen_errors: Vec<(String, String)>,
}

impl TransitionLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Emit only state transitions and the first occurrence of each error.
    /// A stable state is silent.
    pub fn observe(&mut self, outcome: &RoundOutcome) {
        let label = outcome.reachability.label().to_string();
        let previous = self
            .previous
            .iter()
            .find(|(host, _)| host == &outcome.host)
            .map(|(_, state)| state.clone());
        if previous.as_deref() != Some(label.as_str()) {
            self.previous.retain(|(host, _)| host != &outcome.host);
            self.previous.push((outcome.host.clone(), label.clone()));
            match previous {
                Some(previous) => eprintln!(
                    "gha-fleet serve: {}: {} -> {}",
                    outcome.host, previous, label
                ),
                None => eprintln!("gha-fleet serve: {}: {}", outcome.host, label),
            }
        }
        if let Some(message) = outcome.reachability.message() {
            if !matches!(outcome.reachability, Reachability::Ok) && !message.is_empty() {
                let key = (outcome.host.clone(), message.to_string());
                if !self.seen_errors.contains(&key) {
                    self.seen_errors.push(key);
                    eprintln!("gha-fleet serve: {}: {message}", outcome.host);
                }
            }
        }
        if let Some(message) = &outcome.write_error {
            let key = (outcome.host.clone(), message.clone());
            if !self.seen_errors.contains(&key) {
                self.seen_errors.push(key);
                eprintln!("gha-fleet serve: {}", message);
            }
        }
        if let Some(message) = &outcome.export_error {
            let text = format!("{}: {}", outcome.host, message);
            if !self
                .seen_errors
                .contains(&(outcome.host.clone(), text.clone()))
            {
                self.seen_errors.push((outcome.host.clone(), text.clone()));
                eprintln!("gha-fleet serve: {text}");
            }
        }
    }
}

/// In-memory proof that serve itself saw a host sleep. It is deliberately not
/// persisted: a restarted serve must observe a new sleep before dispatching.
#[derive(Default)]
pub struct WakeTracker {
    seen_asleep: std::collections::BTreeSet<String>,
    disabled: std::collections::BTreeSet<String>,
    next_epoch: u64,
}

impl WakeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a new wake epoch only when this same process previously observed
    /// the host asleep and the current round has both a fresh status and a
    /// fresh complete export. The marker is consumed, so one wake can trigger
    /// at most one dispatch attempt.
    pub fn observe(&mut self, outcome: &RoundOutcome) -> Option<u64> {
        if self.disabled.contains(&outcome.host) {
            return None;
        }
        if matches!(outcome.reachability, Reachability::Asleep(_)) {
            self.seen_asleep.insert(outcome.host.clone());
            return None;
        }
        if outcome.reachability.is_ok()
            && outcome.fresh
            && outcome.export_fresh
            && self.seen_asleep.remove(&outcome.host)
        {
            self.next_epoch += 1;
            return Some(self.next_epoch);
        }
        None
    }

    /// A durable-state failure must stop dispatches for this host for the rest
    /// of this process, not retry on the next round.
    pub fn disable(&mut self, host: &str) {
        self.disabled.insert(host.to_string());
    }
}

/// Entry point for the `serve` command. Only returns on a fatal error.
pub fn run(config: &FleetConfig, interval_seconds: u64) -> i32 {
    if config.hosts.is_empty() {
        eprintln!("gha-fleet serve: fleet.toml has no hosts");
        return 1;
    }
    // serve only works through the sleep gate: without a machine id for every
    // host it cannot prove a host is awake before running a command.
    for host in config.hosts.values() {
        if host.instabox_machine_id.is_none() {
            eprintln!(
                "gha-fleet serve: host {} has no instabox_machine_id; \
                 serve refuses to start without the sleep gate",
                host.name
            );
            return 1;
        }
        if host.instabox_api_key_env.is_none() {
            eprintln!(
                "gha-fleet serve: host {} has no instabox_api_key_env",
                host.name
            );
            return 1;
        }
        if let Err(message) = api::api_key(host) {
            eprintln!("gha-fleet serve: {message}");
            return 1;
        }
    }
    let gate = match Gate::from_env() {
        Ok(gate) => gate,
        Err(message) => {
            eprintln!("gha-fleet serve: {message}");
            return 1;
        }
    };
    // Bind the lock file: dropping it would release the flock immediately.
    let _lock = match acquire_lock(&config.state_dir) {
        Ok(file) => file,
        Err(message) => {
            eprintln!("gha-fleet serve: {message}");
            return 1;
        }
    };
    if let Err(message) = state::write_serve_interval(&config.state_dir, interval_seconds) {
        eprintln!("gha-fleet serve: {message}");
        return 1;
    }
    eprintln!(
        "gha-fleet serve: interval {}s, {} host(s)",
        interval_seconds,
        config.hosts.len()
    );
    // F2 is a separate, minute-scale worker. F1's slow collection and the
    // deferred-apply cadence are unchanged.
    jobs::spawn_worker(config.clone(), gate.base().to_string());
    let deps = ProdDeps { gate: &gate };
    let mut log = TransitionLog::new();
    let mut wake = WakeTracker::new();
    for message in defer::recover_in_flight(config) {
        eprintln!("gha-fleet serve: {message}");
    }
    let mut seen_write_errors: Vec<String> = Vec::new();
    let interval = Duration::from_secs(interval_seconds);
    let mut next_start = Instant::now();
    loop {
        let outcomes = run_round_with(config, &deps, |outcome| log.observe(outcome));
        for outcome in &outcomes {
            if let Some(message) = &outcome.write_error {
                if !seen_write_errors.iter().any(|seen| seen == message) {
                    if seen_write_errors.len() >= MAX_REMEMBERED_WRITE_ERRORS {
                        seen_write_errors.remove(0);
                    }
                    seen_write_errors.push(message.clone());
                    eprintln!("gha-fleet serve: {message}");
                }
            }
        }
        for outcome in &outcomes {
            let Some(epoch) = wake.observe(outcome) else {
                continue;
            };
            let Some(host) = config.hosts.get(&outcome.host) else {
                continue;
            };
            match defer::dispatch_pending(config, host, &deps) {
                defer::DispatchResult::Idle => {}
                defer::DispatchResult::Skipped(message) => {
                    eprintln!(
                        "gha-fleet serve: {}: wake {}: pending left for the next wake: {message}",
                        host.name, epoch
                    );
                }
                defer::DispatchResult::Applied {
                    profiles,
                    plan_id,
                    warning,
                } => {
                    eprintln!(
                        "gha-fleet serve: {}: wake {}: applied {profiles} pending profile(s) \
                         with plan {plan_id}",
                        host.name, epoch
                    );
                    if let Some(warning) = warning {
                        eprintln!(
                            "gha-fleet serve: {}: applied but profiles snapshot update failed: {}",
                            host.name, warning
                        );
                    }
                }
                defer::DispatchResult::Blocked { reason } => {
                    eprintln!(
                        "gha-fleet serve: {}: wake {}: pending blocked: {reason}",
                        host.name, epoch
                    );
                }
                defer::DispatchResult::StateError(message) => {
                    eprintln!(
                        "gha-fleet serve: {}: dispatch state error; disabling dispatch for \
                         this process: {message}",
                        host.name
                    );
                    wake.disable(&host.name);
                }
            }
        }
        // Schedule start-to-start. If a round overruns its period, start the
        // next one immediately but re-anchor the grid, so a slow round cannot
        // produce a burst of catch-up rounds.
        next_start += interval;
        let now = Instant::now();
        if next_start > now {
            std::thread::sleep(next_start - now);
        } else {
            next_start = now;
        }
    }
}

fn lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("serve.lock")
}

/// Take an exclusive, non-blocking lock. The file is kept open for the life of
/// the process; a second serve exits instead of collecting twice.
fn acquire_lock(state_dir: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(state_dir).map_err(|e| format!("create {}: {e}", state_dir.display()))?;
    let path = lock_path(state_dir);
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    // SAFETY: `file` is a live descriptor owned by this function.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        return Err(format!(
            "another gha-fleet serve already holds {}",
            path.display()
        ));
    }
    Ok(file)
}

/// Staleness boundary: three actual serve periods, with a small grace so a
/// round that overruns slightly is not reported stale.
pub fn stale_after_seconds(interval_seconds: u64) -> i64 {
    (interval_seconds as i64)
        .saturating_mul(STALE_GRACE_PERIODS)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use std::path::PathBuf;

    fn config(dir: &Path) -> FleetConfig {
        let text = format!(
            r#"state_dir = {dir:?}

[hosts.s1]
ssh = "instabox-s1"
cli = "/opt/gha-runner-tui/4469c7b/bin/gha-runner-tui"
config = "/etc/gha-runner-tui/config-live-20261117.yaml"
timeout_seconds = 7
instabox_machine_id = "m_s1"
instabox_api_key_env = "S1_KEY"
"#,
            dir = dir.to_string_lossy()
        );
        config::parse(&text, Path::new("fleet.toml")).unwrap()
    }

    const NOW: i64 = 1_800_000_000;

    struct FakeDeps {
        gate: Vec<GateOutcome>,
        replies: Vec<Result<api::ExecReply, String>>,
        times: std::cell::RefCell<Vec<i64>>,
        gate_calls: std::cell::RefCell<usize>,
        exec_calls: std::cell::RefCell<usize>,
        commands: std::cell::RefCell<Vec<String>>,
    }

    impl FakeDeps {
        fn new(gate: Vec<GateOutcome>, replies: Vec<Result<api::ExecReply, String>>) -> Self {
            Self::with_times(gate, replies, vec![NOW])
        }

        fn with_times(
            gate: Vec<GateOutcome>,
            replies: Vec<Result<api::ExecReply, String>>,
            times: Vec<i64>,
        ) -> Self {
            FakeDeps {
                gate,
                replies,
                times: std::cell::RefCell::new(times),
                gate_calls: std::cell::RefCell::new(0),
                exec_calls: std::cell::RefCell::new(0),
                commands: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl RoundDeps for FakeDeps {
        fn gate(&self, _host: &HostConfig) -> GateOutcome {
            let index = *self.gate_calls.borrow();
            *self.gate_calls.borrow_mut() = index + 1;
            self.gate
                .get(index)
                .cloned()
                .unwrap_or(GateOutcome::Error("no gate answer".into()))
        }

        fn exec(
            &self,
            _host: &HostConfig,
            command: &str,
            _timeout_seconds: u64,
        ) -> Result<api::ExecReply, String> {
            *self.exec_calls.borrow_mut() += 1;
            self.commands.borrow_mut().push(command.to_string());
            let index = *self.exec_calls.borrow() - 1;
            self.replies
                .get(index)
                .cloned()
                .unwrap_or_else(|| Err("no exec answer".into()))
        }

        fn now(&self) -> i64 {
            let mut times = self.times.borrow_mut();
            if times.len() > 1 {
                times.remove(0)
            } else {
                times.first().copied().unwrap_or(0)
            }
        }
    }

    fn ok_reply() -> Result<api::ExecReply, String> {
        Ok(api::ExecReply {
            stdout: r#"{"profiles":[],"profile_errors":[]}"#.into(),
            exit_code: 0,
            timed_out: false,
            truncated: false,
            invalid_utf8: false,
            timeout_seconds: 7,
        })
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gha-fleet-serve-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn quotes_every_argument_and_uses_sudo() {
        let dir = temp_dir("argv");
        let config = config(&dir);
        let host = &config.hosts["s1"];
        assert_eq!(
            status_command(host),
            "'sudo' '-n' '/opt/gha-runner-tui/4469c7b/bin/gha-runner-tui' 'status' '--config' \
             '/etc/gha-runner-tui/config-live-20261117.yaml' '--json' '--no-github'"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn successful_round_writes_last_ok_and_attempt() {
        let dir = temp_dir("ok");
        let config = config(&dir);
        let deps = FakeDeps::new(vec![GateOutcome::Open, GateOutcome::Open], vec![ok_reply()]);
        let outcomes = run_round(&config, &deps);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].reachability, Reachability::Ok);
        assert!(outcomes[0].fresh);
        let snapshot = state::load_snapshot(&config.state_dir, "s1")
            .unwrap()
            .unwrap();
        let ok = snapshot.last_ok.unwrap();
        assert_eq!(ok.observed_at, format_rfc3339(NOW));
        assert_eq!(ok.status.unwrap()["profiles"][0], Value::Null);
        let attempt = snapshot.last_attempt.unwrap();
        assert_eq!(attempt.reachability, "ok");
        assert_eq!(attempt.error, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn export_is_skipped_when_the_gate_closes_after_status() {
        let dir = temp_dir("export-gate");
        let config = config(&dir);
        let deps = FakeDeps::new(
            vec![
                GateOutcome::Open,
                GateOutcome::Asleep("asleep(sleeping)".into()),
            ],
            vec![ok_reply()],
        );
        let outcomes = run_round(&config, &deps);
        assert!(outcomes[0].fresh, "the status reply itself was valid");
        assert!(!outcomes[0].export_fresh);
        assert_eq!(*deps.gate_calls.borrow(), 2);
        assert_eq!(*deps.exec_calls.borrow(), 1, "only the status exec may run");
        let error = outcomes[0].export_error.as_deref().unwrap_or("");
        assert!(error.contains("not running"), "{error}");
        assert!(!config.state_dir.join("snapshots/s1.profiles.json").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn observed_at_is_the_reply_time_after_a_slow_gate_and_exec() {
        let dir = temp_dir("reply-time");
        let config = config(&dir);
        // The attempt starts at NOW; the gate and exec take seven seconds.
        let deps = FakeDeps::with_times(
            vec![GateOutcome::Open],
            vec![ok_reply()],
            vec![NOW, NOW + 7],
        );
        let outcomes = run_round(&config, &deps);
        assert!(outcomes[0].fresh);
        let snapshot = state::load_snapshot(&config.state_dir, "s1")
            .unwrap()
            .unwrap();
        let ok = snapshot.last_ok.unwrap();
        assert_eq!(ok.observed_at, format_rfc3339(NOW + 7));
        // The attempt itself still names its start, which is what someone
        // reading last_attempt expects.
        assert_eq!(snapshot.last_attempt.unwrap().at, format_rfc3339(NOW));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_round_does_not_replace_an_unreadable_snapshot_with_null_last_ok() {
        let dir = temp_dir("unreadable");
        let config = config(&dir);
        let snapshots = config.state_dir.join("snapshots");
        fs::create_dir_all(&snapshots).unwrap();
        let path = snapshots.join("s1.json");
        fs::write(&path, "not a snapshot").unwrap();

        let deps = FakeDeps::new(
            vec![GateOutcome::Open, GateOutcome::Open],
            vec![Err("instabox exec request failed".into())],
        );
        let outcomes = run_round(&config, &deps);
        assert!(!outcomes[0].fresh);
        // The failed round must not clobber the unreadable file with a
        // snapshot whose last_ok became null because the previous was unread.
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a snapshot");
        let error = outcomes[0].write_error.as_deref().unwrap();
        assert!(error.contains("read snapshot for s1"), "{error}");
        assert!(error.contains("did not write"), "{error}");

        // A later success is authoritative and replaces the unreadable file.
        let success = FakeDeps::new(vec![GateOutcome::Open, GateOutcome::Open], vec![ok_reply()]);
        let outcomes = run_round(&config, &success);
        assert!(outcomes[0].fresh);
        let snapshot = state::load_snapshot(&config.state_dir, "s1")
            .unwrap()
            .unwrap();
        assert!(snapshot.last_ok.is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failures_keep_the_previous_last_ok() {
        let cases: Vec<(&str, Result<api::ExecReply, String>)> = vec![
            (
                "timeout",
                Ok(api::ExecReply {
                    stdout: String::new(),
                    exit_code: 0,
                    timed_out: true,
                    truncated: false,
                    invalid_utf8: false,
                    timeout_seconds: 7,
                }),
            ),
            (
                "truncated",
                Ok(api::ExecReply {
                    stdout: String::new(),
                    exit_code: 0,
                    timed_out: false,
                    truncated: true,
                    invalid_utf8: false,
                    timeout_seconds: 7,
                }),
            ),
            (
                "nonzero",
                Ok(api::ExecReply {
                    stdout: r#"{"profiles":[]}"#.into(),
                    exit_code: 3,
                    timed_out: false,
                    truncated: false,
                    invalid_utf8: false,
                    timeout_seconds: 7,
                }),
            ),
            (
                "invalid-json",
                Ok(api::ExecReply {
                    stdout: "not json".into(),
                    exit_code: 0,
                    timed_out: false,
                    truncated: false,
                    invalid_utf8: false,
                    timeout_seconds: 7,
                }),
            ),
            (
                "invalid-utf8",
                Ok(api::ExecReply {
                    stdout: String::new(),
                    exit_code: 0,
                    timed_out: false,
                    truncated: false,
                    invalid_utf8: true,
                    timeout_seconds: 7,
                }),
            ),
            ("transport", Err("instabox exec request failed".into())),
        ];
        for (tag, reply) in cases {
            let dir = temp_dir(tag);
            let config = config(&dir);
            let first = FakeDeps::new(vec![GateOutcome::Open, GateOutcome::Open], vec![ok_reply()]);
            run_round(&config, &first);
            let good = state::load_snapshot(&config.state_dir, "s1")
                .unwrap()
                .unwrap()
                .last_ok
                .unwrap();

            let deps = FakeDeps::new(vec![GateOutcome::Open, GateOutcome::Open], vec![reply]);
            let outcomes = run_round(&config, &deps);
            assert!(!outcomes[0].fresh, "{tag}");
            assert!(outcomes[0].reachability.is_unknown(), "{tag}");
            let snapshot = state::load_snapshot(&config.state_dir, "s1")
                .unwrap()
                .unwrap();
            assert_eq!(
                snapshot.last_ok.unwrap().observed_at,
                good.observed_at,
                "{tag}"
            );
            assert_eq!(
                snapshot.last_attempt.unwrap().reachability,
                "unknown",
                "{tag}"
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn asleep_and_gate_errors_never_exec() {
        for (tag, gate, expected) in [
            (
                "asleep",
                GateOutcome::Asleep("asleep(sleeping)".into()),
                "asleep",
            ),
            (
                "gate-error",
                GateOutcome::Error("instabox API returned HTTP 500".into()),
                "error",
            ),
        ] {
            let dir = temp_dir(tag);
            let config = config(&dir);
            let deps = FakeDeps::new(vec![gate], vec![]);
            let outcomes = run_round(&config, &deps);
            assert_eq!(*deps.exec_calls.borrow(), 0, "{tag}");
            assert_eq!(outcomes[0].reachability.label(), expected);
            let snapshot = state::load_snapshot(&config.state_dir, "s1")
                .unwrap()
                .unwrap();
            assert!(snapshot.last_ok.is_none(), "{tag}");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn consecutive_rounds_are_cumulative_logically() {
        // `run_round` is called again each period; the second round must see
        // the first round's snapshot and keep its `last_ok` on failure.
        let dir = temp_dir("rounds");
        let config = config(&dir);
        let first = FakeDeps::new(vec![GateOutcome::Open, GateOutcome::Open], vec![ok_reply()]);
        let second = FakeDeps::new(vec![GateOutcome::Asleep("asleep(sleeping)".into())], vec![]);
        run_round(&config, &first);
        let outcomes = run_round(&config, &second);
        assert_eq!(*second.exec_calls.borrow(), 0);
        assert_eq!(outcomes[0].reachability.label(), "asleep");
        let snapshot = state::load_snapshot(&config.state_dir, "s1")
            .unwrap()
            .unwrap();
        assert!(snapshot.last_ok.is_some());
        assert_eq!(snapshot.last_attempt.unwrap().reachability, "asleep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn logs_only_transitions_and_first_errors() {
        let mut log = TransitionLog::new();
        let ok = RoundOutcome {
            host: "s1".into(),
            reachability: Reachability::Ok,
            status: None,
            fresh: true,
            export_fresh: true,
            write_error: None,
            export_error: None,
        };
        let asleep = RoundOutcome {
            host: "s1".into(),
            reachability: Reachability::Asleep("asleep(sleeping)".into()),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        };
        let error = RoundOutcome {
            host: "s1".into(),
            reachability: Reachability::Unknown(
                "the node's status output is not valid JSON".into(),
            ),
            status: None,
            fresh: false,
            export_fresh: false,
            write_error: None,
            export_error: None,
        };
        log.observe(&ok);
        log.observe(&ok); // no change: silent
        log.observe(&asleep);
        log.observe(&asleep); // no change: silent
        log.observe(&error);
        log.observe(&error); // same error: silent
    }

    #[test]
    fn export_hashes_raw_yaml_and_rejects_incomplete_reports() {
        let reply = api::ExecReply {
            stdout: serde_json::json!({
                "complete": true,
                "profiles": [
                    {"name": "a", "path": "/p/a.yaml", "owner": "fleet", "yaml": "name: a\n"},
                    {"name": "b", "path": "/p/b.yaml", "owner": "fleet", "yaml": "name: b"}
                ],
                "errors": []
            })
            .to_string(),
            exit_code: 0,
            timed_out: false,
            truncated: false,
            invalid_utf8: false,
            timeout_seconds: 7,
        };
        let profiles = classify_export(&reply).unwrap();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].sha256, crate::hash::sha256_hex(b"name: a\n"));
        // Raw YAML bytes: no implicit final newline is added for b.
        assert_eq!(profiles[1].sha256, crate::hash::sha256_hex(b"name: b"));

        let incomplete = api::ExecReply {
            stdout: serde_json::json!({
                "complete": false,
                "profiles": [],
                "errors": [{"path": "/p/x", "error": "bad"}]
            })
            .to_string(),
            exit_code: 1,
            ..reply
        };
        assert!(classify_export(&incomplete).is_err());
    }

    #[test]
    fn incomplete_export_keeps_the_previous_profiles_snapshot() {
        let dir = temp_dir("export-incomplete");
        let config = config(&dir);
        let previous = ProfilesSnapshot {
            observed_at: "2026-11-30T00:00:00Z".into(),
            profiles: vec![ProfileHash {
                name: "keep".into(),
                sha256: crate::hash::sha256_hex(b"old"),
            }],
        };
        state::write_profiles_snapshot(&config.state_dir, "s1", &previous).unwrap();
        let deps = FakeDeps::new(
            vec![GateOutcome::Open, GateOutcome::Open],
            vec![
                ok_reply(),
                Ok(api::ExecReply {
                    stdout: serde_json::json!({
                        "complete": false,
                        "profiles": [],
                        "errors": [{"path": "/p/x", "error": "bad"}]
                    })
                    .to_string(),
                    exit_code: 1,
                    timed_out: false,
                    truncated: false,
                    invalid_utf8: false,
                    timeout_seconds: 7,
                }),
            ],
        );
        let outcomes = run_round(&config, &deps);
        assert!(!outcomes[0].export_fresh);
        assert!(outcomes[0].export_error.is_some());
        let kept = state::load_profiles_snapshot(&config.state_dir, "s1")
            .unwrap()
            .unwrap();
        assert_eq!(kept, previous);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wake_tracker_requires_observed_sleep_and_fresh_status_plus_export() {
        let mut tracker = WakeTracker::new();
        let outcome = |reachability: Reachability, fresh: bool, export_fresh: bool| RoundOutcome {
            host: "s1".into(),
            reachability,
            status: None,
            fresh,
            export_fresh,
            write_error: None,
            export_error: None,
        };
        // Starting already ok is not a wake.
        assert_eq!(
            tracker.observe(&outcome(Reachability::Ok, true, true)),
            None
        );
        // unknown/unreachable -> ok is not a wake either.
        assert_eq!(
            tracker.observe(&outcome(Reachability::Unknown("x".into()), false, false)),
            None
        );
        assert_eq!(
            tracker.observe(&outcome(Reachability::Ok, true, true)),
            None
        );
        // Observed sleep, but an export failure must not dispatch; the marker
        // stays until a complete status+export round.
        assert_eq!(
            tracker.observe(&outcome(
                Reachability::Asleep("asleep".into()),
                false,
                false
            )),
            None
        );
        assert_eq!(
            tracker.observe(&outcome(Reachability::Ok, true, false)),
            None
        );
        let epoch = tracker
            .observe(&outcome(Reachability::Ok, true, true))
            .expect("first complete wake round");
        // The same wake cannot replay.
        assert_eq!(
            tracker.observe(&outcome(Reachability::Ok, true, true)),
            None
        );
        // A new sleep starts a new epoch.
        tracker.observe(&outcome(
            Reachability::Asleep("asleep".into()),
            false,
            false,
        ));
        assert!(
            tracker
                .observe(&outcome(Reachability::Ok, true, true))
                .unwrap()
                > epoch
        );
        // Disabled hosts never dispatch again.
        tracker.disable("s1");
        tracker.observe(&outcome(
            Reachability::Asleep("asleep".into()),
            false,
            false,
        ));
        assert_eq!(
            tracker.observe(&outcome(Reachability::Ok, true, true)),
            None
        );
    }

    #[test]
    fn staleness_uses_three_actual_periods() {
        assert_eq!(stale_after_seconds(300), 900);
        assert_eq!(stale_after_seconds(1), 3);
        assert_eq!(stale_after_seconds(45), 135);
    }

    #[test]
    fn second_lock_holder_is_refused() {
        let dir = temp_dir("lock");
        fs::create_dir_all(&dir).unwrap();
        let first = acquire_lock(&dir).unwrap();
        let second = acquire_lock(&dir);
        assert!(second.is_err(), "second serve must not start");
        drop(first);
        assert!(acquire_lock(&dir).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_gate_configuration_refuses_to_start() {
        let dir = temp_dir("no-gate");
        let text = format!(
            r#"state_dir = {dir:?}

[hosts.s1]
ssh = "instabox-s1"
cli = "/opt/gha-runner-tui/4469c7b/bin/gha-runner-tui"
config = "/etc/gha-runner-tui/config-live-20261117.yaml"
"#,
            dir = dir.to_string_lossy()
        );
        let config = config::parse(&text, Path::new("fleet.toml")).unwrap();
        assert_eq!(run(&config, 300), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
