//! Deferred apply: center-side pending state, gate reports and bundle dispatch.
//!
//! The center treats a submission from the Mac as untrusted input. It validates
//! the claimed profile/document/digest correspondence before storing anything,
//! keeps one atomically replaced file per host, and only dispatches after it has
//! personally observed the same host go asleep and then wake.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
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
/// The largest pending file this process will read or write. The queue is
/// held as text, decoded rows and a write buffer at the same time, so the cap
/// leaves headroom under the 32 MiB service memory limit instead of matching
/// it. A queue that grows past this is refused before it can become an
/// unbounded allocation.
pub const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const MAX_BLOCK_REASON_BYTES: usize = 128;
// Allow up to six JSON bytes per detail byte, plus the fixed metadata for
// status, plan ID, timestamps, and the wrapper objects/arrays.
const TRANSITION_OVERHEAD_BYTES: usize = 6 * MAX_BLOCK_REASON_BYTES + 512;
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
    // Bound the read before allocating a second copy via `read_to_string`. A
    // persisted queue that grew past the limit must be refused without ever
    // becoming an unbounded allocation in this process.
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open {}: {e}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if metadata.len() > MAX_PENDING_BYTES as u64 {
        return Err(format!(
            "pending state for {host} is {} bytes, exceeding the {} byte limit",
            metadata.len(),
            MAX_PENDING_BYTES
        ));
    }
    let mut text = String::with_capacity(metadata.len() as usize);
    file.take(MAX_PENDING_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if text.len() > MAX_PENDING_BYTES {
        return Err(format!(
            "pending state for {host} exceeds the {MAX_PENDING_BYTES} byte limit"
        ));
    }
    let pending: PendingFile =
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    validate_pending_file(&pending, host)?;
    Ok(Some(pending))
}

pub fn save_pending(state_dir: &Path, pending: &PendingFile) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(pending)
        .map_err(|e| format!("serialize pending state for {}: {e}", pending.host))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_PENDING_BYTES {
        return Err(format!(
            "pending state for {} would be {} bytes, exceeding the {} byte limit",
            pending.host,
            bytes.len(),
            MAX_PENDING_BYTES
        ));
    }
    state::write_bytes_atomic(
        &pending_dir(state_dir),
        &format!("{}.json", pending.host),
        &bytes,
    )
}

