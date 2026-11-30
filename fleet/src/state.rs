//! Local expected-state files and T4 snapshots.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bundle::{read_host_dir, Bundle, BundleState};
use crate::contract::ExportProfile;

/// Process-wide counter for unique staging file names in atomic writes.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct ExpectedState {
    root: PathBuf,
}

impl ExpectedState {
    pub fn new(root: PathBuf) -> Self {
        ExpectedState { root }
    }

    pub fn root_path(&self) -> &Path {
        &self.root
    }

    pub fn profiles_dir(&self, host: &str) -> PathBuf {
        self.root.join("hosts").join(host).join("profiles")
    }

    pub fn read_bundle(&self, host: &str) -> Result<(BundleState, Bundle), String> {
        read_host_dir(&self.profiles_dir(host))
    }
}

/// Validate a profile name received from the node before using it as a local
/// file name. The node's contract only produces plain names; anything that can
/// escape the profiles directory is rejected.
pub fn validate_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("profile name is empty".into());
    }
    if name == "." || name == ".." {
        return Err(format!("profile name {name:?} is not a valid file name"));
    }
    if name.starts_with('-') {
        return Err(format!("profile name {name:?} must not start with '-'"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!(
            "profile name {name:?} may contain only [A-Za-z0-9._-]"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportAction {
    Create,
    Overwrite,
    Unchanged,
}

#[derive(Debug, Clone)]
pub struct ImportWrite {
    pub name: String,
    pub yaml: String,
    pub action: ImportAction,
}

#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub writes: Vec<ImportWrite>,
    /// Files already in the local profiles directory that the export did not
    /// contain. They are reported, never deleted.
    pub local_only: Vec<String>,
}

/// Validate a whole export and work out exactly what would be written.
pub fn plan_import(
    root: &Path,
    host: &str,
    profiles: &[ExportProfile],
    force: bool,
) -> Result<ImportPlan, String> {
    let dir = root.join("hosts").join(host).join("profiles");
    let existing = read_existing_entries(&dir)?;
    // Profile names are used as file-name stems. A case-insensitive filesystem
    // would map two names that differ only by case (and the predictable staging
    // names) onto one file, so refuse both duplicate exports and an existing
    // local file whose name differs only by case from the requested one.

    let mut names = std::collections::BTreeSet::new();
    let mut folded_names = std::collections::BTreeMap::new();
    let mut writes = Vec::new();
    for profile in profiles {
        validate_profile_name(&profile.name)?;
        if !names.insert(profile.name.clone()) {
            return Err(format!(
                "export for host {host} contains duplicate profile name {:?}",
                profile.name
            ));
        }
        let folded = profile.name.to_ascii_lowercase();
        if let Some(previous) = folded_names.insert(folded, profile.name.clone()) {
            return Err(format!(
                "export for host {host} contains profile names {:?} and {:?} that differ \
                 only by case; case-insensitive filesystems cannot store both",
                previous, profile.name
            ));
        }
        if profile.owner != "fleet" {
            return Err(format!(
                "export for host {host} returned profile {:?} with owner {:?}; \
                 a fleet import must contain only fleet-owned profiles",
                profile.name, profile.owner
            ));
        }
        let file_name = format!("{}.yaml", profile.name);
        let case_collision = existing.iter().find(|(existing_name, _)| {
            existing_name != &file_name && existing_name.eq_ignore_ascii_case(&file_name)
        });
        if let Some((existing_name, _)) = case_collision {
            return Err(format!(
                "local file {} differs only by case from the exported file {file_name}; \
                 refusing import on a case-insensitive filesystem",
                dir.join(existing_name).display()
            ));
        }
        let path = dir.join(&file_name);
        let action = match fs::read_to_string(&path) {
            Ok(existing) if existing == profile.yaml => ImportAction::Unchanged,
            Ok(_) => {
                if !force {
                    return Err(format!(
                        "local file {} differs from the node export; rerun with --force to overwrite",
                        path.display()
                    ));
                }
                ImportAction::Overwrite
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ImportAction::Create,
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        writes.push(ImportWrite {
            name: profile.name.clone(),
            yaml: profile.yaml.clone(),
            action,
        });
    }

    let mut local_only = Vec::new();
    for (name, is_file) in &existing {
        if !is_file {
            continue;
        }
        let Some(stem) = name.strip_suffix(".yaml") else {
            continue;
        };
        if !names.contains(stem) {
            local_only.push(stem.to_string());
        }
    }
    local_only.sort();
    Ok(ImportPlan { writes, local_only })
}

fn read_existing_entries(dir: &Path) -> Result<Vec<(String, bool)>, String> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            let mut found = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_file = entry
                    .file_type()
                    .map_err(|e| format!("stat {}: {e}", entry.path().display()))?
                    .is_file();
                found.push((name, is_file));
            }
            found.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(found)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("read {}: {e}", dir.display())),
    }
}

/// Stage all writes as temporary files, then rename them into place. This
/// keeps a failed preflight from touching any existing expected-state file.
/// Staging files are created exclusively: an existing file or symlink at the
/// staging path is refused, never followed or truncated, and cleanup only
/// removes staging files this invocation created.
pub fn commit_import(root: &Path, host: &str, plan: &ImportPlan) -> Result<(), String> {
    if plan.writes.is_empty() {
        fs::create_dir_all(root.join("hosts").join(host).join("profiles"))
            .map_err(|e| format!("create expected-state directory for {host}: {e}"))?;
        return Ok(());
    }
    let dir = root.join("hosts").join(host).join("profiles");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let mut staged = Vec::new();
    for write in &plan.writes {
        if write.action == ImportAction::Unchanged {
            continue;
        }
        let final_path = dir.join(format!("{}.yaml", write.name));
        let temp_path = dir.join(format!(".{}.yaml.gha-fleet-tmp", write.name));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => file,
            Err(e) => {
                remove_staged(&staged);
                return Err(format!(
                    "create staging file {}: {e}; it is a leftover or a symlink and was \
                     not overwritten or removed",
                    temp_path.display()
                ));
            }
        };
        let write_result = file
            .write_all(write.yaml.as_bytes())
            .and_then(|_| file.sync_all());
        drop(file);
        if let Err(e) = write_result {
            remove_staged(&staged);
            let _ = fs::remove_file(&temp_path);
            return Err(format!("write {}: {e}", temp_path.display()));
        }
        staged.push((temp_path, final_path));
    }
    for (i, (temp, final_path)) in staged.iter().enumerate() {
        if let Err(e) = fs::rename(temp, final_path) {
            remove_staged(&staged[i..]);
            return Err(format!(
                "rename {} to {}: {e}; earlier renames were not rolled back",
                temp.display(),
                final_path.display()
            ));
        }
    }
    Ok(())
}

