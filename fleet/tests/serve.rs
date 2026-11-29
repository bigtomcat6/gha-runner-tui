//! Offline tests for `serve`: api-exec collection, gate fail-closed behaviour,
//! snapshot retention and cached staleness with the actual serve period.

mod common;

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{wait_for, FakeHost, MockApi, TestEnv};
use gha_fleet::time::format_rfc3339;

fn code(output: &std::process::Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

const STATUS_JSON: &str = r#"{"profiles":[],"profile_errors":[]}"#;

fn exec_ok(stdout_text: &str) -> String {
    serde_json::json!({
        "stdout": stdout_text,
        "stderr": "",
        "exitCode": 0,
        "timedOut": false,
        "truncated": false,
    })
    .to_string()
}

fn spawn_serve(env: &TestEnv, api: &MockApi, args: &[&str], key_env: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_gha-fleet"))
        .arg("--dir")
        .arg(&env.expected)
        .args(args)
        .env(
            "PATH",
            format!("{}:{}", env.fake.display(), std::env::var("PATH").unwrap()),
        )
        .env("FAKE_SSH_DIR", env.root.join("responses"))
        .env(key_env, "test-key")
        .env("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve")
}

fn stop(mut child: Child) -> std::process::Output {
    let _ = child.kill();
    child.wait_with_output().expect("collect serve output")
}

fn snapshot_path(env: &TestEnv, host: &str) -> std::path::PathBuf {
    env.state.join("snapshots").join(format!("{host}.json"))
}

#[test]
fn serve_requires_a_gate_and_a_configured_key_for_every_host() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    let output = env.run_yes(&["serve", "--interval-seconds", "1"], &[]);
    assert_eq!(code(&output), 1, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no instabox_machine_id"),
        "{}",
        stderr(&output)
    );

    // A machine id without a key variable name is also refused before any call.
    let mut host = FakeHost::gated("s1", "m_s1", "S1_KEY");
    host.api_key_env = None;
    let env = TestEnv::new(vec![host]);
    let output = env.run_yes(
        &["serve", "--interval-seconds", "1"],
        &[("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str())],
    );
    assert_eq!(code(&output), 1, "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no instabox_api_key_env"),
        "{}",
        stderr(&output)
    );

    // A configured key variable that is missing from the environment is
    // refused too, so systemd fails fast instead of looping on errors.
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let output = env.run_yes(
        &["serve", "--interval-seconds", "1"],
        &[("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str())],
    );
    assert_eq!(code(&output), 1, "{}", stderr(&output));
    assert!(stderr(&output).contains("S1_KEY"), "{}", stderr(&output));
    assert!(api.requests().is_empty());
}

#[test]
fn serve_collects_status_through_api_exec_and_never_uses_ssh() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    api.set_route(
        "GET",
        "/v1/machines/m_s1",
        "200 OK",
        r#"{"id":"m_s1","state":"running"}"#,
    );
    api.set_route(
        "POST",
        "/v1/machines/m_s1/exec",
        "200 OK",
        &exec_ok(STATUS_JSON),
    );
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let child = spawn_serve(&env, &api, &["serve", "--interval-seconds", "1"], "S1_KEY");

    assert!(
        wait_for(Duration::from_secs(15), || snapshot_path(&env, "s1")
            .exists()),
        "serve never wrote a snapshot; requests: {:?}",
        api.requests()
    );
    let output = stop(child);
    let err = stderr(&output);

    let raw = std::fs::read_to_string(snapshot_path(&env, "s1")).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(snapshot["last_attempt"]["reachability"], "ok");
    assert_eq!(
        snapshot["last_ok"]["status"]["profiles"],
        serde_json::json!([])
    );
    assert!(snapshot["last_ok"]["observed_at"].is_string());

    let interval: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(env.state.join("serve.json")).unwrap())
            .unwrap();
    assert_eq!(interval["interval_seconds"], 1);

    // Serve must not touch SSH at all.
    assert!(env.argv_log("s1").is_empty(), "{}", env.argv_log("s1"));

    // The exec command is a single safely quoted, read-only command.
    let expected_cmd = "'sudo' '-n' '/opt/gha-runner-tui/4469c7b/bin/gha-runner-tui' \
                        'status' '--config' '/etc/gha-runner-tui/config-live-20261117.yaml' \
                        '--json' '--no-github'";
    let posts: Vec<_> = api
        .recorded()
        .into_iter()
        .filter(|request| request.method == "POST")
        .collect();
    assert!(!posts.is_empty(), "serve sent no exec request");
    for post in &posts {
        let body: serde_json::Value = serde_json::from_str(&post.body).unwrap();
        assert_eq!(body["cmd"], expected_cmd);
        assert_eq!(body["timeoutSeconds"], 5);
        assert_eq!(body["noHistory"], true);
        assert!(
            post.headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("X-API-Key: test-key")),
            "{}",
            post.headers
        );
    }

    // Logs only state, never the node's raw stdout or credentials.
    assert!(err.contains("s1: ok"), "{err}");
    assert!(!err.contains("profiles"), "raw node output leaked: {err}");
    assert!(!err.contains("test-key"), "api key leaked: {err}");
}