pub fn remove_pending(state_dir: &Path, host: &str) -> Result<(), String> {
    let path = pending_path(state_dir, host);
    let already_absent = match fs::remove_file(&path) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("remove {}: {e}", path.display())),
    };
    // NotFound may be a retry after unlink succeeded but fsync failed.
    let dir = pending_dir(state_dir);
    let dir_file = match fs::File::open(&dir) {
        Ok(file) => file,
        Err(e) if already_absent && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("open {} for fsync: {e}", dir.display())),
    };
    dir_file
        .sync_all()
        .map_err(|e| format!("fsync {}: {e}", dir.display()))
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
/// The center only needs to prove two facts about the document it will hand to
/// the node: it is exactly one YAML document, and its top-level `name` and
/// `managed_by` scalars are exactly the claim. Everything else, including flow
/// mappings such as `repo: {owner: me, name: app}` and block sequences under
/// `labels`, is left to the node's YAML decoder and preserved byte-for-byte.
///
/// The scan is deliberately conservative: quoted/complex top-level keys,
/// merge keys, anchors and aliases are refused rather than interpreted, so no
/// second document or duplicate key can be hidden from this check and then be
/// seen by the node.
pub fn validate_profile_doc(name: &str, yaml: &str) -> Result<String, String> {
    validate_profile_name(name)?;
    // Go's YAML decoder sees these as line breaks, but this scan only sees
    // LF/CRLF. Check the original bytes before adding a final newline.
    if yaml.contains(['\u{85}', '\u{2028}', '\u{2029}'])
        || yaml
            .match_indices('\r')
            .any(|(index, _)| yaml.as_bytes().get(index + 1) != Some(&b'\n'))
    {
        return Err("profile document must use LF or CRLF line breaks".into());
    }
    if yaml.trim().is_empty() {
        return Err("profile document is empty".into());
    }
    let doc = canonical_document(yaml);
    let mut keys = BTreeSet::new();
    let mut name_value: Option<String> = None;
    let mut managed_by: Option<String> = None;
    let mut sensitive_scalar_line = false;
    for raw in doc.split('\n') {
        // Match Go's bundle splitter: it compares the line after removing one
        // trailing CR, so a CRLF delimiter is still a delimiter.
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with('\t') {
            // A tab cannot indent a YAML block. Refuse instead of letting the
            // node see a different structure than this scanner did.
            return Err("unexpected top-level content".into());
        }
        if line.starts_with(char::is_whitespace) {
            // A multi-line plain scalar for `name`/`managed_by` could resolve
            // to a different value in the node's decoder, so those keys may
            // not have indented continuation content. Everything else,
            // including block scalar text under other keys, is the node's
            // business.
            if sensitive_scalar_line {
                return Err("unsupported top-level scalar".into());
            }
            continue;
        }
        if line.starts_with("---") || line.starts_with("...") || line.starts_with('%') {
            return Err("profile document may not contain a YAML document marker".into());
        }
        let Some((key, value)) = split_mapping_line(line) else {
            return Err("unexpected top-level content".into());
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            // Quoted keys, explicit keys and merge keys (<<) are refused here:
            // otherwise they could reintroduce a name/owner that this scan
            // cannot see but the node's YAML decoder would.
            return Err("unsupported top-level key".into());
        }
        if matches!(key, "delete" | "prune") {
            return Err("top-level key is not allowed".into());
        }
        if !keys.insert(key.to_string()) {
            return Err("duplicate top-level key".into());
        }
        sensitive_scalar_line = false;
        match key {
            "name" => {
                name_value = Some(parse_top_level_scalar(value)?);
                sensitive_scalar_line = true;
            }
            "managed_by" => {
                managed_by = Some(parse_top_level_scalar(value)?);
                sensitive_scalar_line = true;
            }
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

/// Split a top-level block mapping line at a YAML mapping separator. Unlike
/// `split_once(':')`, this ignores `name:alpha` (a plain scalar in YAML, not a
/// mapping) and only accepts a colon followed by whitespace or end of line.
fn split_mapping_line(line: &str) -> Option<(&str, &str)> {
    for (index, ch) in line.char_indices() {
        if ch != ':' {
            continue;
        }
        let rest = &line[index + 1..];
        if rest.is_empty() || rest.starts_with([' ', '\t']) {
            return Some((&line[..index], rest));
        }
    }
    None
}

/// Parse a scalar attached to a top-level `name` or `managed_by` key. The
/// result must equal a safe profile name or the literal `fleet`, so this parser
/// only needs plain, single-quoted and double-quoted scalars. Anything that
/// could resolve differently (tags, anchors, aliases, block scalars, flow
/// collections) is refused with a fixed message that never echoes the value.
fn parse_top_level_scalar(value: &str) -> Result<String, String> {
    let value = value.trim_start_matches([' ', '\t']);
    if value.is_empty() {
        return Err("unsupported top-level scalar".into());
    }
    if value.starts_with('\'') {
        let (text, rest) = parse_single_quoted(value)?;
        ensure_scalar_tail(rest)?;
        return Ok(text);
    }
    if value.starts_with('"') {
        let (text, rest) = parse_double_quoted(value)?;
        ensure_scalar_tail(rest)?;
        return Ok(text);
    }
    // Plain scalar: a `#` starts a comment only at the start of the value or
    // after whitespace. A value that still contains whitespace or starts with
    // a YAML indicator cannot equal a safe name or `fleet`.
    let mut end = value.len();
    let mut previous_whitespace = true;
    for (index, ch) in value.char_indices() {
        if ch == '#' && previous_whitespace {
            end = index;
            break;
        }
        previous_whitespace = ch.is_whitespace();
    }
    let text = value[..end].trim_end();
    if text.is_empty()
        || text.chars().any(char::is_whitespace)
        || text.starts_with(|ch: char| {
            matches!(
                ch,
                '-' | '?'
                    | ':'
                    | ','
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '>'
                    | '\''
                    | '"'
                    | '%'
                    | '@'
                    | '`'
            )
        })
    {
        return Err("unsupported top-level scalar".into());
    }
    Ok(text.to_string())
}

fn parse_single_quoted(value: &str) -> Result<(String, &str), String> {
    let body = &value[1..];
    let mut parsed = String::new();
    let mut offset = 0;
    while offset < body.len() {
        let ch = body[offset..]
            .chars()
            .next()
            .ok_or_else(|| "unsupported top-level scalar".to_string())?;
        offset += ch.len_utf8();
        if ch == '\'' {
            if body[offset..].starts_with('\'') {
                parsed.push('\'');
                offset += 1;
            } else {
                return Ok((parsed, &body[offset..]));
            }
        } else {
            parsed.push(ch);
        }
    }
    Err("unsupported top-level scalar".into())
}

fn parse_double_quoted(value: &str) -> Result<(String, &str), String> {
    let body = &value[1..];
    let mut parsed = String::new();
    let mut offset = 0;
    while offset < body.len() {
        let ch = body[offset..]
            .chars()
            .next()
            .ok_or_else(|| "unsupported top-level scalar".to_string())?;
        offset += ch.len_utf8();
        match ch {
            '"' => return Ok((parsed, &body[offset..])),
            '\\' => {
                let escape = body[offset..]
                    .chars()
                    .next()
                    .ok_or_else(|| "unsupported top-level scalar".to_string())?;
                offset += escape.len_utf8();
                let decoded = match escape {
                    '0' => '\0',
                    'a' => '\u{7}',
                    'b' => '\u{8}',
                    't' => '\t',
                    'n' => '\n',
                    'v' => '\u{b}',
                    'f' => '\u{c}',
                    'r' => '\r',
                    'e' => '\u{1b}',
                    ' ' => ' ',
                    '"' => '"',
                    '/' => '/',
                    '\\' => '\\',
                    'N' => '\u{85}',
                    '_' => '\u{a0}',
                    'L' => '\u{2028}',
                    'P' => '\u{2029}',
                    'x' => parse_hex_escape(body, &mut offset, 2)?,
                    'u' => parse_hex_escape(body, &mut offset, 4)?,
                    'U' => parse_hex_escape(body, &mut offset, 8)?,
                    _ => return Err("unsupported top-level scalar".into()),
                };
                parsed.push(decoded);
            }
            _ => parsed.push(ch),
        }
    }
    Err("unsupported top-level scalar".into())
}

fn parse_hex_escape(body: &str, offset: &mut usize, digits: usize) -> Result<char, String> {
    let end = offset
        .checked_add(digits)
        .ok_or_else(|| "unsupported top-level scalar".to_string())?;
    let hex = body
        .get(*offset..end)
        .ok_or_else(|| "unsupported top-level scalar".to_string())?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("unsupported top-level scalar".into());
    }
    let value =
        u32::from_str_radix(hex, 16).map_err(|_| "unsupported top-level scalar".to_string())?;
    *offset = end;
    char::from_u32(value).ok_or_else(|| "unsupported top-level scalar".to_string())
}

fn ensure_scalar_tail(rest: &str) -> Result<(), String> {
    let rest = rest.trim_start_matches([' ', '\t']);
    if rest.is_empty() || rest.starts_with('#') {
        Ok(())
    } else {
        Err("unsupported top-level scalar".into())
    }
}

pub fn bundle_from_profiles(profiles: &[PendingProfile]) -> Result<String, String> {
    let mut docs = Vec::with_capacity(profiles.len());
    let mut total = 0usize;
    for profile in profiles {
        let doc = validate_profile_doc(&profile.name, &profile.yaml)?;
        total = total
            .checked_add(doc.len())
            .ok_or_else(|| "content too large".to_string())?;
        if total > MAX_BUNDLE_BYTES {
            // Stop before joining every document into one second allocation.
            return Err("content too large".into());
        }
        docs.push(doc);
    }
    let separators = docs
        .len()
        .saturating_sub(1)
        .checked_mul("---\n".len())
        .ok_or_else(|| "content too large".to_string())?;
    if total
        .checked_add(separators)
        .map(|size| size > MAX_BUNDLE_BYTES)
        .unwrap_or(true)
    {
        return Err("content too large".into());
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

// Count the actual escaped size without allocating a second queue buffer.
struct JsonSize(usize);

impl Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn check_transition_capacity(pending: &PendingFile) -> Result<(), String> {
    let mut size = JsonSize(1); // final newline
    serde_json::to_writer(&mut size, pending)
        .map_err(|e| format!("serialize pending state for {}: {e}", pending.host))?;
    // InFlight may repeat every name (safe ASCII), plus quotes and a comma.
    // Blocked drops InFlight; Applied replaces the old history and converts
    // each pending row to a smaller receipt (no YAML or original_sha).
    let names: usize = pending.profiles.iter().map(|row| row.name.len() + 3).sum();
    if size.0 + names + TRANSITION_OVERHEAD_BYTES > MAX_PENDING_BYTES {
        return Err(format!(
            "host {} pending state exceeds the {MAX_PENDING_BYTES} byte limit with transition reserve; drop it or submit fewer/smaller profiles",
            pending.host
        ));
    }
    Ok(())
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
    if let Some(existing) = existing.as_ref() {
        if existing.status == PendingStatus::InFlight {
            return Err(format!(
                "host {host} has an in-flight dispatch; refusing to replace it"
            ));
        }
    }
    let now = format_rfc3339(now_seconds);
    let mut by_name: BTreeMap<String, PendingProfile> = BTreeMap::new();
    let mut last_applied_at = None;
    let mut last_apply = None;
    if let Some(existing) = existing {
        last_applied_at = existing.last_applied_at;
        last_apply = existing.last_apply;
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
    let pending = PendingFile {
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
    };
    check_transition_capacity(&pending)?;
    Ok(pending)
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
        Err(message) if message == "content too large" => {
            return block_pending(config, &mut pending, now, "content too large".into());
        }
        Err(message) => {
            return block_pending_invalid(config, &mut pending, now, host, &message);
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
                "gha-fleet serve: {}: dry-run request failed: {}",
                host.name,
                api::sanitize_log_detail(host, &message)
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
            Err(message) if message == "content too large" => {
                return block_pending(config, &mut pending, now, "content too large".into());
            }
            Err(message) => {
                return block_pending_invalid(config, &mut pending, now, host, &message);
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
            Err(message) => {
                eprintln!(
                    "gha-fleet serve: {}: filtered dry-run request failed: {}",
                    host.name,
                    api::sanitize_log_detail(host, &message)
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
                "gha-fleet serve: {}: execute request failed: {}",
                host.name,
                api::sanitize_log_detail(host, &message)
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

fn block_pending_invalid(
    config: &FleetConfig,
    pending: &mut PendingFile,
    now: i64,
    host: &HostConfig,
    message: &str,
) -> DispatchResult {
    eprintln!(
        "gha-fleet serve: {}: pending state is invalid: {}",
        host.name,
        api::sanitize_log_detail(host, message)
    );
    block_pending(config, pending, now, "pending state is invalid".into())
}

fn block_pending(
    config: &FleetConfig,
    pending: &mut PendingFile,
    now: i64,
    reason: String,
) -> DispatchResult {
    let reason = if reason.len() > MAX_BLOCK_REASON_BYTES {
        "dispatch blocked".into()
    } else {
        reason
    };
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
            "name:a\nmanaged_by: fleet\n",
            "name: a\n  b\nmanaged_by: fleet\n",
            "name: a\nmanaged_by: fleet\n  b\n",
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
    fn accepts_real_profile_shapes_and_preserves_bytes() {
        // These are the shapes the node's own profile decoder accepts: flow
        // mappings, block mappings, block sequences, labels, resources and
        // paths with colons. The center must not try to parse them.
        let yaml = "name: alpha\n\
repo: {owner: me, name: app}\n\
service: {name: gha-alpha.service}\n\
runner:\n  labels: [self-hosted, linux, x64]\n  resources:\n    cpu: 4\n\
docker:\n  env:\n    IMAGE: registry.example:5000/app\n  volumes:\n    - /var/run/docker.sock:/var/run/docker.sock\n\
paths:\n  workdir: /srv/runner\n\
managed_by: fleet\n";
        let canonical = validate_profile_doc("alpha", yaml).unwrap();
        assert_eq!(canonical, yaml, "validated bytes must not be normalized");

        let crlf = yaml.replace('\n', "\r\n");
        assert_eq!(
            validate_profile_doc("alpha", &crlf).unwrap(),
            crlf,
            "CRLF bytes must survive validation"
        );
        assert_eq!(
            validate_profile_doc("alpha", "name: \"alpha\"\nmanaged_by: 'fleet' # ok\n").unwrap(),
            "name: \"alpha\"\nmanaged_by: 'fleet' # ok\n"
        );
        // Go's splitter treats `---\r` as a delimiter, so the validator must
        // reject it on both LF and CRLF documents.
        for bad in [
            "name: alpha\nmanaged_by: fleet\n---\n",
            "name: alpha\r\nmanaged_by: fleet\r\n---\r\n",
        ] {
            assert!(validate_profile_doc("alpha", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rejects_extra_documents_hidden_by_non_lf_yaml_line_breaks() {
        for separator in ['\r', '\u{85}', '\u{2028}', '\u{2029}'] {
            // The custom LF-only scanner used to skip the entire extra document as a comment.
            let yaml = format!(
                "name: alpha\nmanaged_by: fleet\n# comment{separator}---{separator}name: beta\n"
            );
            assert!(validate_profile_doc("alpha", &yaml).is_err(), "{yaml:?}");
        }
        assert!(validate_profile_doc("alpha", "name: alpha\nmanaged_by: fleet\r").is_err());
    }

    #[test]
    fn merge_and_load_refuse_oversized_queues_before_parsing() {
        let state = temp_state("oversize-load");
        let dir = pending_dir(&state);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s1.json");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_PENDING_BYTES as u64 + 1).unwrap();
        let error = load_pending(&state, "s1").unwrap_err();
        assert!(error.contains("exceeding"), "{error}");
        fs::remove_dir_all(state).unwrap();

        let big = PendingProfile {
            name: "big".into(),
            yaml: "x".repeat(MAX_PENDING_BYTES),
            action: "create".into(),
            original_sha: ABSENT_SHA.into(),
            new_sha: "a".repeat(64),
        };
        let error = merge_pending(None, "s1", "abcdef123", false, vec![big], 1).unwrap_err();
        assert!(error.contains("byte limit"), "{error}");
    }

    #[test]
    fn save_pending_propagates_directory_failures() {
        let state = temp_state("save-fail");
        // A regular file where the pending directory belongs makes the strict
        // directory creation/sync path fail; the caller must see that error
        // rather than treating the write as durable.
        fs::write(state.join("pending"), "not a directory").unwrap();
        let pending = merge_pending(
            None,
            "s1",
            "abcdef123",
            false,
            vec![create_row("a")],
            1_800_000_000,
        )
        .unwrap();
        let error = save_pending(&state, &pending).unwrap_err();
        assert!(error.contains("pending"), "{error}");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn drop_retries_directory_sync_even_when_the_pending_file_is_gone() {
        use std::os::unix::fs::PermissionsExt;

        // Root can open the directory even without read permission.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let state = temp_state("drop-retry");
        let dir = pending_dir(&state);
        fs::create_dir(&dir).unwrap();
        fs::write(pending_path(&state, "s1"), "pending").unwrap();
        let permissions = fs::metadata(&dir).unwrap().permissions();
        // The entry can be unlinked, but opening the directory for fsync fails.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
        let first = remove_pending(&state, "s1");
        let unlinked = !pending_path(&state, "s1").exists();
        let retry = remove_pending(&state, "s1");
        fs::set_permissions(&dir, permissions).unwrap();
        remove_pending(&state, "s1").unwrap();
        fs::remove_dir_all(state).unwrap();

        assert!(first.unwrap_err().contains("fsync"));
        assert!(unlinked);
        assert!(retry.unwrap_err().contains("fsync"));
    }

    #[test]
    fn merge_reserves_room_to_persist_a_blocked_queue_near_the_limit() {
        let state = temp_state("transition-room");
        let config = test_config(state.clone());
        let now = 1_800_000_000;
        let template = create_row("a");
        let base =
            merge_pending(None, "s1", "abcdef123", false, vec![template.clone()], now).unwrap();
        let base_size = serde_json::to_vec(&base).unwrap().len() + 1;
        let sized_row = |size: usize| {
            let padding = "x".repeat(size - base_size - 3); // `#`, text, escaped newline
            row(
                "a",
                &format!("{}#{padding}\n", template.yaml),
                "create",
                ABSENT_SHA,
            )
        };

        // This leaves one byte less than the 33-byte "content too large" transition.
        let near = sized_row(MAX_PENDING_BYTES - 32);
        let error = merge_pending(None, "s1", "abcdef123", false, vec![near], now)
            .err()
            .expect("admission must leave room for the blocked state");
        assert!(error.contains("byte limit"), "{error}");

        let fits = sized_row(MAX_PENDING_BYTES - 4096);
        save_pending_file(&config, vec![fits], false);
        let result = dispatch_pending(&config, &config.hosts["s1"], &Fake::new(0, vec![]));
        assert_eq!(
            result,
            DispatchResult::Blocked {
                reason: "content too large".into()
            }
        );
        let blocked = load_pending(&state, "s1").unwrap().unwrap();
        assert_eq!(blocked.status, PendingStatus::Blocked);
        let size = fs::metadata(pending_path(&state, "s1")).unwrap().len() as usize;
        assert!(size > MAX_PENDING_BYTES - 4096 && size <= MAX_PENDING_BYTES);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn bounded_repeated_submits_keep_prior_queue_and_stop_growing() {
        let state = temp_state("bounded-repeat");
        let config = test_config(state.clone());
        let mut current: Option<PendingFile> = None;
        let mut accepted = 0usize;
        let mut error = String::new();
        for index in 0..32 {
            let name = format!("p{index}");
            let yaml = format!(
                "name: {name}\nmanaged_by: fleet\n#{}\n",
                "x".repeat(1024 * 1024)
            );
            let row = PendingProfile {
                name: name.clone(),
                new_sha: sha256_hex(yaml.as_bytes()),
                yaml,
                action: "create".into(),
                original_sha: ABSENT_SHA.into(),
            };
            match merge_pending(
                current.take(),
                "s1",
                "abcdef123",
                false,
                vec![row],
                1_800_000_000 + index,
            ) {
                Ok(next) => {
                    save_pending(&config.state_dir, &next).unwrap();
                    current = Some(next);
                    accepted += 1;
                }
                Err(message) => {
                    error = message;
                    break;
                }
            }
        }
        assert!(accepted > 0, "{error}");
        assert!(
            accepted < 32,
            "repeated submits grew without a bound: {accepted}"
        );
        assert!(error.contains("byte limit"), "{error}");
        let kept = load_pending(&config.state_dir, "s1").unwrap().unwrap();
        assert_eq!(kept.profiles.len(), accepted);
        assert_eq!(kept.status, PendingStatus::Pending);
        fs::remove_dir_all(state).unwrap();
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
    fn aggregate_bundle_over_limit_is_blocked_without_exec() {
        let state = temp_state("oversized-aggregate");
        let config = test_config(state.clone());
        let mut first = String::from("name: first\nmanaged_by: fleet\n#");
        first.push_str(&"x".repeat(MAX_BUNDLE_BYTES / 2));
        let mut second = String::from("name: second\nmanaged_by: fleet\n#");
        second.push_str(&"y".repeat(MAX_BUNDLE_BYTES / 2));
        let rows = vec![
            row("first", &first, "create", ABSENT_SHA),
            row("second", &second, "create", ABSENT_SHA),
        ];
        assert!(first.len() + second.len() > MAX_BUNDLE_BYTES);
        write_snapshot(&config, &[]);
        save_pending_file(&config, rows, false);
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
