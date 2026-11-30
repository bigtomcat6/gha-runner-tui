//! Deferred apply: center-side pending state, gate reports and bundle dispatch.
//!
//! The center treats a submission from the Mac as untrusted input. It validates
//! the claimed profile/document/digest correspondence before storing anything,
//! keeps one atomically replaced file per host, and only dispatches after it has
//! personally observed the same host go asleep and then wake.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::api;
use crate::bundle::{canonical_document, MAX_BUNDLE_BYTES};
use crate::config::{FleetConfig, HostConfig};
use crate::contract::{is_rejected, parse_json, PlanOutput};
use crate::gate::GateOutcome;
use crate::hash::{is_absent_or_sha256, is_sha256, sha256_hex, ABSENT_SHA};
use crate::remote;
use crate::state::{self, ProfileHash, ProfilesSnapshot};
use crate::time::format_rfc3339;

pub const PENDING_VERSION: u32 = 1;
pub const MAX_SUBMIT_STDIN_BYTES: usize = 1024 * 1024;
pub const MIN_DIRECT_RUN_REMAINING_SECONDS: i64 = 20 * 60;
pub const CENTER_WRAPPER: &str = "/usr/local/bin/gha-fleet";

/// A host's pending changes. `Profiles` is empty only for `Applied`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingFile {
    pub version: u32,
    pub host: String,
    pub status: PendingStatus,
    pub commit: String,
    pub submitted_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub create_only: bool,
    #[serde(default)]
    pub profiles: Vec<PendingProfile>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub last_attempt_at: Option<String>,
    #[serde(default)]
    pub last_applied_at: Option<String>,
    #[serde(default)]
    pub last_apply: Option<LastApply>,
    #[serde(default)]
    pub in_flight: Option<InFlight>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingStatus {
    Pending,
    Blocked,
    InFlight,
    Applied,
}