#[test]
fn asleep_or_uncertain_gate_never_sends_an_exec_post() {
    for (tag, gate_body) in [
        ("asleep", r#"{"id":"m_s1","state":"sleeping"}"#),
        ("gate-error", r#"{"id":"m_s1","state":"running"}"#),
    ] {
        let api = MockApi::start(gate_body);
        if tag == "gate-error" {
            api.set_route(
                "GET",
                "/v1/machines/m_s1",
                "500 Internal Server Error",
                r#"{"error":{"code":"boom"},"status":500}"#,
            );
        }
        api.set_route(
            "POST",
            "/v1/machines/m_s1/exec",
            "200 OK",
            &exec_ok(STATUS_JSON),
        );
        let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
        let child = spawn_serve(&env, &api, &["serve", "--interval-seconds", "1"], "S1_KEY");
        assert!(
            wait_for(Duration::from_secs(15), || snapshot_path(&env, "s1")
                .exists()),
            "{tag}: no snapshot; requests: {:?}",
            api.requests()
        );
        let output = stop(child);
        let raw = std::fs::read_to_string(snapshot_path(&env, "s1")).unwrap();
        let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap();

        let posts: Vec<_> = api
            .recorded()
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect();
        assert!(
            posts.is_empty(),
            "{tag}: source POSTed while gated: {:?}",
            posts
        );
        assert_eq!(
            snapshot["last_attempt"]["reachability"],
            if tag == "asleep" { "asleep" } else { "error" }
        );
        assert!(snapshot["last_ok"].is_null(), "{tag}");
        assert!(
            stderr(&output).contains("s1:"),
            "{tag}: stderr: {}",
            stderr(&output)
        );

        // No SSH either: serve is api-exec only.
        assert!(env.argv_log("s1").is_empty());
    }
}

#[test]
fn serve_gate_requires_http_200_and_the_configured_machine_id() {
    for (tag, status_line, body, expected_error) in [
        (
            "mismatch",
            "200 OK",
            r#"{"id":"m_other","state":"running"}"#,
            "machine id mismatch",
        ),
        (
            "missing-id",
            "200 OK",
            r#"{"state":"running"}"#,
            "no machine id",
        ),
        (
            "not-200",
            "202 Accepted",
            r#"{"id":"m_s1","state":"running"}"#,
            "HTTP 202",
        ),
    ] {
        let api = MockApi::start(body);
        api.set_route("GET", "/v1/machines/m_s1", status_line, body);
        api.set_route(
            "POST",
            "/v1/machines/m_s1/exec",
            "200 OK",
            &exec_ok(STATUS_JSON),
        );
        let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
        let child = spawn_serve(&env, &api, &["serve", "--interval-seconds", "1"], "S1_KEY");
        assert!(
            wait_for(Duration::from_secs(15), || snapshot_path(&env, "s1")
                .exists()),
            "{tag}: no snapshot; requests: {:?}",
            api.requests()
        );
        let output = stop(child);
        let snapshot: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snapshot_path(&env, "s1")).unwrap())
                .unwrap();
        let posts: Vec<_> = api
            .recorded()
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect();
        assert!(
            posts.is_empty(),
            "{tag}: serve POSTed without proving the machine identity: {:?}",
            posts
        );
        assert_eq!(snapshot["last_attempt"]["reachability"], "error", "{tag}");
        let error = snapshot["last_attempt"]["error"].as_str().unwrap();
        let logs = stderr(&output);
        assert!(
            !error.contains("m_other") && !logs.contains("m_other"),
            "{tag}: untrusted machine ID leaked: snapshot error: {error}; stderr: {logs}"
        );
        assert!(error.contains(expected_error), "{tag}: {error}");
        assert!(logs.contains(error), "{tag}: {logs}");
    }
}