fn remove_staged(staged: &[(PathBuf, PathBuf)]) {
    for (path, _) in staged {
        let _ = fs::remove_file(path);
    }
}

pub fn snapshot_path(state_dir: &Path, host: &str) -> PathBuf {
    state_dir.join("snapshots").join(format!("{host}.json"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub last_ok: Option<SnapshotOk>,
    #[serde(default)]
    pub last_attempt: Option<SnapshotAttempt>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotOk {
    #[serde(default)]
    pub observed_at: String,
    #[serde(default)]
    pub status: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotAttempt {
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub reachability: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// Hashes only: the observed fleet profiles for one host. Unlike a full
/// snapshot this file is only replaced by a complete, authoritative export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilesSnapshot {
    pub observed_at: String,
    pub profiles: Vec<ProfileHash>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileHash {
    pub name: String,
    pub sha256: String,
}

pub fn profiles_snapshot_path(state_dir: &Path, host: &str) -> PathBuf {
    state_dir
        .join("snapshots")
        .join(format!("{host}.profiles.json"))
}

pub fn load_profiles_snapshot(
    state_dir: &Path,
    host: &str,
) -> Result<Option<ProfilesSnapshot>, String> {
    let path = profiles_snapshot_path(state_dir, host);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let snapshot: ProfilesSnapshot =
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(Some(snapshot))
}

pub fn write_profiles_snapshot(
    state_dir: &Path,
    host: &str,
    snapshot: &ProfilesSnapshot,
) -> Result<(), String> {
    write_json_atomic(
        &state_dir.join("snapshots"),
        &format!("{host}.profiles.json"),
        snapshot,
    )
}

/// The serve interval the last `serve` process ran with. `status --cached`
/// reads it to decide what "3 periods" means; without a marker the default
/// serve interval applies, so snapshots stay readable across versions.
pub const DEFAULT_SERVE_INTERVAL_SECONDS: u64 = 300;

pub fn serve_interval_path(state_dir: &Path) -> PathBuf {
    state_dir.join("serve.json")
}

pub fn load_serve_interval(state_dir: &Path) -> u64 {
    let path = serve_interval_path(state_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return DEFAULT_SERVE_INTERVAL_SECONDS,
    };
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return DEFAULT_SERVE_INTERVAL_SECONDS,
    };
    value
        .get("interval_seconds")
        .and_then(serde_json::Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_SERVE_INTERVAL_SECONDS)
}

/// `<state_dir>/snapshots/<host>.json`, atomically replaced: a unique staging
/// file in the same directory is written, fsynced and renamed over the target,
/// so a reader never observes a half-written snapshot and the previous content
/// stays visible until the rename.
pub fn write_snapshot(state_dir: &Path, host: &str, snapshot: &Snapshot) -> Result<(), String> {
    write_json_atomic(
        &state_dir.join("snapshots"),
        &format!("{host}.json"),
        snapshot,
    )
}

/// `<state_dir>/serve.json`, written atomically at startup so a crash cannot
/// leave a half-written interval behind.
pub fn write_serve_interval(state_dir: &Path, interval_seconds: u64) -> Result<(), String> {
    let value = json!({ "interval_seconds": interval_seconds });
    write_json_atomic(state_dir, "serve.json", &value)
}

pub(crate) fn write_json_atomic(
    dir: &Path,
    file_name: &str,
    value: &impl serde::Serialize,
) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| format!("serialize {file_name}: {e}"))?;
    bytes.push(b'\n');
    write_bytes_atomic(dir, file_name, &bytes)
}

/// Strict atomic replace used by pending state. A successful return means the
/// bytes, the rename and both affected directory entries have been fsynced.
pub(crate) fn write_bytes_atomic(dir: &Path, file_name: &str, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    // Always fsync the parent directory, even when it already existed. A
    // concurrent creator may have raced with us and left the new directory
    // un-durable; without this sync a crash between the child rename and the
    // next round could lose the entry. The cost is one extra syscall per write
    // and it keeps pending state strictly durable before any mutating POST.
    if let Some(parent) = dir.parent().filter(|path| !path.as_os_str().is_empty()) {
        let parent_file = fs::File::open(parent)
            .map_err(|e| format!("open {} for fsync: {e}", parent.display()))?;
        parent_file
            .sync_all()
            .map_err(|e| format!("fsync {}: {e}", parent.display()))?;
    }
    {
        let dir_file =
            fs::File::open(dir).map_err(|e| format!("open {} for fsync: {e}", dir.display()))?;
        dir_file
            .sync_all()
            .map_err(|e| format!("fsync {}: {e}", dir.display()))?;
    }
    let (temp_path, mut file) = loop {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = dir.join(format!(
            ".{file_name}.{pid}-{counter}.tmp",
            pid = std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => break (temp_path, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Name the stable destination, not the unique staging path: a
            // persistent failure must deduplicate in serve's logs.
            Err(e) => {
                return Err(format!(
                    "create staging file for {}: {e}",
                    dir.join(file_name).display()
                ))
            }
        }
    };
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "write staging file for {}: {e}",
            dir.join(file_name).display()
        ));
    }
    if let Err(e) = fs::rename(&temp_path, dir.join(file_name)) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("rename {}: {e}", dir.join(file_name).display()));
    }
    // Make the rename durable. This second fsync covers the case where the
    // directory existed before we entered but another writer created a sibling
    // staging file in the same window; both renames need to survive a crash.
    let dir_file =
        fs::File::open(dir).map_err(|e| format!("reopen {} for fsync: {e}", dir.display()))?;
    dir_file
        .sync_all()
        .map_err(|e| format!("fsync {} after rename: {e}", dir.display()))?;
    Ok(())
}

