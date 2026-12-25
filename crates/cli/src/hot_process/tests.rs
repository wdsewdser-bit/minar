use super::{
    tail::{ByteTail, LOG_LIMIT, READ_LIMIT},
    *,
};

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn keeper_releases_completed_shell_but_not_its_registered_group() {
    let broker = ProcessBroker::default();
    let dir = tempfile::tempdir().unwrap();
    let owner = harness_tools::BackgroundOwner {
        root: dir.path().into(),
        session: "keeper-shell".into(),
        policy: harness_tools::BackgroundOnSessionEnd::Stop,
        breakaway: false,
    };
    let id = "release-shell";
    #[cfg(windows)]
    let (program, args, windows_raw_arg) = ("cmd.exe", vec![], Some("/d /c start /b ping.exe -n 60 127.0.0.1".into()));
    #[cfg(target_os = "linux")]
    let (program, args, windows_raw_arg) =
        ("sh", vec!["-c".into(), "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > background.pid".into()], None);
    broker
        .spawn(SpawnProcess {
            id: id.into(),
            program: program.into(),
            args,
            windows_raw_arg,
            cwd: Some(dir.path().into()),
            env: vec![],
            output: ProcessOutput::Job {
                timeout_ms: 5000,
                background: Some(harness_process::keeper::ShellBackground {
                    root: owner.root.clone(),
                    session: owner.session.clone(),
                }),
            },
        })
        .unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    while broker.status(id).unwrap().running {
        assert!(Instant::now() < until, "root did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    let slot = broker.0.lock().unwrap()[id].clone();
    broker.forget(id).unwrap();
    let stopped = {
        let slot = slot.lock().unwrap();
        let tree = slot.as_ref().unwrap();
        #[cfg(windows)]
        let running = tree.job.active_process_count().unwrap() > 0;
        #[cfg(target_os = "linux")]
        let running = {
            let pid = std::fs::read_to_string(dir.path().join("background.pid")).unwrap().trim().parse().unwrap();
            harness_tools::is_process_alive(pid)
        };
        let closed = owner.close();
        #[cfg(windows)]
        let job = &tree.job;
        #[cfg(target_os = "linux")]
        let job = tree.job.as_ref().unwrap();
        (running, closed, job.wait_until_empty(Duration::from_secs(3)))
    };
    assert!(stopped.0, "normal completion killed the group");
    stopped.1.unwrap();
    assert!(stopped.2, "session close did not kill the registered group");
}

/// A hot deploy replaces the brain only, so the keeper may be older or newer than the brain that asks.
#[test]
fn requests_keep_the_form_that_an_older_keeper_knows() {
    let spec = json!({
        "id": "a", "program": "node", "args": [], "windows_raw_arg": null, "cwd": null, "env": [], "output": "capture",
    });
    for request in [
        json!({"op":"process_spawn","spec":spec}),
        json!({"op":"process_status","id":"a"}),
        json!({"op":"process_write","id":"a","bytes":[0, 255]}),
        json!({"op":"process_stop","id":"a"}),
        json!({"op":"process_forget","id":"a"}),
    ] {
        let parsed: CommandMessage = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), request);
    }
}