#[test]
fn a_failed_round_preserves_last_ok_and_only_updates_last_attempt() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    api.set_route(
        "GET",
        "/v1/machines/m_s1",
        "200 OK",
        r#"{"id":"m_s1","state":"running"}"#,
    );
    api.set_route(
        "POST",
        "/v1/machines/m_s1/exec",
        "200 OK",
        &exec_ok(STATUS_JSON),
    );
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let child = spawn_serve(&env, &api, &["serve", "--interval-seconds", "1"], "S1_KEY");
    assert!(
        wait_for(Duration::from_secs(15), || {
            let raw = std::fs::read_to_string(snapshot_path(&env, "s1")).ok();
            raw.map(|text| text.contains("\"reachability\":\"ok\""))
                .unwrap_or(false)
        }),
        "serve never recorded an ok attempt"
    );
    let good: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(snapshot_path(&env, "s1")).unwrap()).unwrap();

    // T4: timedOut (and truncated / non-zero / invalid JSON) must keep the
    // previous last_ok and only replace last_attempt.
    api.set_route(
        "POST",
        "/v1/machines/m_s1/exec",
        "200 OK",
        r#"{"stdout":"","stderr":"","exitCode":124,"timedOut":true,"truncated":false}"#,
    );
    assert!(
        wait_for(Duration::from_secs(15), || {
            let raw = std::fs::read_to_string(snapshot_path(&env, "s1")).ok();
            raw.map(|text| text.contains("\"reachability\":\"unknown\""))
                .unwrap_or(false)
        }),
        "serve never recorded the timed-out round"
    );
    let output = stop(child);
    let raw = std::fs::read_to_string(snapshot_path(&env, "s1")).unwrap();
    let snapshot: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        snapshot["last_ok"], good["last_ok"],
        "last_ok was not preserved"
    );
    assert_eq!(snapshot["last_attempt"]["reachability"], "unknown");
    assert!(
        snapshot["last_attempt"]["error"]
            .as_str()
            .unwrap()
            .contains("did not answer"),
        "{raw}"
    );
    // The state transition log itself is unit-tested (it is emitted just
    // after the snapshot, so a killed child is not guaranteed to flush it).
    let err = stderr(&output);
    assert!(err.contains("s1: ok"), "{err}");
    assert!(!err.contains("profiles"), "raw node output leaked: {err}");
}

