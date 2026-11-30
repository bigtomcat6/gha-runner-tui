//! Offline CLI tests for deferred apply, center gate/submit/pending and the
//! secure wrapper. No real SSH, journal or node is used.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{FakeHost, MockApi, TestEnv};
use gha_fleet::hash::sha256_hex;
use serde_json::{json, Value};

fn code(output: &std::process::Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn snapshot(profiles: &[(&str, &str)]) -> Value {
    json!({
        "observed_at": "2026-11-30T00:00:00Z",
        "profiles": profiles
            .iter()
            .map(|(name, sha)| json!({"name": name, "sha256": sha}))
            .collect::<Vec<_>>(),
    })
}

fn write_profiles_snapshot(env: &TestEnv, host: &str, profiles: Value) {
    let dir = env.state.join("snapshots");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{host}.profiles.json")),
        serde_json::to_string(&profiles).unwrap(),
    )
    .unwrap();
}

fn gate_response(state: &str, remaining: Option<i64>, profiles: Value) -> String {
    json!({
        "host": "s1",
        "state": state,
        "run_remaining_seconds": remaining,
        "snapshot": profiles,
    })
    .to_string()
}

fn init_git(dir: &Path) -> String {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.invalid"]);
    run(&["config", "user.name", "test"]);
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "fixture"]);
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn center_gate_submit_pending_and_cached_status_round_trip() {
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let profile_yaml = "name: alpha\nmanaged_by: fleet\n";
    let new_sha = sha256_hex(profile_yaml.as_bytes());
    env.write_fake_journal(
        "machine m_s1: state=running remaining=1h0m0s budget-ready=true run-remaining=1h0m0s",
    );
    write_profiles_snapshot(&env, "s1", snapshot(&[]));

    let gate = env.run_yes(&["gate", "s1"], &[]);
    assert_eq!(code(&gate), 0, "{}", stderr(&gate));
    let report: Value = serde_json::from_str(&stdout(&gate)).unwrap();
    assert_eq!(report["state"], "running");
    assert_eq!(report["run_remaining_seconds"], 3600);
    assert!(report["snapshot"]["profiles"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(env.argv_log("s1").is_empty());
    assert!(env.argv_log("center").is_empty());

    let payload = json!({
        "host": "s1",
        "commit": "abcdef123",
        "create_only": false,
        "profiles": [{
            "name": "alpha",
            "yaml": profile_yaml,
            "action": "create",
            "original_sha": "absent",
            "new_sha": new_sha
        }]
    })
    .to_string();
    let submitted = env.run_stdin(&["submit", "s1"], &[], &payload);
    assert_eq!(code(&submitted), 0, "{}", stderr(&submitted));
    assert!(
        stdout(&submitted).contains("\"profiles\":1"),
        "{}",
        stdout(&submitted)
    );

    let pending = env.run_yes(&["pending", "s1"], &[]);
    assert_eq!(code(&pending), 0, "{}", stderr(&pending));
    let text = stdout(&pending);
    assert!(text.contains("alpha: create absent ->"), "{text}");
    assert!(!text.contains("managed_by"), "raw YAML leaked: {text}");

    // status --cached prints the pending line without YAML even though there is
    // no collection snapshot for this host.
    let cached = env.run_yes(&["status", "--cached"], &[]);
    let text = stdout(&cached);
    assert!(text.contains("pending: 1 profile(s)"), "{text}");
    assert!(!text.contains("managed_by"), "raw YAML leaked: {text}");
    let cached_json = env.run_yes(&["status", "--cached", "--json"], &[]);
    assert!(!stdout(&cached_json).contains("managed_by"));
    let json: Value = serde_json::from_str(&stdout(&cached_json)).unwrap();
    assert_eq!(json["hosts"][0]["pending"]["profiles"], 1);
    assert_eq!(json["hosts"][0]["pending"]["status"], "pending");

    let dropped = env.run_yes(&["pending", "drop", "s1"], &[]);
    assert_eq!(code(&dropped), 0, "{}", stderr(&dropped));
    assert!(!env.state.join("pending/s1.json").exists());

    // A duplicate-name/new-document payload is rejected before writing.
    let sneaky = json!({
        "host": "s1",
        "commit": "abcdef123",
        "create_only": false,
        "profiles": [{
            "name": "alpha",
            "yaml": "name: alpha\nmanaged_by: fleet\n---\nname: beta\n",
            "action": "create",
            "original_sha": "absent",
            "new_sha": new_sha
        }]
    })
    .to_string();
    let rejected = env.run_stdin(&["submit", "s1"], &[], &sneaky);
    assert_eq!(code(&rejected), 1, "{}", stderr(&rejected));
    assert!(!env.state.join("pending/s1.json").exists());

    let oversized = env.run_stdin(&["submit", "s1"], &[], &"x".repeat(1024 * 1024 + 1));
    assert_eq!(code(&oversized), 2, "{}", stderr(&oversized));
    assert!(!env.state.join("pending/s1.json").exists());
}

#[test]
fn apply_defer_sleeping_submits_and_never_connects_to_the_node() {
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    env.set_center_ssh("center");
    let profile_yaml = "name: alpha\nmanaged_by: fleet\n";
    let new_sha = sha256_hex(profile_yaml.as_bytes());
    env.write_profile("s1", "alpha", profile_yaml);
    write_profiles_snapshot(&env, "s1", snapshot(&[]));
    env.write_response(
        "center",
        "gate",
        &gate_response("sleeping", None, snapshot(&[])),
    )
    .write_response(
        "center",
        "submit",
        r#"{"host":"s1","profiles":1,"status":"pending"}"#,
    );
    let commit = init_git(&env.expected);

    let output = env.run_yes(&["apply", "--host", "s1", "--defer", "--yes"], &[]);
    assert_eq!(
        code(&output),
        0,
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("submitted 1 profile(s) to the center"),
        "{}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains("managed_by") && !stderr(&output).contains("managed_by"),
        "deferred CLI output leaked YAML: {}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        env.argv_log("s1").is_empty(),
        "deferred apply must not connect to the node: {}",
        env.argv_log("s1")
    );
    assert!(env.argv_log("center").contains("CALL center.gate"));
    assert!(env.argv_log("center").contains("CALL center.submit"));
    let payload: Value = serde_json::from_str(&env.actual_stdin("center", "submit")).unwrap();
    assert_eq!(payload["commit"], commit);
    assert_eq!(payload["host"], "s1");
    assert_eq!(payload["profiles"][0]["name"], "alpha");
    assert_eq!(payload["profiles"][0]["action"], "create");
    assert_eq!(payload["profiles"][0]["new_sha"], new_sha);
    assert!(env.actual_stdin("center", "submit").contains("managed_by"));
    assert!(!env.stdin_exists("s1", "apply.preview"));
}

#[test]
fn apply_defer_rechecks_the_gate_after_confirmation_and_does_not_enqueue() {
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    env.set_center_ssh("center");
    env.write_profile("s1", "alpha", "name: alpha\nmanaged_by: fleet\n");
    write_profiles_snapshot(&env, "s1", snapshot(&[]));
    // The preview sees the host asleep and prepares a deferred submission.
    // By the time the confirmation would have returned the host is running,
    // so enqueueing would silently do work the preview did not describe.
    env.write_response(
        "center",
        "gate.0",
        &gate_response("sleeping", None, snapshot(&[])),
    )
    .write_response(
        "center",
        "gate.1",
        &gate_response("running", Some(3600), snapshot(&[])),
    )
    .write_response(
        "center",
        "submit",
        r#"{"host":"s1","profiles":1,"status":"pending"}"#,
    );
    init_git(&env.expected);

    let output = env.run_yes(&["apply", "--host", "s1", "--defer", "--yes"], &[]);
    assert_eq!(code(&output), 1, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("became eligible for direct apply"),
        "{}",
        stderr(&output)
    );
    assert!(!env.argv_log("center").contains("CALL center.submit"));
    assert!(env.argv_log("s1").is_empty());
    assert!(!env.state.join("pending/s1.json").exists());
}

#[test]
fn apply_defer_requires_one_explicit_host() {
    let env = TestEnv::new(vec![
        FakeHost::gated("s1", "m_s1", "S1_KEY"),
        FakeHost::gated("s2", "m_s2", "S2_KEY"),
    ]);
    for args in [
        vec!["apply", "--defer", "--yes"],
        vec!["apply", "--host", "all", "--defer", "--yes"],
        vec!["apply", "--host", "s1", "--host", "s2", "--defer", "--yes"],
    ] {
        let output = env.run_yes(&args, &[]);
        assert_eq!(code(&output), 2, "{args:?}: {}", stderr(&output));
        assert!(
            stderr(&output).contains("exactly one explicit --host"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn submit_accepts_real_profile_shapes_without_normalizing_bytes() {
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let yaml = "name: alpha\n\
repo: {owner: me, name: app}\n\
service: {name: gha-alpha.service}\n\
runner:\n  labels: [self-hosted, linux, x64]\n\
docker:\n  env:\n    IMAGE: registry.example:5000/app\n\
resources:\n  memory: 2G\n\
paths:\n  state: /var/lib/gha-runner-tui/state/alpha.json\n\
managed_by: fleet\n";
    write_profiles_snapshot(&env, "s1", snapshot(&[]));
    let payload = json!({
        "host": "s1",
        "commit": "abcdef123",
        "create_only": false,
        "profiles": [{
            "name": "alpha",
            "yaml": yaml,
            "action": "create",
            "original_sha": "absent",
            "new_sha": sha256_hex(yaml.as_bytes()),
        }]
    })
    .to_string();
    let output = env.run_stdin(&["submit", "s1"], &[], &payload);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let pending = env.run_yes(&["pending", "s1"], &[]);
    assert_eq!(code(&pending), 0, "{}", stderr(&pending));
    let text = stdout(&pending);
    assert!(text.contains("alpha: create absent ->"), "{text}");
    assert!(!text.contains("managed_by"), "raw YAML leaked: {text}");
}

#[test]
fn apply_defer_create_only_refuses_updates_before_submit() {
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    env.set_center_ssh("center");
    let old_yaml = "name: alpha\nmanaged_by: fleet\n";
    let old_sha = sha256_hex(old_yaml.as_bytes());
    env.write_profile("s1", "alpha", "name: alpha\nmanaged_by: fleet\n# changed\n");
    write_profiles_snapshot(&env, "s1", snapshot(&[("alpha", &old_sha)]));
    env.write_response(
        "center",
        "gate",
        &gate_response("running", Some(60), snapshot(&[("alpha", &old_sha)])),
    );
    init_git(&env.expected);

    let output = env.run_yes(
        &["apply", "--host", "s1", "--defer", "--create-only", "--yes"],
        &[],
    );
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("alpha: update"),
        "{}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains("refusing --create-only"),
        "{}",
        stderr(&output)
    );
    assert!(!env.argv_log("center").contains("CALL center.submit"));
    assert!(env.argv_log("s1").is_empty());
}

#[test]
fn apply_defer_without_a_snapshot_rejects_before_submit() {
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    env.set_center_ssh("center");
    env.write_profile("s1", "alpha", "name: alpha\nmanaged_by: fleet\n");
    env.write_response(
        "center",
        "gate",
        &json!({
            "host": "s1",
            "state": "sleeping",
            "run_remaining_seconds": null,
            "snapshot": null,
        })
        .to_string(),
    );
    init_git(&env.expected);
    let output = env.run_yes(&["apply", "--host", "s1", "--defer", "--yes"], &[]);
    assert_eq!(code(&output), 1, "stderr: {}", stderr(&output));
    assert!(
        stdout(&output).contains("no center snapshot"),
        "{}",
        stdout(&output)
    );
    assert!(!env.argv_log("center").contains("CALL center.submit"));
    assert!(env.argv_log("s1").is_empty());
}

#[test]
fn apply_defer_direct_path_reuses_the_existing_preview_and_apply_flow() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    api.set_route(
        "GET",
        "/v1/machines/m_s1",
        "200 OK",
        r#"{"id":"m_s1","state":"running"}"#,
    );
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    env.set_center_ssh("center");
    env.write_profile("s1", "a-create", "name: a-create\nmanaged_by: fleet\n");
    env.write_response(
        "center",
        "gate",
        &gate_response("running", Some(1200), Value::Null),
    );
    env.write_response_file("s1", "apply.preview", &common::fixture("plan-mixed.json"))
        .write_response_file("s1", "apply.execute", &common::fixture("execute-ok.json"));

    let output = env.run_yes(
        &["apply", "--host", "s1", "--defer", "--yes"],
        &[
            ("S1_KEY", "secret"),
            ("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str()),
        ],
    );
    assert_eq!(
        code(&output),
        0,
        "stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    let log = env.argv_log("s1");
    assert!(log.contains("CALL s1.apply.preview"), "{log}");
    assert!(log.contains("CALL s1.apply.execute"), "{log}");
    let center_log = env.argv_log("center");
    assert_eq!(center_log.matches("CALL center.gate\n").count(), 3);
    assert!(!center_log.contains("CALL center.submit"));
}

#[test]
fn apply_defer_direct_path_stops_if_the_gate_closes_before_either_ssh() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    for preview_allowed in [false, true] {
        let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
        env.set_center_ssh("center");
        env.write_profile("s1", "a-create", "name: a-create\nmanaged_by: fleet\n");
        let running = gate_response("running", Some(1200), Value::Null);
        let closed = gate_response("running", Some(1199), Value::Null);
        env.write_response("center", "gate.0", &running)
            .write_response(
                "center",
                "gate.1",
                if preview_allowed { &running } else { &closed },
            )
            .write_response("center", "gate.2", &closed)
            .write_response_file("s1", "apply.preview", &common::fixture("plan-mixed.json"))
            .write_response_file("s1", "apply.execute", &common::fixture("execute-ok.json"));

        let output = env.run_yes(
            &["apply", "--host", "s1", "--defer", "--yes"],
            &[
                ("S1_KEY", "secret"),
                ("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str()),
            ],
        );
        assert_eq!(code(&output), 1, "{}\n{}", stdout(&output), stderr(&output));
        assert!(stdout(&output).contains("no longer eligible for direct apply"));
        let node_log = env.argv_log("s1");
        assert_eq!(node_log.contains("CALL s1.apply.preview"), preview_allowed);
        assert!(!node_log.contains("CALL s1.apply.execute"));
        assert!(!env.argv_log("center").contains("CALL center.submit"));
    }
}

#[test]
fn documented_sudoers_rules_are_valid() {
    // `visudo` is part of the deployment target; skip only when the local
    // development host does not have it. Every rule documented in the wrapper
    // is rendered with concrete values and parsed as one sudoers file.
    if Command::new("visudo").arg("-V").output().is_err() {
        return;
    }
    let template = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/gha-fleet-wrapper"),
    )
    .unwrap();
    let rules: Vec<String> = template
        .lines()
        .filter_map(|line| {
            let rule = line.trim().strip_prefix('#')?.trim();
            if !rule.contains("NOPASSWD:") {
                return None;
            }
            Some(
                rule.replace("<ssh-user>", "alice")
                    .replace("<sha>", "abc123")
                    .replace("<host>", "s1"),
            )
        })
        .collect();
    assert!(rules.len() >= 6, "{rules:#?}");
    let mut child = Command::new("visudo")
        .args(["-c", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{}\n", rules.join("\n")).as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "visudo rejected documented rules: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn wrapper_rejects_unknown_forms_and_enforces_fixed_context_and_size_bound() {
    let root = std::env::temp_dir().join(format!(
        "gha-fleet-wrapper-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let template = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/gha-fleet-wrapper"),
    )
    .unwrap();
    let sudo = root.join("fake-sudo");
    std::fs::write(
        &sudo,
        "#!/bin/sh\n\
         { echo CALL; for a in \"$@\"; do printf 'ARG %s\\n' \"$a\"; done; } >> \"$SUDO_LOG\"\n\
         if [ -n \"${SUDO_STDIN_LOG-}\" ]; then cat > \"$SUDO_STDIN_LOG\"; fi\n\
         exit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&sudo).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&sudo, perms).unwrap();
    }
    let script = root.join("gha-fleet");
    std::fs::write(
        &script,
        template
            .replace("@SUDO@", sudo.to_str().unwrap())
            .replace("@BIN@", "/opt/gha-fleet/test/gha-fleet"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }
    let log = root.join("calls.log");
    let stdin_log = root.join("stdin.log");
    let run = |args: &[&str], input: Option<&[u8]>| {
        let mut command = Command::new(&script);
        command
            .args(args)
            .env("SUDO_LOG", &log)
            .env("SUDO_STDIN_LOG", &stdin_log)
            .env("GHA_FLEET_DIR", "/tmp/evil")
            .env("BIN", "/tmp/evil")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            use std::io::Write as _;
            // The wrapper intentionally stops reading at the 1 MiB + 1 bound,
            // so a larger test write ends with EPIPE.
            let _ = child.stdin.take().unwrap().write_all(input);
        }
        child.wait().unwrap()
    };

    assert!(!run(&["apply", "--force"], None).success());
    assert!(!run(&["status"], None).success());
    assert!(!run(&["status", "--cached", "extra"], None).success());
    assert!(!run(&["gate", "../x"], None).success());
    assert!(!run(&["pending", "drop", "s1", "x"], None).success());
    assert!(run(&["gate", "s1"], None).success());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("ARG -n\n"), "{calls}");
    assert!(
        !calls.contains("ARG -u\n"),
        "gate must run as root: {calls}"
    );
    assert!(
        calls.contains("ARG /opt/gha-fleet/test/gha-fleet\n"),
        "{calls}"
    );
    assert!(
        calls.contains("ARG --dir\nARG /etc/gha-fleet\nARG gate\nARG s1\n"),
        "{calls}"
    );
    assert!(!calls.contains("/tmp/evil"), "caller env leaked: {calls}");

    std::fs::write(&log, "").unwrap();
    assert!(run(&["submit", "s1"], Some(&vec![b'x'; 2 * 1024 * 1024])).success());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("ARG -u\nARG gha-fleet\n"), "{calls}");
    assert!(calls.contains("ARG submit\nARG s1\n"), "{calls}");
    assert_eq!(
        std::fs::metadata(&stdin_log).unwrap().len(),
        1024 * 1024 + 1
    );
    assert!(!calls.contains("/tmp/evil"), "caller env leaked: {calls}");

    std::fs::write(&log, "").unwrap();
    assert!(run(&["status", "--cached"], None).success());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("ARG -u\nARG gha-fleet\n"), "{calls}");
    assert!(calls.contains("ARG status\nARG --cached\n"), "{calls}");

    std::fs::write(&log, "").unwrap();
    assert!(run(&["pending", "drop", "s1"], None).success());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("ARG pending\nARG drop\nARG s1\n"), "{calls}");
    assert!(!calls.contains("ARG -u\nARG root"), "{calls}");
}