impl PendingStatus {
    pub fn label(self) -> &'static str {
        match self {
            PendingStatus::Pending => "pending",
            PendingStatus::Blocked => "blocked",
            PendingStatus::InFlight => "in_flight",
            PendingStatus::Applied => "applied",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingProfile {
    pub name: String,
    /// Canonical document bytes, including the final newline.
    pub yaml: String,
    pub action: String,
    pub original_sha: String,
    pub new_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastApply {
    pub at: String,
    pub plan_id: String,
    pub profiles: Vec<AppliedProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedProfile {
    pub name: String,
    pub action: String,
    pub new_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InFlight {
    pub at: String,
    pub plan_id: String,
    pub profiles: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitPayload {
    pub host: String,
    pub commit: String,
    pub create_only: bool,
    pub profiles: Vec<SubmitProfile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitProfile {
    pub name: String,
    pub yaml: String,
    pub action: String,
    pub original_sha: String,
    pub new_sha: String,
}

/// One host's gate answer. `snapshot` carries hashes only; it never contains
/// profile YAML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateReport {
    pub host: String,
    pub state: String,
    pub run_remaining_seconds: Option<i64>,
    #[serde(default)]
    pub snapshot: Option<ProfilesSnapshot>,
    #[serde(default)]
    pub log_error: Option<String>,
}

impl GateReport {
    pub fn is_fresh_running(&self) -> bool {
        self.state == "running"
            && self
                .run_remaining_seconds
                .map(|remaining| remaining >= MIN_DIRECT_RUN_REMAINING_SECONDS)
                .unwrap_or(false)
    }
}

pub fn pending_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("pending")
}

pub fn pending_path(state_dir: &Path, host: &str) -> PathBuf {
    pending_dir(state_dir).join(format!("{host}.json"))
}

fn pending_lock_path(state_dir: &Path, host: &str) -> PathBuf {
    pending_dir(state_dir).join(format!("{host}.lock"))
}

pub fn load_pending(state_dir: &Path, host: &str) -> Result<Option<PendingFile>, String> {
    let path = pending_path(state_dir, host);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let pending: PendingFile =
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    validate_pending_file(&pending, host)?;
    Ok(Some(pending))
}

pub fn save_pending(state_dir: &Path, pending: &PendingFile) -> Result<(), String> {
    state::write_json_atomic(
        &pending_dir(state_dir),
        &format!("{}.json", pending.host),
        pending,
    )
}

pub fn remove_pending(state_dir: &Path, host: &str) -> Result<(), String> {
    let path = pending_path(state_dir, host);
    match fs::remove_file(&path) {
        Ok(()) => {
            if let Ok(dir) = fs::File::open(pending_dir(state_dir)) {
                let _ = dir.sync_all();
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", path.display())),
    }
}

/// An exclusive, non-blocking per-host lock. Submit, drop and dispatch all take
/// this lock, so a pending file cannot be read-merge-written concurrently.
pub struct HostLock {
    _file: fs::File,
}

pub fn lock_host(state_dir: &Path, host: &str) -> Result<HostLock, String> {
    let dir = pending_dir(state_dir);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = pending_lock_path(state_dir, host);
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
        return Err(format!("pending state for host {host} is busy"));
    }
    Ok(HostLock { _file: file })
}

fn validate_pending_file(pending: &PendingFile, host: &str) -> Result<(), String> {
    if pending.version != PENDING_VERSION {
        return Err(format!(
            "pending state for {host} has unsupported version {}",
            pending.version
        ));
    }
    if pending.host != host {
        return Err(format!(
            "pending state for {host} claims host {:?}",
            pending.host
        ));
    }
    if !pending.profiles.is_empty() && pending.status == PendingStatus::Applied {
        return Err(format!(
            "pending state for {host} is applied but still contains profiles"
        ));
    }
    if pending.profiles.is_empty()
        && matches!(
            pending.status,
            PendingStatus::Pending | PendingStatus::Blocked | PendingStatus::InFlight
        )
    {
        return Err(format!(
            "pending state for {host} is {} but has no profiles",
            pending.status.label()
        ));
    }
    let mut names = BTreeSet::new();
    for profile in &pending.profiles {
        validate_profile_name(&profile.name)?;
        if !names.insert(profile.name.clone()) {
            return Err(format!(
                "pending state for {host} has duplicate profile {:?}",
                profile.name
            ));
        }
        let canonical = validate_profile_doc(&profile.name, &profile.yaml)?;
        if canonical != profile.yaml {
            return Err(format!(
                "pending state for {host} profile {:?} is not canonical",
                profile.name
            ));
        }
        if sha256_hex(canonical.as_bytes()) != profile.new_sha {
            return Err(format!(
                "pending state for {host} profile {:?} has a mismatched new sha256",
                profile.name
            ));
        }
        validate_action(&profile.action, &profile.original_sha, &profile.new_sha)?;
        if pending.create_only && profile.action != "create" {
            return Err(format!(
                "pending state for {host} is create-only but profile {:?} is {:?}",
                profile.name, profile.action
            ));
        }
    }
    if let Some(in_flight) = &pending.in_flight {
        if !is_plan_id(&in_flight.plan_id) {
            return Err(format!(
                "pending state for {host} has an invalid in-flight plan_id"
            ));
        }
    }
    Ok(())
}

fn validate_action(action: &str, original_sha: &str, new_sha: &str) -> Result<(), String> {
    if !is_sha256(new_sha) {
        return Err("new sha256 must be 64 lowercase hex characters".into());
    }
    match action {
        "create" => {
            if original_sha != ABSENT_SHA {
                return Err("a create row must claim disk_sha=absent".into());
            }
        }
        "update" => {
            if !is_sha256(original_sha) {
                return Err("an update row must carry the original 64-hex sha256".into());
            }
            if original_sha == new_sha {
                return Err("an update row must change the profile bytes".into());
            }
        }
        _ => return Err(format!("unsupported action {action:?}")),
    }
    Ok(())
}

fn validate_profile_name(name: &str) -> Result<(), String> {
    crate::state::validate_profile_name(name)
}

/// Validate one untrusted profile document and return its canonical bytes.
///
/// This is deliberately a conservative top-level scan, not a YAML
/// implementation. It refuses anything that could smuggle a second document or
/// a duplicate top-level key past the node's decoder.
pub fn validate_profile_doc(name: &str, yaml: &str) -> Result<String, String> {
    validate_profile_name(name)?;
    if yaml.trim().is_empty() {
        return Err("profile document is empty".into());
    }
    let doc = canonical_document(yaml);
    let mut keys = BTreeSet::new();
    let mut name_value: Option<String> = None;
    let mut managed_by: Option<String> = None;
    for raw in doc.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            // Nested content is the node's business.
            continue;
        }
        if line.starts_with("---") || line.starts_with("...") || line.starts_with('%') {
            return Err("profile document may not contain a YAML document marker".into());
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err("unexpected top-level content".into());
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            return Err(format!("unsupported top-level key {key:?}"));
        }
        if matches!(key, "delete" | "prune") {
            return Err(format!("top-level key {key:?} is not allowed"));
        }
        if !keys.insert(key.to_string()) {
            return Err(format!("duplicate top-level key {key:?}"));
        }
        let value = unquote_scalar(value)?;
        match key {
            "name" => name_value = Some(value),
            "managed_by" => managed_by = Some(value),
            _ => {}
        }
    }
    match name_value {
        Some(value) if value == name => {}
        Some(_) => return Err("profile document name does not match the claimed name".into()),
        None => return Err("profile document has no top-level name".into()),
    }
    if managed_by.as_deref() != Some("fleet") {
        return Err("profile document must have managed_by: fleet".into());
    }
    Ok(doc)
}

fn unquote_scalar(value: &str) -> Result<String, String> {
    let value = value.trim();
    let value = match value.split_once('#') {
        Some((before, _)) => before.trim_end(),
        None => value,
    };
    let value = if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    };
    if value.is_empty()
        || value.contains(char::is_whitespace)
        || value.contains([
            '"', '\'', '[', ']', '{', '}', '&', '*', '!', '|', '>', '@', '`',
        ])
    {
        return Err("unsupported top-level scalar".into());
    }
    Ok(value.to_string())
}

pub fn bundle_from_profiles(profiles: &[PendingProfile]) -> Result<String, String> {
    let mut docs = Vec::with_capacity(profiles.len());
    for profile in profiles {
        docs.push(validate_profile_doc(&profile.name, &profile.yaml)?);
    }
    Ok(docs.join("---\n"))
}

pub fn is_plan_id(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .map(is_sha256)
        .unwrap_or(false)
}

pub fn snapshot_map(snapshot: &ProfilesSnapshot) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for profile in &snapshot.profiles {
        validate_profile_name(&profile.name)?;
        if !is_sha256(&profile.sha256) {
            return Err(format!(
                "snapshot for profile {:?} has an invalid sha256",
                profile.name
            ));
        }
        if map
            .insert(profile.name.clone(), profile.sha256.clone())
            .is_some()
        {
            return Err(format!(
                "snapshot contains duplicate profile {:?}",
                profile.name
            ));
        }
    }
    Ok(map)
}

/// Validate the payload received from the Mac and turn it into pending rows.
/// The caller must have already checked that a profiles snapshot exists.
pub fn submission_rows(
    config: &FleetConfig,
    host: &HostConfig,
    payload: &SubmitPayload,
) -> Result<Vec<PendingProfile>, String> {
    if payload.host != host.name || host.name == "all" {
        return Err("submission host does not name a configured safe host".into());
    }
    if payload.profiles.is_empty() {
        return Err("submission contains no profiles".into());
    }
    let commit = payload.commit.trim();
    if !(7..=64).contains(&commit.len())
        || !commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("submission commit must be 7-64 lowercase hex characters".into());
    }
    let snapshot = state::load_profiles_snapshot(&config.state_dir, &host.name)
        .map_err(|e| format!("read center snapshot for {}: {e}", host.name))?
        .ok_or_else(|| format!("no profiles snapshot for {}; run serve first", host.name))?;
    let observed = snapshot_map(&snapshot)?;
    let mut names = BTreeSet::new();
    let mut rows = Vec::with_capacity(payload.profiles.len());
    for profile in &payload.profiles {
        validate_profile_name(&profile.name)?;
        if payload.create_only && profile.action != "create" {
            return Err("create-only submissions may only create profiles".into());
        }
        if !names.insert(profile.name.clone()) {
            return Err(format!(
                "submission contains duplicate profile {:?}",
                profile.name
            ));
        }
        let canonical = validate_profile_doc(&profile.name, &profile.yaml)?;
        let computed = sha256_hex(canonical.as_bytes());
        if profile.new_sha != computed {
            return Err(format!(
                "profile {:?} new_sha does not match its document bytes",
                profile.name
            ));
        }
        validate_action(&profile.action, &profile.original_sha, &profile.new_sha)?;
        match profile.action.as_str() {
            "create" => {
                if observed.contains_key(&profile.name) {
                    return Err(format!(
                        "profile {:?} is claimed create but the center snapshot already has it",
                        profile.name
                    ));
                }
            }
            "update" => match observed.get(&profile.name) {
                Some(sha) if sha == &profile.original_sha => {}
                Some(_) => {
                    return Err(format!(
                        "profile {:?} original sha does not match the center snapshot",
                        profile.name
                    ))
                }
                None => {
                    return Err(format!(
                        "profile {:?} is claimed update but is absent from the center snapshot",
                        profile.name
                    ))
                }
            },
            _ => unreachable!(),
        }
        rows.push(PendingProfile {
            name: profile.name.clone(),
            yaml: canonical,
            action: profile.action.clone(),
            original_sha: profile.original_sha.clone(),
            new_sha: profile.new_sha.clone(),
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// Merge new rows by name. A host with an in-flight dispatch cannot be
/// overwritten until it has been recovered to blocked.
pub fn merge_pending(
    existing: Option<PendingFile>,
    host: &str,
    commit: &str,
    create_only: bool,
    rows: Vec<PendingProfile>,
    now_seconds: i64,
) -> Result<PendingFile, String> {
    let now = format_rfc3339(now_seconds);
    let mut by_name: BTreeMap<String, PendingProfile> = BTreeMap::new();
    let mut last_applied_at = None;
    let mut last_apply = None;
    if let Some(existing) = existing {
        if existing.status == PendingStatus::InFlight {
            return Err(format!(
                "host {host} has an in-flight dispatch; refusing to replace it"
            ));
        }
        last_applied_at = existing.last_applied_at.clone();
        last_apply = existing.last_apply.clone();
        if existing.status != PendingStatus::Applied {
            for row in existing.profiles {
                by_name.insert(row.name.clone(), row);
            }
        }
    }
    for row in rows {
        by_name.insert(row.name.clone(), row);
    }
    if by_name.is_empty() {
        return Err(format!("host {host} would have no pending profiles"));
    }
    let profiles: Vec<PendingProfile> = by_name.into_values().collect();
    if create_only && profiles.iter().any(|row| row.action != "create") {
        return Err(format!(
            "host {host} has non-create pending profiles; drop them or submit without --create-only"
        ));
    }
    Ok(PendingFile {
        version: PENDING_VERSION,
        host: host.to_string(),
        status: PendingStatus::Pending,
        commit: commit.to_string(),
        submitted_at: now.clone(),
        updated_at: now,
        create_only,
        profiles,
        blocked_reason: None,
        last_attempt_at: None,
        last_applied_at,
        last_apply,
        in_flight: None,
    })
}

pub fn read_submission_stdin() -> Result<String, String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_SUBMIT_STDIN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read submit stdin: {e}"))?;
    if bytes.len() > MAX_SUBMIT_STDIN_BYTES {
        return Err(format!(
            "submit stdin exceeds the {} byte limit",
            MAX_SUBMIT_STDIN_BYTES
        ));
    }
    String::from_utf8(bytes).map_err(|_| "submit stdin is not valid UTF-8".to_string())
}

pub fn parse_submission(text: &str) -> Result<SubmitPayload, String> {
    let mut de = serde_json::Deserializer::from_str(text);
    let payload =
        SubmitPayload::deserialize(&mut de).map_err(|e| format!("invalid submit JSON: {e}"))?;
    de.end()
        .map_err(|e| format!("trailing data after submit JSON: {e}"))?;
    Ok(payload)
}

// ---------------------------------------------------------------------------
// gate

pub fn gate_report(config: &FleetConfig, host: &HostConfig) -> Result<GateReport, String> {
    let snapshot = state::load_profiles_snapshot(&config.state_dir, &host.name).unwrap_or_default();
    let mut report = GateReport {
        host: host.name.clone(),
        state: "unknown".into(),
        run_remaining_seconds: None,
        snapshot,
        log_error: None,
    };
    let Some(machine_id) = &host.instabox_machine_id else {
        report.log_error = Some("host has no instabox_machine_id".into());
        return Ok(report);
    };
    let output = Command::new("journalctl")
        .args([
            "-u",
            &config.controller_unit,
            "--since",
            "-2min",
            "-o",
            "cat",
        ])
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) => {
            report.log_error = Some(format!("journalctl could not run: {e}"));
            return Ok(report);
        }
    };
    if !output.status.success() {
        report.log_error = Some(format!(
            "journalctl exited {}",
            output.status.code().unwrap_or(-1)
        ));
        return Ok(report);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let marker = format!("machine {machine_id}: ");
    for line in text.lines().rev() {
        let Some(rest) = line.split_once(&marker).map(|(_, rest)| rest) else {
            continue;
        };
        let mut state = None;
        let mut remaining = None;
        for token in rest.split_whitespace() {
            if let Some(value) = token.strip_prefix("state=") {
                state = Some(value.to_string());
            } else if let Some(value) = token.strip_prefix("run-remaining=") {
                remaining = parse_go_duration(value);
            }
        }
        if let Some(state) = state {
            report.state = state;
            report.run_remaining_seconds = remaining;
        } else {
            report.log_error = Some("controller log line has no state".into());
        }
        return Ok(report);
    }
    report.log_error = Some("no fresh controller log line for this machine".into());
    Ok(report)
}

/// Parse the subset of Go duration syntax `time.Duration.String` emits:
/// `1h52m4s`, `52m`, `20m0s`, `1.5h`, optionally signed.
pub fn parse_go_duration(value: &str) -> Option<i64> {
    let (sign, rest) = match value.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, value.strip_prefix('+').unwrap_or(value)),
    };
    if rest.is_empty() {
        return None;
    }
    let mut total = 0f64;
    let mut number = String::new();
    let mut saw_unit = false;
    for ch in rest.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            number.push(ch);
            continue;
        }
        if number.is_empty() {
            return None;
        }
        let amount: f64 = number.parse().ok()?;
        number.clear();
        let seconds = match ch {
            'h' => 3600.0,
            'm' => 60.0,
            's' => 1.0,
            'u' | 'µ' => 1e-6,
            'n' => 1e-9,
            _ => return None,
        };
        total += amount * seconds;
        saw_unit = true;
    }
    if !number.is_empty() || !saw_unit {
        return None;
    }
    Some(sign * total as i64)
}