pub fn load_snapshot(state_dir: &Path, host: &str) -> Result<Option<Snapshot>, String> {
    let path = snapshot_path(state_dir, host);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let snapshot: Snapshot =
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(Some(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::ExportProfile;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gha-fleet-state-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn profile(name: &str, owner: &str, yaml: &str) -> ExportProfile {
        ExportProfile {
            name: name.into(),
            path: format!("/node/{name}.yaml"),
            owner: owner.into(),
            yaml: yaml.into(),
        }
    }

    #[test]
    fn rejects_unsafe_profile_names() {
        for name in ["", ".", "..", "a/b", "../x", "a b", "-x", "a$b"] {
            assert!(validate_profile_name(name).is_err(), "{name:?}");
        }
        assert!(validate_profile_name("a-b_c.1").is_ok());
    }

    #[test]
    fn plans_and_commits_import_atomically() {
        let root = temp_dir("import");
        let profiles = vec![
            profile("a", "fleet", "name: a\nmanaged_by: fleet\n"),
            profile("b", "fleet", "name: b\nmanaged_by: fleet\n"),
        ];
        let plan = plan_import(&root, "s1", &profiles, false).unwrap();
        assert_eq!(plan.writes.len(), 2);
        assert_eq!(plan.writes[0].action, ImportAction::Create);
        commit_import(&root, "s1", &plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("hosts/s1/profiles/a.yaml")).unwrap(),
            "name: a\nmanaged_by: fleet\n"
        );
        let same = plan_import(&root, "s1", &profiles, false).unwrap();
        assert_eq!(same.writes[0].action, ImportAction::Unchanged);
        let changed = vec![profile(
            "a",
            "fleet",
            "name: a\nmanaged_by: fleet\n# changed\n",
        )];
        assert!(plan_import(&root, "s1", &changed, false).is_err());
        assert!(plan_import(&root, "s1", &changed, true).is_ok());
        fs::write(root.join("hosts/s1/profiles/local-only.yaml"), "x").unwrap();
        let plan = plan_import(&root, "s1", &profiles, false).unwrap();
        assert_eq!(plan.local_only, vec!["local-only"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_and_wrong_owner_are_rejected() {
        let root = temp_dir("dupe");
        let profiles = vec![profile("a", "fleet", "x"), profile("a", "fleet", "y")];
        assert!(plan_import(&root, "s1", &profiles, false).is_err());
        let profiles = vec![profile("a", "local", "x")];
        assert!(plan_import(&root, "s1", &profiles, false).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_case_only_duplicates_before_any_write() {
        let root = temp_dir("case-dupe");
        let profiles = vec![
            profile("Alpha", "fleet", "x\n"),
            profile("alpha", "fleet", "y\n"),
        ];
        let err = plan_import(&root, "s1", &profiles, false).unwrap_err();
        assert!(err.contains("differ"), "{err}");
        assert!(!root.join("hosts/s1/profiles").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_differing_case_existing_file_without_mutation() {
        for name in ["Alpha.yaml", "alpha.YAML", "Alpha.YaMl"] {
            let root = temp_dir("case-existing");
            let dir = root.join("hosts/s1/profiles");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(name), "keep me\n").unwrap();
            let profiles = vec![profile("alpha", "fleet", "new\n")];
            let result = plan_import(&root, "s1", &profiles, true);
            let contents = fs::read_to_string(dir.join(name)).unwrap();
            let names: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            fs::remove_dir_all(root).unwrap();
            assert!(
                matches!(&result, Err(err) if err.contains("differs only by case")),
                "{name}: {result:?}"
            );
            assert_eq!(contents, "keep me\n");
            assert_eq!(names, vec![name]);
        }
    }

    #[test]
    fn rename_failure_cleans_unrenamed_staging_files_for_retry() {
        let root = temp_dir("stage-rename-failure");
        let dir = root.join("hosts/s1/profiles");
        fs::create_dir_all(&dir).unwrap();
        let foreign = dir.join(".foreign.yaml.gha-fleet-tmp");
        fs::write(&foreign, "not ours\n").unwrap();
        let profiles = [
            profile("a", "fleet", "a\n"),
            profile("b", "fleet", "b\n"),
            profile("c", "fleet", "c\n"),
        ];
        let plan = plan_import(&root, "s1", &profiles, false).unwrap();
        // A regular staging file cannot be renamed over a directory on Unix.
        let blocker = dir.join("b.yaml");
        fs::create_dir(&blocker).unwrap();
        let err = commit_import(&root, "s1", &plan).unwrap_err();
        let leftovers: Vec<_> = [".b.yaml.gha-fleet-tmp", ".c.yaml.gha-fleet-tmp"]
            .into_iter()
            .filter(|name| dir.join(name).exists())
            .collect();
        let committed = fs::read_to_string(dir.join("a.yaml")).unwrap();
        let foreign_contents = fs::read_to_string(foreign).unwrap();
        fs::remove_dir(blocker).unwrap();
        let retry = plan_import(&root, "s1", &profiles, false)
            .and_then(|plan| commit_import(&root, "s1", &plan));
        fs::remove_dir_all(root).unwrap();
        assert!(err.starts_with("rename "), "{err}");
        assert_eq!(committed, "a\n");
        assert_eq!(foreign_contents, "not ours\n");
        assert!(leftovers.is_empty(), "staging files remain: {leftovers:?}");
        retry.unwrap();
    }

    #[test]
    fn snapshot_write_replaces_atomically_and_keeps_old_readers_intact() {
        use std::os::unix::fs::MetadataExt;

        let root = temp_dir("snapshot-atomic");
        let first = Snapshot {
            last_ok: Some(SnapshotOk {
                observed_at: "2026-11-27T00:00:00Z".into(),
                status: Some(json!({"profiles": []})),
            }),
            last_attempt: Some(SnapshotAttempt {
                at: "2026-11-27T00:00:00Z".into(),
                reachability: "ok".into(),
                error: None,
            }),
        };
        write_snapshot(&root, "s1", &first).unwrap();
        let path = snapshot_path(&root, "s1");
        let inode_before = fs::metadata(&path).unwrap().ino();
        let old_text = fs::read_to_string(&path).unwrap();
        // A reader that opened the old file must keep seeing the old bytes:
        // the replacement is a rename, never an in-place truncate.
        let old_handle = fs::File::open(&path).unwrap();

        let second = Snapshot {
            last_ok: None,
            last_attempt: Some(SnapshotAttempt {
                at: "2026-11-27T00:01:00Z".into(),
                reachability: "unknown".into(),
                error: Some("status output is not valid JSON".into()),
            }),
        };
        write_snapshot(&root, "s1", &second).unwrap();
        let inode_after = fs::metadata(&path).unwrap().ino();
        let new_text = fs::read_to_string(&path).unwrap();
        let mut opened_old = String::new();
        use std::io::Read as _;
        let mut handle = old_handle;
        handle.read_to_string(&mut opened_old).unwrap();

        let leftovers: Vec<_> = fs::read_dir(root.join("snapshots"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        let parsed: Snapshot = serde_json::from_str(&new_text).unwrap();
        let old_handle_text = opened_old.clone();
        fs::remove_dir_all(root).unwrap();

        assert_ne!(inode_before, inode_after, "file was overwritten in place");
        assert_eq!(old_handle_text, old_text, "old readers saw new bytes");
        assert_eq!(parsed.last_ok, None);
        assert_eq!(parsed.last_attempt.unwrap().reachability, "unknown");
        assert!(leftovers.is_empty(), "staging files remain: {leftovers:?}");
    }

    #[test]
    fn serves_interval_marker_and_defaults() {
        let root = temp_dir("serve-interval");
        assert_eq!(load_serve_interval(&root), DEFAULT_SERVE_INTERVAL_SECONDS);
        write_serve_interval(&root, 45).unwrap();
        assert_eq!(load_serve_interval(&root), 45);
        fs::write(serve_interval_path(&root), "not json").unwrap();
        assert_eq!(load_serve_interval(&root), DEFAULT_SERVE_INTERVAL_SECONDS);
        fs::write(serve_interval_path(&root), r#"{"interval_seconds":0}"#).unwrap();
        assert_eq!(load_serve_interval(&root), DEFAULT_SERVE_INTERVAL_SECONDS);
        fs::write(serve_interval_path(&root), r#"{"interval_seconds":60}"#).unwrap();
        assert_eq!(load_serve_interval(&root), 60);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_refuses_symlink_without_following_or_removing_it() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("stage-symlink");
        let dir = root.join("hosts").join("s1").join("profiles");
        fs::create_dir_all(&dir).unwrap();
        let victim = root.join("victim.txt");
        fs::write(&victim, "do not touch\n").unwrap();
        let temp = dir.join(".a.yaml.gha-fleet-tmp");
        symlink(&victim, &temp).unwrap();

        let profiles = vec![profile("a", "fleet", "a\n")];
        let plan = plan_import(&root, "s1", &profiles, false).unwrap();
        let err = commit_import(&root, "s1", &plan).unwrap_err();
        assert!(err.contains("staging file"), "{err}");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch\n");
        assert!(fs::symlink_metadata(&temp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!dir.join("a.yaml").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staging_refuses_preexisting_temp_file_without_removing_it() {
        let root = temp_dir("stage-file");
        let dir = root.join("hosts").join("s1").join("profiles");
        fs::create_dir_all(&dir).unwrap();
        let temp = dir.join(".b.yaml.gha-fleet-tmp");
        fs::write(&temp, "not ours\n").unwrap();

        let profiles = vec![profile("b", "fleet", "b\n")];
        let plan = plan_import(&root, "s1", &profiles, false).unwrap();
        let err = commit_import(&root, "s1", &plan).unwrap_err();
        assert!(err.contains("staging file"), "{err}");
        assert_eq!(fs::read_to_string(&temp).unwrap(), "not ours\n");
        assert!(!dir.join("b.yaml").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
