//! Native fixture avoids conflating nested PowerShell cold-start latency with tree cleanup.
use std::{
    path::Path,
    process::Stdio,
    time::Duration,
};
pub(super) fn command(pid: &Path) -> String {
    format!(
        r#"set "HARNESS_JOB_FIXTURE_PID={}" && "{}" --exact windows_job_fixture::native_process_tree --ignored --nocapture"#,
        pid.display(),
        std::env::current_exe().unwrap().display()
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
    assert!(!path.exists(),"Timeout may correctly kill the process before PID readiness; waiting for that file must not be a cleanup assertion");
}