// ---------------------------------------------------------------------------
// pending display

#[derive(Debug, Clone, Serialize)]
pub struct PendingSummary {
    pub host: String,
    pub status: &'static str,
    pub profiles: usize,
    pub submitted_at: String,
    pub commit: String,
    pub last_attempt_at: Option<String>,
    pub last_applied_at: Option<String>,
    pub blocked_reason: Option<String>,
}

pub fn pending_summary(state_dir: &Path, host: &str) -> Result<Option<PendingSummary>, String> {
    let Some(pending) = load_pending(state_dir, host)? else {
        return Ok(None);
    };
    Ok(Some(PendingSummary {
        host: host.to_string(),
        status: pending.status.label(),
        profiles: pending.profiles.len(),
        submitted_at: pending.submitted_at,
        commit: pending.commit,
        last_attempt_at: pending.last_attempt_at,
        last_applied_at: pending.last_applied_at,
        blocked_reason: pending.blocked_reason,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRow {
    pub name: String,
    pub action: String,
    pub new_sha: String,
}

impl PendingProfile {
    pub fn applied(&self) -> AppliedRow {
        AppliedRow {
            name: self.name.clone(),
            action: self.action.clone(),
            new_sha: self.new_sha.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// dispatch

/// The three center operations dispatch needs. `exec_stdin` is the write-capable
/// api-exec call; it is sent at most once per attempt.
pub trait DispatchDeps {
    fn gate_strict(&self, host: &HostConfig) -> GateOutcome;
    fn exec_stdin(
        &self,
        host: &HostConfig,
        command: &str,
        stdin: &str,
        timeout_seconds: u64,
    ) -> Result<api::ExecReply, String>;
    fn now(&self) -> i64;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchResult {
    Idle,
    Skipped(String),
    Applied {
        profiles: usize,
        plan_id: String,
        warning: Option<String>,
    },
    Blocked {
        reason: String,
    },
    /// Reading or persisting the pending file failed. The caller must not try
    /// this host again in this serve process.
    StateError(String),
}

/// Recover any in-flight marker left by a crash. It becomes blocked and is
/// never retried; a person must drop it or submit again.
pub fn recover_in_flight(config: &FleetConfig) -> Vec<String> {
    let mut messages = Vec::new();
    for host in config.hosts.values() {
        let _lock = match lock_host(&config.state_dir, &host.name) {
            Ok(lock) => lock,
            Err(message) => {
                messages.push(format!("{}: {message}", host.name));
                continue;
            }
        };
        let mut pending = match load_pending(&config.state_dir, &host.name) {
            Ok(Some(pending)) => pending,
            Ok(None) => continue,
            Err(message) => {
                messages.push(format!("{}: {message}", host.name));
                continue;
            }
        };
        if pending.status != PendingStatus::InFlight {
            continue;
        }
        pending.status = PendingStatus::Blocked;
        pending.blocked_reason = Some("previous dispatch result unknown; not retried".into());
        pending.updated_at = format_rfc3339(now_rfc3339_seconds());
        pending.in_flight = None;
        if let Err(message) = save_pending(&config.state_dir, &pending) {
            messages.push(format!(
                "{}: recover in-flight pending state: {message}",
                host.name
            ));
        } else {
            messages.push(format!(
                "{}: blocked a previous in-flight dispatch; not retried",
                host.name
            ));
        }
    }
    messages
}

fn now_rfc3339_seconds() -> i64 {
    crate::time::now_seconds()
}

/// Dispatch one host's pending changes. The caller must call this only in the
/// same serve process that observed the host sleep and then produce a fresh
/// status plus export; the wake epoch itself is owned by that caller.
pub fn dispatch_pending<D: DispatchDeps>(
    config: &FleetConfig,
    host: &HostConfig,
    deps: &D,
) -> DispatchResult {
    let _lock = match lock_host(&config.state_dir, &host.name) {
        Ok(lock) => lock,
        Err(message) => return DispatchResult::Skipped(message),
    };
    let mut pending = match load_pending(&config.state_dir, &host.name) {
        Ok(Some(pending)) => pending,
        Ok(None) => return DispatchResult::Idle,
        Err(message) => {
            return DispatchResult::StateError(format!(
                "read pending state for {}: {message}",
                host.name
            ))
        }
    };
    if pending.status != PendingStatus::Pending {
        // Blocked and in-flight state is never silently retried.
        return DispatchResult::Idle;
    }
    let now = deps.now();
    let bundle = match bundle_from_profiles(&pending.profiles) {
        Ok(bundle) => bundle,
        Err(message) => {
            return block_pending(
                config,
                &mut pending,
                now,
                format!("pending state is invalid: {message}"),
            )
        }
    };
    if bundle.len() > MAX_BUNDLE_BYTES {
        return block_pending(config, &mut pending, now, "content too large".into());
    }
    if let Some(result) = require_running(deps, host) {
        return result;
    }
    let command = apply_command(host, None);
    let reply = match deps.exec_stdin(host, &command, &bundle, host.timeout_seconds) {
        Ok(reply) => reply,
        Err(message) => {
            eprintln!(
                "gha-fleet serve: {}: dry-run request failed: {message}",
                host.name
            );
            return block_pending(
                config,
                &mut pending,
                now,
                "node dry-run result unknown".into(),
            );
        }
    };
    let plan = match classify_plan_reply(&reply) {
        Ok(plan) => plan,
        Err(reason) => return block_pending(config, &mut pending, now, reason.into()),
    };
    let (writes, done) = match match_plan_rows(&pending.profiles, &plan, pending.create_only, true)
    {
        Ok(value) => value,
        Err(reason) => return block_pending(config, &mut pending, now, reason.into()),
    };
    if writes.is_empty() {
        return finish_applied(config, &mut pending, now, &plan.plan_id, &done);
    }

    let (execute_bundle, plan_id) = if writes.len() == pending.profiles.len() {
        (bundle, plan.plan_id.clone())
    } else {
        let filtered = match bundle_from_profiles(&writes) {
            Ok(bundle) => bundle,
            Err(message) => {
                return block_pending(
                    config,
                    &mut pending,
                    now,
                    format!("pending state is invalid: {message}"),
                )
            }
        };
        if filtered.len() > MAX_BUNDLE_BYTES {
            return block_pending(config, &mut pending, now, "content too large".into());
        }
        if let Some(result) = require_running(deps, host) {
            return result;
        }
        let command = apply_command(host, None);
        let reply = match deps.exec_stdin(host, &command, &filtered, host.timeout_seconds) {
            Ok(reply) => reply,
            Err(_) => {
                return block_pending(
                    config,
                    &mut pending,
                    now,
                    "node dry-run result unknown".into(),
                )
            }
        };
        let plan = match classify_plan_reply(&reply) {
            Ok(plan) => plan,
            Err(reason) => return block_pending(config, &mut pending, now, reason.into()),
        };
        match match_plan_rows(&writes, &plan, pending.create_only, false) {
            Ok((remaining, _)) if remaining.len() == writes.len() => {}
            Ok(_) => {
                return block_pending(
                    config,
                    &mut pending,
                    now,
                    "node dry-run changed during dispatch".into(),
                )
            }
            Err(reason) => return block_pending(config, &mut pending, now, reason.into()),
        }
        (filtered, plan.plan_id)
    };

    if let Some(result) = require_running(deps, host) {
        return result;
    }
    pending.status = PendingStatus::InFlight;
    pending.in_flight = Some(InFlight {
        at: format_rfc3339(now),
        plan_id: plan_id.clone(),
        profiles: writes.iter().map(|row| row.name.clone()).collect(),
    });
    pending.last_attempt_at = Some(format_rfc3339(now));
    pending.updated_at = format_rfc3339(now);
    if let Err(message) = save_pending(&config.state_dir, &pending) {
        return DispatchResult::StateError(format!(
            "persist in-flight state for {}: {message}",
            host.name
        ));
    }

    let command = apply_command(host, Some(&plan_id));
    let reply = match deps.exec_stdin(host, &command, &execute_bundle, host.timeout_seconds) {
        Ok(reply) => reply,
        Err(message) => {
            eprintln!(
                "gha-fleet serve: {}: execute request failed: {message}",
                host.name
            );
            return block_pending(
                config,
                &mut pending,
                now,
                "node execute result unknown; not retried".into(),
            );
        }
    };
    match classify_execute_reply(&reply, &writes, &plan_id) {
        Ok(()) => {
            let applied = pending.profiles.clone();
            finish_applied(config, &mut pending, now, &plan_id, &applied)
        }
        Err(reason) => block_pending(config, &mut pending, now, format!("{reason}; not retried")),
    }
}

fn require_running<D: DispatchDeps>(deps: &D, host: &HostConfig) -> Option<DispatchResult> {
    match deps.gate_strict(host) {
        GateOutcome::Open => None,
        GateOutcome::Asleep(message) | GateOutcome::Error(message) => Some(
            DispatchResult::Skipped(format!("host is not running: {message}")),
        ),
    }
}

fn apply_command(host: &HostConfig, expect_plan: Option<&str>) -> String {
    let mut parts = vec![
        "sudo".to_string(),
        "-n".to_string(),
        host.cli.clone(),
        "apply".to_string(),
        "--config".to_string(),
        host.config.clone(),
        "-f".to_string(),
        "-".to_string(),
        "--owner".to_string(),
        "fleet".to_string(),
        "--json".to_string(),
    ];
    match expect_plan {
        Some(plan_id) => {
            parts.push("--expect-plan".into());
            parts.push(plan_id.to_string());
        }
        None => parts.push("--dry-run".into()),
    }
    parts
        .iter()
        .map(|part| remote::shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

fn classify_plan_reply(reply: &api::ExecReply) -> Result<PlanOutput, &'static str> {
    if reply.timed_out || reply.truncated || reply.invalid_utf8 {
        return Err("node dry-run result unknown");
    }
    if reply.exit_code != 0 {
        return Err("node dry-run rejected");
    }
    let plan: PlanOutput = parse_json(&reply.stdout).map_err(|_| "node dry-run result unknown")?;
    if plan.phase != "plan" || plan.complete || !is_plan_id(&plan.plan_id) {
        return Err("node dry-run result unknown");
    }
    if is_rejected(&plan) {
        return Err("node dry-run rejected");
    }
    if plan
        .results
        .iter()
        .any(|result| result.outcome != "planned")
    {
        return Err("node dry-run result unknown");
    }
    Ok(plan)
}

fn match_plan_rows(
    expected: &[PendingProfile],
    plan: &PlanOutput,
    create_only: bool,
    allow_unchanged: bool,
) -> Result<(Vec<PendingProfile>, Vec<PendingProfile>), &'static str> {
    if plan.results.len() != expected.len() {
        return Err("node dry-run row set mismatch");
    }
    let mut remaining: BTreeMap<String, &PendingProfile> = expected
        .iter()
        .map(|profile| (profile.name.clone(), profile))
        .collect();
    let mut writes = Vec::new();
    let mut done = Vec::new();
    for result in &plan.results {
        let claimed = remaining
            .remove(&result.name)
            .ok_or("node dry-run row set mismatch")?;
        if result.action == "conflict" || result.action == "error" {
            return Err("node dry-run rejected");
        }
        let disk_sha = result
            .disk_sha
            .as_deref()
            .ok_or("old node reply has no disk_sha")?;
        let input_sha = result
            .input_sha
            .as_deref()
            .ok_or("old node reply has no input_sha")?;
        if !is_absent_or_sha256(disk_sha) || !is_sha256(input_sha) {
            return Err("old node reply has no usable disk_sha/input_sha");
        }
        if create_only && !matches!(result.action.as_str(), "create" | "unchanged") {
            return Err("create-only rejected a non-create action");
        }
        if result.action == "unchanged" {
            if !allow_unchanged {
                return Err("node dry-run changed during dispatch");
            }
            if disk_sha != claimed.new_sha || input_sha != claimed.new_sha {
                return Err("node dry-run SHA mismatch");
            }
            done.push(claimed.clone());
            continue;
        }
        if result.action != claimed.action {
            return Err("node dry-run action mismatch");
        }
        if !matches!(result.action.as_str(), "create" | "update") {
            return Err("node dry-run action mismatch");
        }
        if disk_sha != claimed.original_sha || input_sha != claimed.new_sha {
            return Err("node dry-run SHA mismatch");
        }
        writes.push(claimed.clone());
        done.push(claimed.clone());
    }
    if !remaining.is_empty() {
        return Err("node dry-run row set mismatch");
    }
    writes.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((writes, done))
}

fn classify_execute_reply(
    reply: &api::ExecReply,
    expected: &[PendingProfile],
    plan_id: &str,
) -> Result<(), &'static str> {
    if reply.timed_out || reply.truncated || reply.invalid_utf8 {
        return Err("node execute result unknown");
    }
    if reply.exit_code != 0 {
        return Err("node execute rejected or partial");
    }
    let plan: PlanOutput = parse_json(&reply.stdout).map_err(|_| "node execute result unknown")?;
    if plan.plan_id != plan_id {
        return Err("node execute result unknown");
    }
    if plan.phase != "execute" || !plan.complete || is_rejected(&plan) {
        return Err("node execute rejected or partial");
    }
    if plan.results.iter().any(|result| result.outcome != "done") {
        return Err("node execute rejected or partial");
    }
    if plan.results.len() != expected.len() {
        return Err("node execute result unknown");
    }
    let mut remaining: BTreeSet<&str> = expected
        .iter()
        .map(|profile| profile.name.as_str())
        .collect();
    for result in &plan.results {
        if !remaining.remove(result.name.as_str()) {
            return Err("node execute result unknown");
        }
        let expected = expected
            .iter()
            .find(|profile| profile.name == result.name)
            .ok_or("node execute result unknown")?;
        if result.action != expected.action {
            return Err("node execute result unknown");
        }
    }
    Ok(())
}

fn block_pending(
    config: &FleetConfig,
    pending: &mut PendingFile,
    now: i64,
    reason: String,
) -> DispatchResult {
    pending.status = PendingStatus::Blocked;
    pending.blocked_reason = Some(reason.clone());
    pending.last_attempt_at = Some(format_rfc3339(now));
    pending.updated_at = format_rfc3339(now);
    pending.in_flight = None;
    if let Err(message) = save_pending(&config.state_dir, pending) {
        return DispatchResult::StateError(format!(
            "persist blocked state for {}: {message}",
            pending.host
        ));
    }
    DispatchResult::Blocked { reason }
}

fn finish_applied(
    config: &FleetConfig,
    pending: &mut PendingFile,
    now: i64,
    plan_id: &str,
    applied: &[PendingProfile],
) -> DispatchResult {
    let at = format_rfc3339(now);
    let applied_rows: Vec<AppliedProfile> = applied
        .iter()
        .map(|profile| AppliedProfile {
            name: profile.name.clone(),
            action: profile.action.clone(),
            new_sha: profile.new_sha.clone(),
        })
        .collect();
    pending.status = PendingStatus::Applied;
    pending.profiles.clear();
    pending.blocked_reason = None;
    pending.in_flight = None;
    pending.last_attempt_at = Some(at.clone());
    pending.last_applied_at = Some(at.clone());
    pending.updated_at = at.clone();
    pending.last_apply = Some(LastApply {
        at,
        plan_id: plan_id.to_string(),
        profiles: applied_rows,
    });
    if let Err(message) = save_pending(&config.state_dir, pending) {
        return DispatchResult::StateError(format!(
            "persist applied state for {}: {message}",
            pending.host
        ));
    }
    let warning = update_profiles_snapshot(config, &pending.host, applied, now).err();
    DispatchResult::Applied {
        profiles: applied.len(),
        plan_id: plan_id.to_string(),
        warning,
    }
}

fn update_profiles_snapshot(
    config: &FleetConfig,
    host: &str,
    applied: &[PendingProfile],
    now: i64,
) -> Result<(), String> {
    let mut snapshot = state::load_profiles_snapshot(&config.state_dir, host)?
        .ok_or_else(|| format!("profiles snapshot for {host} disappeared"))?;
    let mut map = snapshot_map(&snapshot)?;
    for profile in applied {
        map.insert(profile.name.clone(), profile.new_sha.clone());
    }
    snapshot.observed_at = format_rfc3339(now);
    snapshot.profiles = map
        .into_iter()
        .map(|(name, sha256)| ProfileHash { name, sha256 })
        .collect();
    state::write_profiles_snapshot(&config.state_dir, host, &snapshot)
}

/// Build the map of snapshot hashes used by `apply --defer` on the Mac. This is
/// the same one-to-one comparison the center will accept at submit time.
pub fn expected_actions(
    snapshot: &ProfilesSnapshot,
    local: &[(String, String)],
) -> Result<Vec<PendingProfile>, String> {
    let observed = snapshot_map(snapshot)?;
    let mut rows = Vec::new();
    let mut names = BTreeSet::new();
    for (name, yaml) in local {
        validate_profile_name(name)?;
        if !names.insert(name.clone()) {
            return Err(format!("duplicate local profile {name:?}"));
        }
        let canonical = validate_profile_doc(name, yaml)?;
        let new_sha = sha256_hex(canonical.as_bytes());
        let (action, original_sha) = match observed.get(name) {
            None => ("create".to_string(), ABSENT_SHA.to_string()),
            Some(sha) if sha == &new_sha => ("unchanged".to_string(), sha.clone()),
            Some(sha) => ("update".to_string(), sha.clone()),
        };
        rows.push(PendingProfile {
            name: name.clone(),
            yaml: canonical,
            action,
            original_sha,
            new_sha,
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// Comparison text for `apply --defer`: no YAML, just names, actions and the
/// snapshot observation time.
pub fn comparison_lines(
    snapshot: &ProfilesSnapshot,
    rows: &[PendingProfile],
) -> Result<Vec<String>, String> {
    let _ = snapshot_map(snapshot)?;
    let mut lines = Vec::new();
    for row in rows {
        let suffix = match row.action.as_str() {
            "create" => "new".to_string(),
            "unchanged" => "unchanged".to_string(),
            "update" => format!("modified (was {})", short_sha(&row.original_sha)),
            other => return Err(format!("unexpected comparison action {other:?}")),
        };
        lines.push(format!(
            "{}: {}: {}; last observed {}",
            row.name, row.action, suffix, snapshot.observed_at
        ));
    }
    Ok(lines)
}

fn short_sha(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ExecReply;
    use serde_json::Value;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_state(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gha-fleet-defer-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_config(state_dir: PathBuf) -> FleetConfig {
        let host = HostConfig {
            name: "s1".into(),
            ssh: "s1".into(),
            cli: "/opt/gha-runner-tui/4469c7b/bin/gha-runner-tui".into(),
            config: "/etc/gha-runner-tui/config-live-20261117.yaml".into(),
            timeout_seconds: 5,
            instabox_machine_id: Some("m_s1".into()),
            instabox_api_key_env: Some("S1_KEY".into()),
        };
        FleetConfig {
            state_dir,
            center_ssh: None,
            controller_unit: crate::config::DEFAULT_CONTROLLER_UNIT.into(),
            hosts: BTreeMap::from([("s1".into(), host)]),
        }
    }

    fn row(name: &str, yaml: &str, action: &str, original_sha: &str) -> PendingProfile {
        let canonical = validate_profile_doc(name, yaml).unwrap();
        PendingProfile {
            name: name.into(),
            new_sha: sha256_hex(canonical.as_bytes()),
            yaml: canonical,
            action: action.into(),
            original_sha: original_sha.into(),
        }
    }

    fn create_row(name: &str) -> PendingProfile {
        row(
            name,
            &format!("name: {name}\nmanaged_by: fleet\n"),
            "create",
            ABSENT_SHA,
        )
    }

    fn save_pending_file(config: &FleetConfig, rows: Vec<PendingProfile>, create_only: bool) {
        let pending =
            merge_pending(None, "s1", "abcdef123", create_only, rows, 1_800_000_000).unwrap();
        save_pending(&config.state_dir, &pending).unwrap();
    }

    fn write_snapshot(config: &FleetConfig, profiles: &[PendingProfile]) {
        let snapshot = ProfilesSnapshot {
            observed_at: "2026-11-30T00:00:00Z".into(),
            profiles: profiles
                .iter()
                .map(|profile| ProfileHash {
                    name: profile.name.clone(),
                    sha256: profile.new_sha.clone(),
                })
                .collect(),
        };
        state::write_profiles_snapshot(&config.state_dir, "s1", &snapshot).unwrap();
    }

    fn plan_json(rows: &[(&str, &str, &str, &str)]) -> String {
        let results: Vec<Value> = rows
            .iter()
            .map(|(name, action, disk, input)| {
                serde_json::json!({
                    "name": name,
                    "action": action,
                    "restart_needed": false,
                    "outcome": "planned",
                    "restart": "none",
                    "message": "",
                    "disk_sha": disk,
                    "input_sha": input,
                })
            })
            .collect();
        serde_json::json!({
            "phase": "plan",
            "plan_id": format!("sha256:{}", "1".repeat(64)),
            "complete": false,
            "results": results,
        })
        .to_string()
    }

    fn execute_json(rows: &[(&str, &str)]) -> String {
        let results: Vec<Value> = rows
            .iter()
            .map(|(name, action)| {
                serde_json::json!({
                    "name": name,
                    "action": action,
                    "restart_needed": false,
                    "outcome": "done",
                    "restart": "none",
                    "message": "",
                    "disk_sha": "",
                    "input_sha": "",
                })
            })
            .collect();
        serde_json::json!({
            "phase": "execute",
            "plan_id": format!("sha256:{}", "1".repeat(64)),
            "complete": true,
            "results": results,
        })
        .to_string()
    }

    fn reply(stdout: String) -> Result<ExecReply, String> {
        Ok(ExecReply {
            stdout,
            exit_code: 0,
            timed_out: false,
            truncated: false,
            invalid_utf8: false,
            timeout_seconds: 5,
        })
    }

    struct Fake {
        gates: RefCell<VecDeque<GateOutcome>>,
        replies: RefCell<VecDeque<Result<ExecReply, String>>>,
        calls: RefCell<Vec<(String, String)>>,
    }

    impl Fake {
        fn new(gates: usize, replies: Vec<Result<ExecReply, String>>) -> Self {
            Fake {
                gates: RefCell::new(
                    (0..gates)
                        .map(|_| GateOutcome::Open)
                        .collect::<VecDeque<_>>(),
                ),
                replies: RefCell::new(replies.into()),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl DispatchDeps for Fake {
        fn gate_strict(&self, _host: &HostConfig) -> GateOutcome {
            self.gates
                .borrow_mut()
                .pop_front()
                .unwrap_or(GateOutcome::Asleep("test gate exhausted".into()))
        }

        fn exec_stdin(
            &self,
            _host: &HostConfig,
            command: &str,
            stdin: &str,
            _timeout_seconds: u64,
        ) -> Result<ExecReply, String> {
            self.calls
                .borrow_mut()
                .push((command.to_string(), stdin.to_string()));
            self.replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err("no test reply".into()))
        }

        fn now(&self) -> i64 {
            1_800_000_000
        }
    }

    #[test]
    fn parses_go_durations_and_gate_threshold() {
        assert_eq!(parse_go_duration("20m0s"), Some(1200));
        assert_eq!(parse_go_duration("1h52m4s"), Some(6724));
        assert_eq!(parse_go_duration("52m"), Some(3120));
        assert_eq!(parse_go_duration("1.5h"), Some(5400));
        assert_eq!(parse_go_duration("-2m"), Some(-120));
        assert_eq!(parse_go_duration("garbage"), None);
        let report = GateReport {
            host: "s1".into(),
            state: "running".into(),
            run_remaining_seconds: Some(1200),
            snapshot: None,
            log_error: None,
        };
        assert!(report.is_fresh_running());
        assert!(!GateReport {
            run_remaining_seconds: Some(1199),
            ..report.clone()
        }
        .is_fresh_running());
        assert!(!GateReport {
            state: "unknown".into(),
            ..report
        }
        .is_fresh_running());
    }

    #[test]
    fn rejects_extra_documents_duplicate_keys_and_wrong_names() {
        assert!(validate_profile_doc("a", "name: a\nmanaged_by: fleet\n").is_ok());
        for yaml in [
            "name: a\nmanaged_by: fleet\n---\nname: b\n",
            "name: a\nname: b\nmanaged_by: fleet\n",
            "name: b\nmanaged_by: fleet\n",
            "name: a\nmanaged_by: local\n",
            "name: a\nmanaged_by: fleet\ndelete: yes\n",
            "name: a\nmanaged_by: fleet\nprune: true\n",
            "name: a\nmanaged_by: fleet\n...\n",
        ] {
            assert!(validate_profile_doc("a", yaml).is_err(), "{yaml:?}");
        }
        // Generic errors must not echo YAML content.
        let error =
            validate_profile_doc("a", "name: a\nmanaged_by: fleet\n- raw content\n").unwrap_err();
        assert!(!error.contains("raw content"), "{error}");
    }

    #[test]
    fn submission_requires_a_snapshot_and_hashed_correspondence() {
        let state = temp_state("submit");
        let config = test_config(state.clone());
        let host = &config.hosts["s1"];
        let existing = create_row("old");
        write_snapshot(&config, std::slice::from_ref(&existing));
        let payload = SubmitPayload {
            host: "s1".into(),
            commit: "abcdef123".into(),
            create_only: false,
            profiles: vec![
                SubmitProfile {
                    name: "new".into(),
                    yaml: "name: new\nmanaged_by: fleet\n".into(),
                    action: "create".into(),
                    original_sha: ABSENT_SHA.into(),
                    new_sha: sha256_hex(b"name: new\nmanaged_by: fleet\n"),
                },
                SubmitProfile {
                    name: "old".into(),
                    yaml: "name: old\nmanaged_by: fleet\n# changed\n".into(),
                    action: "update".into(),
                    original_sha: existing.new_sha.clone(),
                    new_sha: sha256_hex(b"name: old\nmanaged_by: fleet\n# changed\n"),
                },
            ],
        };
        let rows = submission_rows(&config, host, &payload).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "new");
        assert_eq!(rows[1].original_sha, existing.new_sha);

        let mut bad = payload.clone();
        bad.profiles[1].new_sha = "a".repeat(64);
        assert!(submission_rows(&config, host, &bad).is_err());

        let mut bad = payload.clone();
        bad.profiles[1].original_sha = "b".repeat(64);
        assert!(submission_rows(&config, host, &bad).is_err());

        let mut bad = payload.clone();
        bad.profiles[0].action = "update".into();
        bad.profiles[0].original_sha = existing.new_sha.clone();
        assert!(submission_rows(&config, host, &bad).is_err());

        let mut bad = payload.clone();
        bad.profiles[0].yaml = "name: other\nmanaged_by: fleet\n".into();
        assert!(submission_rows(&config, host, &bad).is_err());

        let mut bad = payload.clone();
        bad.create_only = true;
        assert!(submission_rows(&config, host, &bad).is_err());

        let no_snapshot = temp_state("submit-none");
        let config = test_config(no_snapshot);
        assert!(submission_rows(&config, &config.hosts["s1"], &payload).is_err());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn merge_by_name_overrides_and_blocked_resubmit_becomes_pending() {
        let first = merge_pending(
            None,
            "s1",
            "abcdef123",
            false,
            vec![create_row("a"), create_row("b")],
            1_800_000_000,
        )
        .unwrap();
        let replacement = create_row("a");
        let second = merge_pending(
            Some(PendingFile {
                status: PendingStatus::Blocked,
                blocked_reason: Some("old reason".into()),
                ..first.clone()
            }),
            "s1",
            "abcdef124",
            true,
            vec![replacement.clone()],
            1_800_000_100,
        )
        .unwrap();
        assert_eq!(second.status, PendingStatus::Pending);
        assert_eq!(second.profiles.len(), 2);
        assert!(second.create_only);
        assert_eq!(
            second.profiles.iter().find(|row| row.name == "a").unwrap(),
            &replacement
        );
        assert_eq!(second.submitted_at, "2027-01-15T08:01:40Z");
        assert!(second.blocked_reason.is_none());

        let update = row(
            "c",
            "name: c\nmanaged_by: fleet\n",
            "update",
            &"d".repeat(64),
        );
        assert!(merge_pending(
            Some(second.clone()),
            "s1",
            "abcdef125",
            true,
            vec![update],
            1_800_000_150
        )
        .is_err());

        let in_flight = PendingFile {
            status: PendingStatus::InFlight,
            ..first
        };
        assert!(merge_pending(
            Some(in_flight),
            "s1",
            "abcdef125",
            false,
            vec![create_row("c")],
            1_800_000_200
        )
        .is_err());
    }

    #[test]
    fn matching_dry_run_executes_with_the_same_stdin() {
        let state = temp_state("match");
        let config = test_config(state.clone());
        let row = create_row("a");
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![row.clone()], false);
        let dry = plan_json(&[("a", "create", "absent", &row.new_sha)]);
        let execute = execute_json(&[("a", "create")]);
        let deps = Fake::new(2, vec![reply(dry), reply(execute)]);
        let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
        assert!(
            matches!(result, DispatchResult::Applied { profiles: 1, .. }),
            "{result:?}"
        );
        let calls = deps.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, calls[1].1);
        assert!(calls[1].0.contains("--expect-plan"));
        let pending = load_pending(&config.state_dir, "s1").unwrap().unwrap();
        assert_eq!(pending.status, PendingStatus::Applied);
        assert!(pending.profiles.is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn sha_or_action_mismatch_blocks_without_execute_and_never_retries() {
        for (tag, dry) in [
            (
                "sha",
                plan_json(&[("a", "create", "absent", &"b".repeat(64))]),
            ),
            (
                "action",
                plan_json(&[("a", "update", "absent", &"b".repeat(64))]),
            ),
        ] {
            let state = temp_state(tag);
            let config = test_config(state.clone());
            let row = create_row("a");
            write_snapshot(&config, &[]);
            save_pending_file(&config, vec![row.clone()], false);
            let deps = Fake::new(5, vec![reply(dry)]);
            let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
            assert!(
                matches!(result, DispatchResult::Blocked { .. }),
                "{tag}: {result:?}"
            );
            assert_eq!(deps.calls.borrow().len(), 1, "{tag}");
            assert_eq!(
                load_pending(&config.state_dir, "s1")
                    .unwrap()
                    .unwrap()
                    .status,
                PendingStatus::Blocked,
                "{tag}"
            );
            let second = dispatch_pending(&config, &config.hosts["s1"], &deps);
            assert_eq!(second, DispatchResult::Idle, "{tag}");
            assert_eq!(deps.calls.borrow().len(), 1, "{tag}");
            fs::remove_dir_all(state).unwrap();
        }
    }

    #[test]
    fn legacy_rows_without_hashes_are_blocked() {
        let state = temp_state("legacy");
        let config = test_config(state.clone());
        let row = create_row("a");
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![row], false);
        let dry = serde_json::json!({
            "phase": "plan",
            "plan_id": format!("sha256:{}", "1".repeat(64)),
            "complete": false,
            "results": [{
                "name": "a", "action": "create", "restart_needed": false,
                "outcome": "planned", "restart": "none", "message": ""
            }]
        })
        .to_string();
        let deps = Fake::new(1, vec![reply(dry)]);
        let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
        assert!(
            matches!(result, DispatchResult::Blocked { ref reason } if reason.contains("old node")),
            "{result:?}"
        );
        assert_eq!(deps.calls.borrow().len(), 1);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn all_unchanged_and_subset_unchanged_are_handled() {
        let state = temp_state("unchanged");
        let config = test_config(state.clone());
        let single = create_row("a");
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![single.clone()], false);
        let dry = plan_json(&[("a", "unchanged", &single.new_sha, &single.new_sha)]);
        let deps = Fake::new(1, vec![reply(dry)]);
        let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
        assert!(
            matches!(result, DispatchResult::Applied { profiles: 1, .. }),
            "{result:?}"
        );
        assert_eq!(deps.calls.borrow().len(), 1);
        fs::remove_dir_all(state).unwrap();

        let state = temp_state("unchanged-subset");
        let config = test_config(state.clone());
        let row_a = create_row("a");
        let row_b = row(
            "b",
            "name: b\nmanaged_by: fleet\n",
            "update",
            &"d".repeat(64),
        );
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![row_a.clone(), row_b.clone()], false);
        let dry1 = plan_json(&[
            ("a", "create", "absent", &row_a.new_sha),
            ("b", "unchanged", &row_b.new_sha, &row_b.new_sha),
        ]);
        let dry2 = plan_json(&[("a", "create", "absent", &row_a.new_sha)]);
        let execute = execute_json(&[("a", "create")]);
        let deps = Fake::new(5, vec![reply(dry1), reply(dry2), reply(execute)]);
        let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
        assert!(
            matches!(result, DispatchResult::Applied { profiles: 2, .. }),
            "{result:?}"
        );
        let calls = deps.calls.borrow();
        assert_eq!(calls.len(), 3);
        assert_ne!(calls[0].1, calls[1].1);
        assert_eq!(calls[1].1, calls[2].1);
        assert!(!calls[1].1.contains("name: b"));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn unknown_execute_and_in_flight_are_blocked_not_retried() {
        let state = temp_state("unknown");
        let config = test_config(state.clone());
        let row = create_row("a");
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![row.clone()], false);
        let dry = plan_json(&[("a", "create", "absent", &row.new_sha)]);
        let unknown = Ok(ExecReply {
            stdout: String::new(),
            exit_code: 0,
            timed_out: true,
            truncated: false,
            invalid_utf8: false,
            timeout_seconds: 5,
        });
        let deps = Fake::new(5, vec![reply(dry), unknown]);
        let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
        assert!(
            matches!(result, DispatchResult::Blocked { .. }),
            "{result:?}"
        );
        assert_eq!(deps.calls.borrow().len(), 2);
        assert_eq!(
            dispatch_pending(&config, &config.hosts["s1"], &deps),
            DispatchResult::Idle
        );
        assert_eq!(deps.calls.borrow().len(), 2);

        let mut pending = load_pending(&config.state_dir, "s1").unwrap().unwrap();
        pending.status = PendingStatus::InFlight;
        pending.in_flight = Some(InFlight {
            at: "2027-01-15T08:00:00Z".into(),
            plan_id: format!("sha256:{}", "2".repeat(64)),
            profiles: vec!["a".into()],
        });
        save_pending(&config.state_dir, &pending).unwrap();
        recover_in_flight(&config);
        let recovered = load_pending(&config.state_dir, "s1").unwrap().unwrap();
        assert_eq!(recovered.status, PendingStatus::Blocked);
        assert!(recovered
            .blocked_reason
            .as_deref()
            .unwrap()
            .contains("previous dispatch"));
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn oversized_bundle_is_blocked_before_any_exec() {
        let state = temp_state("oversized");
        let config = test_config(state.clone());
        let mut yaml = String::from("name: big\nmanaged_by: fleet\n#");
        yaml.push_str(&"x".repeat(MAX_BUNDLE_BYTES));
        let row = row("big", &yaml, "create", ABSENT_SHA);
        assert!(row.yaml.len() > MAX_BUNDLE_BYTES);
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![row], false);
        let deps = Fake::new(1, vec![]);
        let result = dispatch_pending(&config, &config.hosts["s1"], &deps);
        assert!(
            matches!(result, DispatchResult::Blocked { ref reason } if reason == "content too large"),
            "{result:?}"
        );
        assert!(deps.calls.borrow().is_empty());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn comparison_and_summary_never_include_yaml() {
        let state = temp_state("summary");
        let config = test_config(state.clone());
        let row = create_row("visible-name");
        write_snapshot(&config, &[]);
        save_pending_file(&config, vec![row.clone()], false);
        let summary = pending_summary(&config.state_dir, "s1").unwrap().unwrap();
        assert!(!serde_json::to_string(&summary)
            .unwrap()
            .contains("managed_by"));
        let snapshot = ProfilesSnapshot {
            observed_at: "2026-11-30T00:00:00Z".into(),
            profiles: vec![],
        };
        let lines = comparison_lines(&snapshot, &[row]).unwrap();
        assert!(!lines.join("\n").contains("managed_by"));
        fs::remove_dir_all(state).unwrap();
    }
}