#[test]
fn status_cached_staleness_uses_the_actual_serve_period() {
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    let snapshots = env.state.join("snapshots");
    std::fs::create_dir_all(&snapshots).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let write = |age: i64| {
        let observed = format_rfc3339(now - age);
        std::fs::write(
            snapshots.join("s1.json"),
            format!(
                r#"{{"last_ok":{{"observed_at":"{observed}","status":{STATUS_JSON}}},"last_attempt":{{"at":"{observed}","reachability":"ok","error":null}}}}"#
            ),
        )
        .unwrap();
    };

    // Default period is 300s, so 3 periods = 900s: 200s is fresh.
    write(200);
    let output = env.run_yes(&["status", "--cached"], &[]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("last ok"), "{text}");
    assert!(!text.contains("(stale)"), "{text}");

    // A serve run with a 60s period makes 3 periods 180s: 200s is stale.
    std::fs::write(env.state.join("serve.json"), r#"{"interval_seconds":60}"#).unwrap();
    let output = env.run_yes(&["status", "--cached"], &[]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("(stale)"), "{text}");

    // 100s is still inside the 60s period's three-period window.
    write(100);
    let output = env.run_yes(&["status", "--cached"], &[]);
    let text = stdout(&output);
    assert!(!text.contains("(stale)"), "{text}");
    assert!(env.argv_log("s1").is_empty());
}

#[test]
fn argument_errors_for_serve_and_create_only_exit_2_before_any_ssh() {
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    for args in [
        vec!["serve", "--interval-seconds", "0"],
        vec!["serve", "--interval-seconds", "86401"],
        vec!["serve", "--interval-seconds", "x"],
        vec!["serve", "--host", "s1"],
        vec!["serve", "--yes"],
        vec!["status", "--interval-seconds", "60"],
        vec!["apply", "--create-only", "--prune"],
        vec!["status", "--create-only"],
        vec!["plan", "--create-only"],
        vec!["adopt", "--create-only", "--match", "*"],
        vec!["import", "--create-only"],
        vec!["mode", "--create-only", "--match", "*", "1"],
        vec!["restart", "--create-only", "--match", "*"],
    ] {
        let output = env.run_yes(&args, &[]);
        assert_eq!(code(&output), 2, "args {args:?}: {}", stderr(&output));
    }
    assert!(env.argv_log("s1").is_empty());
}

#[test]
fn a_second_serve_refuses_the_existing_lock() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    api.set_route(
        "POST",
        "/v1/machines/m_s1/exec",
        "200 OK",
        &exec_ok(STATUS_JSON),
    );
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let first = spawn_serve(&env, &api, &["serve", "--interval-seconds", "1"], "S1_KEY");
    assert!(
        wait_for(Duration::from_secs(15), || snapshot_path(&env, "s1")
            .exists()),
        "first serve never wrote a snapshot"
    );
    let second = env.run_yes(
        &["serve", "--interval-seconds", "1"],
        &[
            ("S1_KEY", "test-key"),
            ("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str()),
        ],
    );
    let _ = stop(first);
    assert_eq!(code(&second), 1, "{}", stderr(&second));
    assert!(
        stderr(&second).contains("already holds"),
        "{}",
        stderr(&second)
    );
}

#[test]
fn each_round_collects_every_configured_host() {
    let api = MockApi::start(r#"{"id":"m_s1","state":"running"}"#);
    for (machine, key) in [("m_s1", "S1_KEY"), ("m_s2", "S2_KEY")] {
        api.set_route(
            "GET",
            &format!("/v1/machines/{machine}"),
            "200 OK",
            &format!(r#"{{"id":"{machine}","state":"running"}}"#),
        );
        api.set_route(
            "POST",
            &format!("/v1/machines/{machine}/exec"),
            "200 OK",
            &exec_ok(STATUS_JSON),
        );
        let _ = key;
    }
    let env = TestEnv::new(vec![
        FakeHost::gated("s1", "m_s1", "S1_KEY"),
        FakeHost::gated("s2", "m_s2", "S2_KEY"),
    ]);
    let child = spawn_two_serve(&env, &api);
    assert!(
        wait_for(Duration::from_secs(15), || {
            snapshot_path(&env, "s1").exists() && snapshot_path(&env, "s2").exists()
        }),
        "serve did not collect both hosts; requests: {:?}",
        api.requests()
    );
    let output = stop(child);
    assert!(stderr(&output).contains("2 host(s)"), "{}", stderr(&output));
    for host in ["s1", "s2"] {
        let snapshot: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snapshot_path(&env, host)).unwrap())
                .unwrap();
        assert_eq!(snapshot["last_attempt"]["reachability"], "ok", "{host}");
    }
}

fn spawn_two_serve(env: &TestEnv, api: &MockApi) -> Child {
    Command::new(env!("CARGO_BIN_EXE_gha-fleet"))
        .arg("--dir")
        .arg(&env.expected)
        .args(["serve", "--interval-seconds", "1"])
        .env(
            "PATH",
            format!("{}:{}", env.fake.display(), std::env::var("PATH").unwrap()),
        )
        .env("FAKE_SSH_DIR", env.root.join("responses"))
        .env("S1_KEY", "test-key")
        .env("S2_KEY", "test-key")
        .env("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn two-host serve")
}
