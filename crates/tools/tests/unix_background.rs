#![cfg(unix)]

// A store-backed shell can leave descendants running after its own normal exit.
#[test]
fn redirected_background_outlives_the_shell() {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };
    let root = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(root.path().join("data"))).unwrap();
    let mut gateway = harness_tools::ToolGateway::new(root.path(), store, harness_types::HarnessFeatures::default());
    let outcome = gateway.bash(
        "(i=0; while [ ! -e release ] && [ $i -lt 100 ]; do i=$((i+1)); sleep 0.02; done; [ ! -e release ] || touch survived) </dev/null >/dev/null 2>&1 & echo ready",
        harness_tools::BashOptions { timeout_ms: Some(2000), ..Default::default() },
    ).unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    fs::write(root.path().join("release"), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !root.path().join("survived").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use harness_tools::{
        BackgroundOnSessionEnd, BackgroundOwner, CancelToken, ProcessTreeRunConfig, ProcessTreeStatus,
    };
    use std::{
        fs,
        path::Path,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    fn owner(root: &Path) -> BackgroundOwner {
        BackgroundOwner {
            root: root.to_owned(),
            session: "test-session".into(),
            policy: BackgroundOnSessionEnd::Stop,
            breakaway: false,
        }
    }

    fn shell(root: &Path, script: &str) -> Command {
        let mut command = Command::new("sh");
        command.current_dir(root).args(["-c", script]);
        command
    }

    fn read_pid(root: &Path) -> u32 {
        fs::read_to_string(root.join("pid")).unwrap().trim().parse().unwrap()
    }

    fn assert_stopped(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while harness_tools::is_process_alive(pid) {
            assert!(Instant::now() < deadline, "process {pid} did not stop");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ordinary_command_cleans_up_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = harness_tools::run_command_in_job(
            shell(dir.path(), "sleep 15 </dev/null >/dev/null 2>&1 & echo $! > pid"),
            ProcessTreeRunConfig::default(),
            &CancelToken::new(),
            None,
        )
        .unwrap();
        assert_eq!(outcome.status, ProcessTreeStatus::Completed);
        assert_stopped(read_pid(dir.path()));
    }

    #[test]
    fn session_stop_kills_registered_descendants_with_inherited_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let owner = owner(dir.path());
        let outcome = harness_tools::run_command_in_job(
            shell(dir.path(), "sleep 15 & echo $! > pid; echo ready"),
            ProcessTreeRunConfig { background: Some(owner.clone()), ..Default::default() },
            &CancelToken::new(),
            None,
        )
        .unwrap();
        let pid = read_pid(dir.path());
        let was_alive = harness_tools::is_process_alive(pid);
        owner.close().unwrap();
        assert_eq!(outcome.status, ProcessTreeStatus::Completed);
        assert!(outcome.stdout.text.contains("ready"));
        assert!(was_alive);
        assert_stopped(pid);
    }

    #[test]
    fn timeout_and_cancel_kill_background_groups() {
        for cancel_explicitly in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cancel = CancelToken::new();
            let worker = cancel_explicitly.then(|| {
                let pid_file = dir.path().join("pid");
                let cancel = cancel.clone();
                thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(7);
                    while fs::metadata(&pid_file).map_or(true, |m| m.len() == 0) {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(5));
                    }
                    cancel.cancel();
                })
            });
            let outcome = harness_tools::run_command_in_job(
                shell(dir.path(), "sleep 15 </dev/null >/dev/null 2>&1 & echo $! > pid; wait"),
                ProcessTreeRunConfig {
                    timeout: Duration::from_secs(if cancel_explicitly { 3 } else { 1 }),
                    background: Some(owner(dir.path())),
                    ..Default::default()
                },
                &cancel,
                None,
            )
            .unwrap();
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            assert_eq!(
                outcome.status,
                if cancel_explicitly { ProcessTreeStatus::Cancelled } else { ProcessTreeStatus::TimedOut }
            );
            assert_stopped(read_pid(dir.path()));
            assert!(!dir.path().join("background-jobs").exists());
        }
    }
}