#[test]
fn bytes_cross_as_numbers_or_as_base64_in_both_directions() {
    let broker = ProcessBroker::default();
    let run = |request: Value| broker.run(serde_json::from_value(request).unwrap()).unwrap()["value"].take();
    broker
        .spawn(SpawnProcess {
            id: "echo".into(),
            program: "node".into(),
            args: vec!["-e".into(), "process.stdin.pipe(process.stdout)".into()],
            windows_raw_arg: None,
            cwd: None,
            env: vec![],
            output: ProcessOutput::DuplexJob { timeout_ms: 60_000 },
        })
        .unwrap();
    run(json!({"op":"process_write","id":"echo","bytes":[0, 255]}));
    run(json!({"op":"process_write","id":"echo","bytes":[],"base64":"Cg=="}));

    let deadline = Instant::now() + Duration::from_secs(30);
    let old = loop {
        let answer = run(json!({"op":"process_read","id":"echo","stream":"stdout","offset":0}));
        if answer["end"] == 3 {
            break answer;
        }
        assert!(Instant::now() < deadline, "{answer}");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(old["data"], json!([0, 255, 10]));
    let new = run(json!({"op":"process_read","id":"echo","stream":"stdout","offset":0,"base64":true}));
    assert_eq!(new["data"], "AP8K");
    for answer in [old, new] {
        let chunk = client::output(answer).unwrap();
        assert_eq!((chunk.start, chunk.end, chunk.data, chunk.eof), (0, 3, vec![0, 255, 10], false));
    }
    assert!(!broker.stop("echo").unwrap().running);
}

#[test]
fn the_table_is_free_while_a_process_is_created() {
    let broker = ProcessBroker::default();
    let failed = broker.start("new", || {
        assert!(broker.0.try_lock().is_ok(), "other processes can be reached");
        Err(io::Error::other("no such program"))
    });
    assert!(failed.is_err());
    assert!(broker.0.lock().unwrap().is_empty(), "a failed start leaves nothing behind");
}

#[tokio::test]
async fn a_process_is_stopped_when_nobody_waits_for_its_start_any_more() {
    let broker = ProcessBroker::default();
    let spawn = |id: &str| CommandMessage::Spawn {
        spec: SpawnProcess {
            id: id.into(),
            program: "node".into(),
            args: vec!["-e".into(), "setInterval(() => {}, 500)".into()],
            windows_raw_arg: None,
            cwd: None,
            env: vec![],
            output: ProcessOutput::Capture,
        },
    };
    let (mut link, asker) = tokio::io::duplex(1024);
    broker.serve(spawn("wanted"), &mut link).await.unwrap();
    drop(asker);
    broker.serve(spawn("given-up"), &mut link).await.unwrap_err();
    assert_eq!(broker.status("given-up").unwrap_err().kind(), io::ErrorKind::NotFound);
    // The same id a second time is refused, and that is no reason to stop the first.
    broker.serve(spawn("wanted"), &mut link).await.unwrap_err();
    assert!(broker.status("wanted").unwrap().running);
    broker.stop_all().await;
}

#[test]
fn hot_process_bash_deadline_and_reattached_cancel_stop_descendants() {
    let broker = ProcessBroker::default();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("tree.cjs");
    std::fs::write(
        &script,
        r#"
const { spawn } = require('node:child_process');
spawn(process.execPath, ['-e', "console.log('descendant-ready');setInterval(() => {}, 500)"],
{ stdio: ['ignore', 'inherit', 'inherit'] });
setInterval(() => {}, 500);
"#,
    )
    .unwrap();
    for (id, timeout_ms) in [("cancel", 20_000), ("deadline", 6_000)] {
        let original = broker
            .spawn(SpawnProcess {
                id: id.into(),
                program: "node".into(),
                args: vec![script.display().to_string()],
                windows_raw_arg: None,
                cwd: Some(dir.path().into()),
                env: vec![],
                output: ProcessOutput::Job { timeout_ms, background: None },
            })
            .unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        let successor = broker.clone();
        let mut offset = 0;
        let mut bytes = vec![];
        while !bytes.ends_with(b"descendant-ready\n") {
            assert!(Instant::now() < until, "descendant failed to start");
            let chunk = successor.read(id, OutputStream::Stdout, offset).unwrap();
            assert_eq!(chunk.start, offset);
            offset = chunk.end;
            bytes.extend(chunk.data);
            assert!(!chunk.eof);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(successor.status(id).unwrap().pid, original.pid);
        if id == "cancel" {
            assert!(!successor.stop(id).unwrap().running);
        }
        loop {
            let status = successor.status(id).unwrap();
            let tail = successor.read(id, OutputStream::Stdout, offset).unwrap();
            if !status.running && tail.eof {
                assert_eq!(status.timed_out, id == "deadline");
                break;
            }
            assert!(Instant::now() < until, "a descendant still holds the pipe");
            std::thread::sleep(Duration::from_millis(10));
        }
        successor.forget(id).unwrap();
    }
}

#[test]
fn hot_process_log_tail_reports_expiry_and_resumes_by_byte() {
    let mut tail = ByteTail::default();
    for _ in 0..LOG_LIMIT / 8192 {
        tail.append(&[b'x'; 8192]);
    }
    tail.append(b"tail");
    let chunk = tail.read(0).unwrap();
    assert_eq!((chunk.start, chunk.end), (4, 4 + READ_LIMIT as u64));
    let last = LOG_LIMIT as u64;
    tail.eof = true;
    let chunk = tail.read(last).unwrap();
    assert_eq!(chunk.data, b"tail");
    assert_eq!(chunk.end, last + 4);
    assert!(chunk.eof);
}

#[test]
fn hot_process_daemon_drains_both_pipes_with_no_brain_reader() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("daemon.cjs");
    std::fs::write(
        &script,
        r#"
const fs = require('node:fs');
const block = 'x'.repeat(8192);
async function write(stream, data) {
  await new Promise((resolve, reject) => stream.write(data, err => err ? reject(err) : resolve()));
}
(async () => {
  for (let i = 0; i < 128; i++) {
await write(process.stdout, 'o' + i + ':' + block + '\n');
await write(process.stderr, 'e' + i + ':' + block + '\n');
  }
  fs.writeFileSync('done', '');
  setInterval(() => {}, 500);
})();
"#,
    )
    .unwrap();
    let broker = ProcessBroker::default();
    let pid = broker
        .spawn(SpawnProcess {
            id: "daemon".into(),
            program: "node".into(),
            args: vec![script.display().to_string()],
            windows_raw_arg: None,
            cwd: Some(dir.path().into()),
            env: vec![],
            output: ProcessOutput::Capture,
        })
        .unwrap()
        .pid;

    let deadline = Instant::now() + Duration::from_secs(30);
    while !dir.path().join("done").exists() {
        assert!(Instant::now() < deadline, "process froze writing to a detached pipe");
        std::thread::sleep(Duration::from_millis(10));
    }
    let reattached = broker.clone();
    for (stream, prefix) in [(OutputStream::Stdout, 'o'), (OutputStream::Stderr, 'e')] {
        let expected: String = (0..128).map(|i| format!("{prefix}{i}:{}\n", "x".repeat(8192))).collect();
        let mut actual = Vec::new();
        let mut offset = 0;
        while actual.len() < expected.len() {
            let chunk = reattached.read("daemon", stream, offset).unwrap();
            assert_eq!(chunk.start, offset);
            offset = chunk.end;
            if chunk.data.is_empty() {
                assert!(Instant::now() < deadline, "daemon stream stopped draining");
                std::thread::sleep(Duration::from_millis(10));
            }
            actual.extend(chunk.data);
        }
        assert_eq!(actual, expected.as_bytes());
    }
    assert_eq!(reattached.status("daemon").unwrap().pid, pid);
    assert!(!reattached.stop("daemon").unwrap().running);
    reattached.forget("daemon").unwrap();
}

/// Every poll opens its own connection, so commands that never pause for breath are what loads the
/// real pipe hardest. None may lose its result, and none may capture without bound.
#[cfg(windows)]
#[test]
fn hot_process_dense_concurrent_commands_all_keep_their_results() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("dense.cjs");
    std::fs::write(
        &script,
        "const line = 'x'.repeat(99) + '\\n';\nfor (let i = 0; i < 50; i++) require('node:fs').writeSync(1, line.repeat(200));\nconsole.log('last line');\n",
    )
    .unwrap();
    let endpoint = format!(r"\\.\pipe\minar-hot-dense-{}", dir.path().file_name().unwrap().to_string_lossy());
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let service_endpoint = endpoint.clone();
    let broker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let listener = crate::hot_ipc::bind(&service_endpoint).unwrap();
            ready.send(()).unwrap();
            crate::hot::serve(listener, Default::default(), Default::default(), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let commands: Vec<_> = (0..6)
        .map(|i| {
            let (endpoint, root) = (endpoint.clone(), dir.path().to_owned());
            std::thread::spawn(move || {
                let (host, cancel) = (ProcessClient::new(endpoint), harness_tools::CancelToken::new());
                let opts = harness_tools::BashOptions { max_capture_bytes: Some(64 * 1024), ..Default::default() };
                let id = harness_types::JobId::new(format!("dense-{i}"));
                let mut bash = harness_tools::exec::keeper::KeeperBash::start_nested(
                    &root,
                    "node dense.cjs",
                    id,
                    &opts,
                    &Default::default(),
                    &host,
                    &cancel,
                    None,
                )
                .unwrap();
                loop {
                    if let (_, Some(outcome)) = bash.poll(&host, &cancel).unwrap() {
                        return outcome;
                    }
                }
            })
        })
        .collect();
    for command in commands {
        let outcome = command.join().unwrap();
        assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.warnings);
        assert!(outcome.stdout_truncated && outcome.stdout.text.ends_with("last line\n"));
        assert!(outcome.stdout.text.len() <= 64 * 1024);
    }
    let _ = stop.send(());
    broker.join().unwrap();
}

