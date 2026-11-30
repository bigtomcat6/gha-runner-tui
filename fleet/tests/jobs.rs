//! Offline tests for the F2 `jobs` command and wrapper whitelist.

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{wait_for, FakeHost, MockApi, TestEnv};
use gha_fleet::jobs::{
    write_snapshot, GithubView, HolderView, HostStatusView, HostView, JobsSnapshot, MachineKind,
    MachineView, ProfileView, SNAPSHOT_VERSION,
};
use gha_fleet::jobs_github::{GithubJob, JobStatus};
use gha_fleet::time::format_rfc3339;

fn code(output: &std::process::Output) -> i32 {
    output.status.code().expect("exit code")
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn profile(name: &str) -> ProfileView {
    ProfileView {
        name: name.into(),
        repo: Some("me/app".into()),
        runner_name_prefix: name.into(),
        labels: vec!["linux".into()],
        managed_by: "fleet".into(),
        service_active: "active".into(),
        service_enabled: true,
        admission_mode: Some(1),
        delay_seconds: Some(60),
        loop_state: Some("sleeping".into()),
    }
}

fn status(now: i64, max: u64, occupied: u64, stale: bool) -> HostStatusView {
    HostStatusView {
        observed_at: Some(format_rfc3339(now)),
        stale,
        max_jobs: Some(max),
        occupied: Some(occupied),
        free: (!stale).then_some(max.saturating_sub(occupied)),
        profiles: vec![profile("alpha")],
        ..HostStatusView::default()
    }
}

fn machine(kind: MachineKind, now: i64) -> MachineView {
    MachineView {
        kind,
        state: match kind {
            MachineKind::Running => "running",
            _ => "suspended",
        }
        .into(),
        observed_at: format_rfc3339(now),
        ..MachineView::default()
    }
}

fn running_job() -> GithubJob {
    GithubJob {
        id: 11,
        run_id: Some(1),
        repo: "me/app".into(),
        workflow: "ci".into(),
        name: "build".into(),
        status: JobStatus::InProgress,
        labels: vec!["self-hosted".into(), "linux".into()],
        runner_name: Some("alpha-20261130-120000".into()),
        started_at: Some("2026-11-30T12:00:00Z".into()),
        queued_at: Some("2026-11-30T11:59:00Z".into()),
    }
}

fn queued_job() -> GithubJob {
    GithubJob {
        id: 12,
        run_id: Some(2),
        repo: "me/app".into(),
        workflow: "ci".into(),
        name: "test".into(),
        status: JobStatus::Queued,
        labels: vec!["self-hosted".into(), "linux".into()],
        runner_name: None,
        started_at: None,
        queued_at: Some(format_rfc3339(now() - 120)),
    }
}

fn write(snapshot: &JobsSnapshot, env: &TestEnv) {
    write_snapshot(&env.state, snapshot).unwrap();
}

#[test]
fn jobs_prints_running_mapping_and_queued_eligibility() {
    let env = TestEnv::new(vec![FakeHost::new("s1"), FakeHost::new("s2")]);
    let now = now();
    let mut s1_status = status(now, 2, 1, false);
    s1_status.holders.push(HolderView {
        profile: "alpha".into(),
        runner: "alpha-20261130-120000".into(),
        state: "running".into(),
    });
    let mut s2_status = status(now, 1, 0, true);
    s2_status.profiles = vec![profile("alpha")];
    let snapshot = JobsSnapshot {
        version: SNAPSHOT_VERSION,
        observed_at: format_rfc3339(now),
        github: GithubView {
            token_configured: true,
            jobs: vec![running_job(), queued_job()],
            last_success_at: Some(format_rfc3339(now)),
            ..GithubView::default()
        },
        hosts: vec![
            HostView {
                name: "s1".into(),
                machine: machine(MachineKind::Running, now),
                status: s1_status,
            },
            HostView {
                name: "s2".into(),
                machine: machine(MachineKind::Asleep, now),
                status: s2_status,
            },
        ],
    };
    write(&snapshot, &env);

    let output = env.run_yes(&["jobs"], &[]);
    assert_eq!(code(&output), 0, "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("RUNNING JOBS"), "{text}");
    assert!(text.contains("ci / build"), "{text}");
    assert!(text.contains("s1/alpha"), "{text}");
    assert!(text.contains("QUEUED JOBS"), "{text}");
    assert!(text.contains("ci / test"), "{text}");
    assert!(text.contains("s1: free 1/2 via alpha"), "{text}");
    assert!(text.contains("s2: asleep; may accept when awake"), "{text}");
    assert!(text.contains("snapshot:"), "{text}");
    assert!(!text.contains("token is not configured"), "{text}");
    assert!(!text.contains("(not available)"), "{text}");
}

#[test]
fn cached_jobs_recheck_node_and_machine_age_at_read_time() {
    let env = TestEnv::new(vec![FakeHost::new("s1"), FakeHost::new("s2")]);
    let now = now();
    // s1's recorded stale=false and free slot are older than three serve
    // periods at read time.
    let mut s1_status = status(now - 1000, 1, 0, false);
    s1_status.profiles = vec![profile("alpha")];
    // s2's node status is fresh, but the machine observation is old.
    let mut s2_status = status(now, 1, 0, false);
    s2_status.profiles = vec![profile("alpha")];
    let snapshot = JobsSnapshot {
        version: SNAPSHOT_VERSION,
        observed_at: format_rfc3339(now),
        github: GithubView {
            token_configured: true,
            jobs: vec![queued_job()],
            last_success_at: Some(format_rfc3339(now)),
            ..GithubView::default()
        },
        hosts: vec![
            HostView {
                name: "s1".into(),
                machine: machine(MachineKind::Running, now),
                status: s1_status,
            },
            HostView {
                name: "s2".into(),
                machine: machine(MachineKind::Running, now - 1000),
                status: s2_status,
            },
        ],
    };
    write(&snapshot, &env);

    let output = env.run_yes(&["jobs"], &[]);
    assert_eq!(code(&output), 0, "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("s1: awake; status stale, not free"), "{text}");
    assert!(
        text.contains("s2: unknown (machine state observation is stale"),
        "{text}"
    );
    assert!(!text.contains("free 1/1"), "{text}");
}

#[test]
fn delayed_mode_is_reported_unverified_not_ready() {
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    let now = now();
    let mut delayed = profile("alpha");
    delayed.admission_mode = Some(2);
    delayed.delay_seconds = Some(300);
    let mut job = queued_job();
    job.queued_at = Some(format_rfc3339(now - 400));
    let snapshot = JobsSnapshot {
        version: SNAPSHOT_VERSION,
        observed_at: format_rfc3339(now),
        github: GithubView {
            token_configured: true,
            jobs: vec![job],
            last_success_at: Some(format_rfc3339(now)),
            ..GithubView::default()
        },
        hosts: vec![HostView {
            name: "s1".into(),
            machine: machine(MachineKind::Running, now),
            status: HostStatusView {
                observed_at: Some(format_rfc3339(now)),
                max_jobs: Some(1),
                occupied: Some(0),
                free: Some(1),
                profiles: vec![delayed],
                ..HostStatusView::default()
            },
        }],
    };
    write(&snapshot, &env);

    let output = env.run_yes(&["jobs"], &[]);
    assert_eq!(code(&output), 0, "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("delayed; queue age 40"), "{text}");
    assert!(text.contains("local readiness unverified"), "{text}");
    assert!(!text.contains("free 1/1"), "{text}");
}

#[test]
fn missing_token_is_explicit_and_never_a_false_empty() {
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    let now = now();
    let snapshot = JobsSnapshot {
        version: SNAPSHOT_VERSION,
        observed_at: format_rfc3339(now),
        github: GithubView {
            token_configured: false,
            ..GithubView::default()
        },
        hosts: vec![],
    };
    write(&snapshot, &env);

    let output = env.run_yes(&["jobs"], &[]);
    assert_eq!(code(&output), 0, "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("token is not configured"), "{text}");
    assert!(text.contains("(not available)"), "{text}");
    assert!(!text.contains("(none)"), "{text}");
    assert!(!text.contains("GitHub data:"), "{text}");
}

#[test]
fn failed_poll_keeps_last_success_and_old_rows_visible() {
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    let now = now();
    let old_success = now - 600;
    let snapshot = JobsSnapshot {
        version: SNAPSHOT_VERSION,
        observed_at: format_rfc3339(now),
        github: GithubView {
            token_configured: true,
            jobs: vec![queued_job()],
            last_success_at: Some(format_rfc3339(old_success)),
            last_error: Some("GitHub returned HTTP 500".into()),
            error_at: Some(format_rfc3339(now - 60)),
            ..GithubView::default()
        },
        hosts: vec![],
    };
    write(&snapshot, &env);

    let output = env.run_yes(&["jobs"], &[]);
    assert_eq!(code(&output), 0, "{}", stdout(&output));
    let text = stdout(&output);
    assert!(
        text.contains("GitHub error: GitHub returned HTTP 500"),
        "{text}"
    );
    assert!(
        text.contains(&format!("GitHub data: {}", format_rfc3339(old_success))),
        "{text}"
    );
    assert!(text.contains("(stale)"), "{text}");
    assert!(text.contains("ci / test"), "{text}");
    // The old queued row is still data, not an empty successful scan.
    assert!(!text.contains("QUEUED JOBS\n(none)"), "{text}");
}

#[test]
fn jobs_without_a_snapshot_and_with_extra_arguments() {
    let env = TestEnv::new(vec![FakeHost::new("s1")]);
    let output = env.run_yes(&["jobs"], &[]);
    assert_eq!(code(&output), 0, "{}", stdout(&output));
    assert!(
        stdout(&output).contains("no job snapshot yet"),
        "{}",
        stdout(&output)
    );

    for args in [
        vec!["jobs", "extra"],
        vec!["jobs", "--json"],
        vec!["jobs", "--host", "s1"],
        vec!["jobs", "--cached"],
    ] {
        let output = env.run_yes(&args, &[]);
        assert_eq!(code(&output), 2, "args {args:?}");
    }
}

#[test]
fn serve_worker_writes_the_token_missing_snapshot_without_github_calls() {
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
        &serde_json::json!({
            "stdout": r#"{"complete":true,"profiles":[],"errors":[]}"#,
            "stderr": "",
            "exitCode": 0,
            "timedOut": false,
            "truncated": false,
        })
        .to_string(),
    );
    let env = TestEnv::new(vec![FakeHost::gated("s1", "m_s1", "S1_KEY")]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_gha-fleet"))
        .arg("--dir")
        .arg(&env.expected)
        .args(["serve", "--interval-seconds", "1"])
        .env(
            "PATH",
            format!("{}:{}", env.fake.display(), std::env::var("PATH").unwrap()),
        )
        .env("FAKE_SSH_DIR", env.root.join("responses"))
        .env("S1_KEY", "test-key")
        .env("GHA_FLEET_INSTABOX_API_BASE", api.base.as_str())
        .env_remove("GITHUB_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve");
    let jobs_path = env.state.join("jobs.json");
    assert!(
        wait_for(Duration::from_secs(15), || {
            std::fs::read_to_string(&jobs_path)
                .ok()
                .map(|text| text.contains(r#""token_configured":false"#))
                .unwrap_or(false)
        }),
        "serve did not write the F2 snapshot"
    );
    let text = std::fs::read_to_string(&jobs_path).unwrap();
    let snapshot: JobsSnapshot = serde_json::from_str(&text).unwrap();
    assert!(!snapshot.github.token_configured);
    assert!(snapshot.github.jobs.is_empty());
    assert!(snapshot.github.last_success_at.is_none());
    assert!(
        snapshot.github.last_error.is_none(),
        "an absent token is not a GitHub failure: {text}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn wrapper_allows_only_the_exact_jobs_command() {
    let deploy = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy");
    let wrapper = std::fs::read_dir(&deploy)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| !name.ends_with(".service"))
                .unwrap_or(false)
        })
        .expect("wrapper template");
    let text = std::fs::read_to_string(wrapper).unwrap();
    assert!(
        text.contains("    jobs)\n        [ \"$#\" -eq 1 ] || usage\n        run_as_user jobs\n"),
        "{text}"
    );
    assert!(text.contains("jobs             -> "), "{text}");
    assert!(
        !text.contains("GITHUB_TOKEN"),
        "wrapper must not forward the token: {text}"
    );
}
