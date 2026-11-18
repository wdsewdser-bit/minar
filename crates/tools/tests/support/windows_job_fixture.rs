//! Native fixture avoids conflating nested PowerShell cold-start latency with tree cleanup.
use std::{
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

pub(super) fn command(pid: &Path) -> String {
    format!(
        r#"set "HARNESS_JOB_FIXTURE_PID={}" && "{}" --exact windows_job_fixture::native_process_tree --ignored --nocapture"#,
        pid.display(),
        std::env::current_exe().unwrap().display()
    )
}

pub(super) fn ps_command(pid: &Path) -> String {
    let exe = std::env::current_exe().unwrap();
    format!(
        "$env:HARNESS_JOB_FIXTURE_PID='{}'; & '{}' --exact windows_job_fixture::native_process_tree --ignored --nocapture",
        pid.display().to_string().replace('\'', "''"),
        exe.display().to_string().replace('\'', "''"),
    )
}

pub(super) fn ps_exit_after_pid_command(pid: &Path, exit_code: i32) -> String {
    let exe = std::env::current_exe().unwrap();
    format!(
        "$env:HARNESS_JOB_FIXTURE_PID='{}'; $env:HARNESS_JOB_FIXTURE_CHILD_EXIT='{}'; & '{}' --exact windows_job_fixture::native_process_tree --ignored --nocapture; exit $LASTEXITCODE",
        pid.display().to_string().replace('\'', "''"),
        exit_code,
        exe.display().to_string().replace('\'', "''"),
    )
}

#[test]
#[ignore = "child process entry point; launched explicitly by process-tree tests"]
fn native_process_tree() {
    let Some(path) = std::env::var_os("HARNESS_JOB_FIXTURE_PID") else {
        return;
    };
    if let Ok(delay) = std::env::var("HARNESS_JOB_FIXTURE_DELAY_MS") {
        std::thread::sleep(Duration::from_millis(delay.parse().unwrap()));
    }
    if std::env::var_os("HARNESS_JOB_FIXTURE_LEAF").is_some() {
        std::fs::write(path, std::process::id().to_string()).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    } else {
        let mut child = harness_process::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows_job_fixture::native_process_tree",
                "--ignored",
                "--nocapture",
            ])
            .env("HARNESS_JOB_FIXTURE_LEAF", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        if let Ok(code_str) = std::env::var("HARNESS_JOB_FIXTURE_CHILD_EXIT") {
            let code: i32 = code_str.parse().unwrap_or(1);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .is_some()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(50));
            std::process::exit(code);
        }
        let _ = child.wait();
    }
}

#[test]
fn timeout_before_fixture_ready_is_not_a_tree_cleanup_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("not-ready.pid");
    let mut cmd = harness_process::command(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "windows_job_fixture::native_process_tree",
        "--ignored",
        "--nocapture",
    ])
    .env("HARNESS_JOB_FIXTURE_PID", &path)
    .env("HARNESS_JOB_FIXTURE_DELAY_MS", "1500");
    let result = harness_tools::run_command_with_timeout(cmd, None, Duration::from_millis(100));
    assert!(matches!(
        result,
        harness_tools::CommandExecOutcome::TimedOut
    ));
    assert!(
        !path.exists(),
        "Timeout may correctly kill the process before PID readiness; waiting for that file must not be a cleanup assertion"
    );
}