#[cfg(windows)]
#[test]
#[ignore = "requires a locally installed Windows Edge or Chrome"]
fn hot_process_windows_chromium_retains_tab_and_pid_over_named_pipe() {
    use harness_tools::browser::BrowserService;
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let endpoint = format!(r"\\.\pipe\minar-p1d-{}", dir.path().file_name().unwrap().to_string_lossy());
    let (ready, waiting) = mpsc::sync_channel(1);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let service_endpoint = endpoint.clone();
    let broker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let listener = crate::hot_ipc::bind(&service_endpoint).unwrap();
            ready.send(()).unwrap();
            crate::hot::serve(listener, Default::default(), Default::default(), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let process = Arc::new(ProcessClient::new(endpoint));
    let old = BrowserService::new_with_keeper(dir.path().join("profile"), Duration::from_secs(30), process.clone());
    let session = old.session_for("fixture-session", true);
    let opened = session
        .call(
            json!({"steps":[
                {"action":"open","url":"about:blank"},
                {"action":"eval","js":"window.__hotMarker = 73"}
            ]}),
            None,
            None,
        )
        .unwrap();
    assert_eq!(opened["error"], Value::Null, "{opened}");
    let tab = opened["completed"][0]["result"]["tab"].as_str().unwrap();
    let before = process.status("browser").unwrap();
    assert!(before.running);
    let handoff = serde_json::from_slice(&serde_json::to_vec(&old.detach_for_hot().unwrap()).unwrap()).unwrap();
    drop(session);
    drop(old);
    let new = BrowserService::new_with_keeper(dir.path().join("profile"), Duration::from_secs(30), process.clone());
    new.restore_hot(handoff).unwrap();
    let resumed = new.session_for("fixture-session", true);
    let response = resumed.call(json!({"steps":[{"action":"eval","js":"window.__hotMarker"}]}), None, None).unwrap();
    assert_eq!(response["error"], Value::Null, "{response}");
    assert_eq!(response["completed"][0]["result"]["tab"], tab);
    assert_eq!(response["completed"][0]["result"]["data"], 73, "{response}");
    let after = process.status("browser").unwrap();
    assert_eq!(before.pid, after.pid);
    assert_eq!(before.endpoint, after.endpoint);
    assert_eq!(new.shutdown()["cleanup_complete"], true);
    let _ = stop.send(());
    broker.join().unwrap();
}
