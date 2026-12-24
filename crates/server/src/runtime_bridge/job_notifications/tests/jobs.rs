//! Background commands and run_code programs: slots, status, cancel and watchdog.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_bash_jobs_report_terminal_status_and_queued_cancel_does_not_wait_for_holder() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    seed_origin(&f, &sid, "bash-origin");
    let mcp = f.service.registry.agy_mcp();
    mcp.set_bridge_turn(&sid, "bash-origin".into(), &CancellationToken::new(), CancellationToken::new());
    let (url, token, _) = mcp.session_env(&sid).unwrap();
    let addr = url.trim_start_matches("http://").trim_end_matches("/mcp/tool");
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let invoke = |call: Value| {
        let token = &token;
        async move {
            let body = call.to_string();
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(format!("POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).await.unwrap();
            let reply: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(reply["ok"], true, "{reply}");
            serde_json::from_str::<Value>(reply["output"].as_str().unwrap()).unwrap()
        }
    };
    let start = |cmd: &str, shell: &str, ms: u64| {
        invoke(
            json!({"tool":"bash","arguments":{"cmd":cmd,"shell":shell,"background":true,"timeout_ms":ms,"rationale":"Exercise managed command completion and cancellation"}}),
        )
    };
    let action = |id: &str, action: &str| invoke(json!({"tool":"job","arguments":{"job_id":id,"action":action}}));
    let (sleep, sleep_queued, shell) = if cfg!(windows) {
        ("Start-Sleep -Seconds 30", "Start-Sleep -Seconds 31", "power_shell")
    } else {
        ("sleep 30", "sleep 31", "sh")
    };
    let timed = start(sleep, shell, 500).await;
    assert_eq!(action(timed["job_id"].as_str().unwrap(), "wait").await["job"]["state"], "timed_out");
    let nonzero =
        start(if cfg!(windows) { "exit /b 7" } else { "exit 7" }, if cfg!(windows) { "cmd" } else { "sh" }, 4000).await;
    let result = action(nonzero["job_id"].as_str().unwrap(), "wait").await;
    assert_eq!(result["job"]["state"], "failed");
    assert_eq!(result["job"]["exit_code"], 7);
    let holder = start(sleep, shell, 60_000).await;
    let holder_id = holder["job_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while runner.jobs.get(&harness_types::JobId::new(holder_id)).unwrap().pid.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(runner.gateway.try_lock().is_ok(), "Bash must release the gateway while its child exists");
    let queued = start(sleep_queued, shell, 60_000).await;
    let queued_id = queued["job_id"].as_str().unwrap();
    assert_eq!(action(queued_id, "cancel").await["cancellation_requested"], true);
    let result = tokio::time::timeout(Duration::from_secs(15), action(queued_id, "wait")).await.unwrap();
    assert_eq!(result["job"]["state"], "cancelled");
    assert!(result["job"]["pid"].is_null());
    assert_eq!(action(holder_id, "status").await["job"]["state"], "running");
    action(holder_id, "cancel").await;
    assert_eq!(action(holder_id, "wait").await["job"]["state"], "cancelled");
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn keeper_run_code_allows_foreground_batch_while_background_is_live() {
    use crate::agy_mcp::jobs;
    use harness_process::keeper::*;

    // Only the keeper wire is simulated. Leave the detached batch open after
    // its first write until the real foreground Node exchange has committed.
    #[derive(Default)]
    struct Keeper {
        written: tokio::sync::Notify,
        release: AtomicBool,
    }
    impl KeeperProcesses for Keeper {
        fn spawn(&self, _: SpawnProcess) -> std::io::Result<ProcessStatus> {
            self.status("")
        }
        fn status(&self, _: &str) -> std::io::Result<ProcessStatus> {
            Ok(ProcessStatus { pid: 42, running: true, exit_code: None, timed_out: false, endpoint: None })
        }
        fn read(&self, _: &str, _: OutputStream, offset: u64) -> std::io::Result<OutputChunk> {
            let mut frames = format!(
                "{}\n{}\n",
                json!({"type":"ready"}),
                json!({
                    "type":"rpc_call", "call_id":"keeper-script", "req_id":"1", "tool":"h.write",
                    "args":{"path":"keeper.txt","content":"background"}
                })
            );
            if self.release.load(Ordering::Acquire) {
                frames.push_str(&format!("{}\n", json!({"type":"exec_result","call_id":"keeper-script","ok":true})));
            }
            Ok(OutputChunk {
                start: offset,
                end: frames.len() as u64,
                data: frames.as_bytes()[offset as usize..].to_vec(),
                eof: false,
            })
        }
        fn write(&self, _: &str, bytes: &[u8]) -> std::io::Result<()> {
            let frame: Value = serde_json::from_slice(bytes).unwrap();
            if frame["type"] == "rpc_result" {
                assert_eq!(frame["ok"], true, "{frame}");
                self.written.notify_one();
            }
            Ok(())
        }
        fn stop(&self, id: &str) -> std::io::Result<ProcessStatus> {
            self.status(id)
        }
        fn forget(&self, _: &str) -> std::io::Result<()> {
            Ok(())
        }
    }

    let f = Fixture::new();
    let keeper = Arc::new(Keeper::default());
    f.service.registry.set_keeper_processes(keeper.clone()).unwrap();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    seed_origin(&f, &sid, "keeper-origin");
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let run = RunId::new("keeper-origin");
    let receipt = runner
        .execute_in_turn(
            &run,
            CallId::new("keeper-script"),
            "run_code".into(),
            json!({
                "code":"await h.write('keeper.txt', 'background');", "background":true, "timeout_ms":20000,
                "rationale":"Keep a detached script alive while a foreground batch commits",
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!receipt.is_error, "{}", receipt.output);
    let receipt: Value = serde_json::from_str(&receipt.output).unwrap();
    let id = receipt["job_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(30), keeper.written.notified()).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), runner.execute_in_turn(&run,
        CallId::new("front-script"), "run_code".into(), json!({
            "code":"await h.write('front.txt', 'foreground'); return 'done';", "background":false, "timeout_ms":3000,
            "rationale":"Check that the foreground owns an independent file batch",
        }), CancellationToken::new())).await.unwrap();
    assert_eq!(runner.jobs.get(&harness_types::JobId::new(id)).unwrap().state, JobState::Running);
    keeper.release.store(true, Ordering::Release);
    assert!(!result.is_error && result.output.contains("done"), "{}", result.output);
    assert_eq!(result.applied_file_changes, 1);
    let terminal = jobs::control(
        Some(&f.service.store),
        &sid,
        &runner.jobs,
        &json!({"job_id":id,"action":"wait","wait_ms":5000}),
        CancellationToken::new(),
    )
    .await;
    let terminal: Value = serde_json::from_str(&terminal.output).unwrap();
    assert_eq!(terminal["job"]["state"], "succeeded", "{terminal}");
    let attributed: i64 = f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM file_change WHERE json_extract(metadata_json,'$.bridge_job_id')=?1 AND path_key='keeper.txt'",
        [id], |row| row.get(0))?)).unwrap();
    assert_eq!(attributed, 1);
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn run_code_slot_timeout_identifies_holder_and_releases_script_lane() {
    use crate::agy_mcp::jobs;
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    seed_origin(&f, &sid, "slot-origin");
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let slot = runner.execution_slot.lock("job_id=slot-holder", None).await;
    let run = RunId::new("slot-origin");
    let strict = tokio::time::timeout(
        Duration::from_secs(30),
        runner.execute_in_turn(
            &run,
            CallId::new("strict-wait"),
            "run_code".into(),
            json!({
                "code":"return 'not executed';", "timeout_ms":50, "background":false,
                "rationale":"Check that the execution slot wait respects the hard timeout",
            }),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert!(
        strict.is_error && strict.output.contains("TIMEOUT") && strict.output.contains("slot-holder"),
        "{}",
        strict.output
    );
    // Promotion needs a persisted origin. If it fails, do not await a
    // still-queued worker until the (much later) hard execution deadline.
    let refused = tokio::time::timeout(
        Duration::from_secs(30),
        runner.execute_in_turn(
            &RunId::new("missing-origin"),
            CallId::new("failed-promotion"),
            "run_code".into(),
            json!({
                "code":"return 'not executed';", "foreground_wait_ms":100, "timeout_ms":10000,
                "rationale":"Report the slot owner when this turn cannot create a durable job",
            }),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert!(
        refused.is_error && refused.output.contains("TIMEOUT") && refused.output.contains("slot-holder"),
        "{}",
        refused.output
    );
    let promoted = runner
        .execute_in_turn(
            &run,
            CallId::new("soft-wait"),
            "run_code".into(),
            json!({
                "code":"return 'released';", "foreground_wait_ms":150, "timeout_ms":5000,
                "rationale":"Identify the current slot owner in the promotion receipt",
            }),
            CancellationToken::new(),
        )
        .await;
    drop(slot);
    let receipt: Value = serde_json::from_str(&promoted.output).unwrap();
    assert_eq!(receipt["blocked_by"], "job_id=slot-holder", "{receipt}");
    let terminal = jobs::control(
        Some(&f.service.store),
        &sid,
        &runner.jobs,
        &json!({"job_id":receipt["job_id"],"action":"wait","wait_ms":5000}),
        CancellationToken::new(),
    )
    .await;
    let terminal: Value = serde_json::from_str(&terminal.output).unwrap();
    assert_eq!(terminal["job"]["state"], "succeeded", "{terminal}");
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn real_run_code_soft_wait_keeps_one_execution_and_hard_watchdog_still_wins() {
    use crate::agy_mcp::jobs::{self, TurnJobs};
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    seed_origin(&f, &sid, "script-origin");
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let parent = CancellationToken::new();
    let turn = TurnJobs::new("script-origin".into(), &parent);
    let (cmd, shell) = if cfg!(windows) {
        (
            "while (!(Test-Path release-script)) { Start-Sleep -Milliseconds 25 }; Write-Output same-script",
            "power_shell",
        )
    } else {
        ("while [ ! -f release-script ]; do sleep 0.025; done; echo same-script", "sh")
    };
    let mut args = json!({
        "code":format!("await h.write('script-once.txt','once'); console.log('live script output'); return await h.bash({}, {{shell: {}, timeout_ms:15000}});", json!(cmd), json!(shell)),
        "rationale":"Verify the same script survives foreground detachment", "foreground_wait_ms":600000, "timeout_ms":20000,
    });
    let launched = {
        let runner = runner.clone();
        tokio::spawn(async move {
            jobs::dispatch(
                runner,
                Some(&turn),
                &CallId::new("soft-script"),
                "run_code",
                &mut args,
                CancellationToken::new(),
                Duration::from_secs(300),
            )
            .await
            .unwrap()
        })
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        while !root.join("script-once.txt").is_file() && !launched.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(root.join("script-once.txt").is_file() && !launched.is_finished());
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(600001)).await;
    tokio::time::resume();
    let (receipt, detached) = tokio::time::timeout(Duration::from_secs(30), launched).await.unwrap().unwrap();
    assert!(detached && !receipt.is_error, "{}", receipt.output);
    let receipt: Value = serde_json::from_str(&receipt.output).unwrap();
    assert_eq!(receipt["detach_reason"], "foreground_timeout");
    let id = receipt["job_id"].as_str().unwrap();
    let queued = tokio::time::timeout(
        Duration::from_secs(30),
        runner.execute_in_turn(
            &RunId::new("script-origin"),
            CallId::new("lane-wait"),
            "run_code".into(),
            json!({
                "code":"return 'not executed';", "background":false, "timeout_ms":50,
                "rationale":"Report the managed script holding the resident Node lane",
            }),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert!(queued.is_error && queued.output.contains("TIMEOUT") && queued.output.contains(id), "{}", queued.output);
    // The write is attributed while the batch is still live, not only after commit.
    let attributed: i64 = f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM file_change WHERE json_extract(metadata_json,'$.bridge_job_id')=?1 AND json_extract(metadata_json,'$.origin_run_id')='script-origin'",
        [id], |row| row.get(0))?)).unwrap();
    assert_eq!(attributed, 1);
    parent.cancel();
    std::fs::write(root.join("release-script"), "").unwrap();
    let query = json!({"job_id":id,"action":"wait"});
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        jobs::control(Some(&f.service.store), &sid, &runner.jobs, &query, CancellationToken::new()),
    )
    .await
    .unwrap();
    let result: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(result["job"]["state"], "succeeded");
    assert!(result["output"].as_str().unwrap().contains("same-script"));
    assert_eq!(std::fs::read_to_string(root.join("script-once.txt")).unwrap(), "once");
    let count: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM file_change WHERE path_key='script-once.txt'", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 1, "the script must not be replayed after detachment");
    assert!(f.service.store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());

    let turn = TurnJobs::new("script-origin".into(), &CancellationToken::new());
    let strict = runner.execute_in_turn(&RunId::new("script-origin"), CallId::new("strict-script"), "run_code".into(), json!({
        "code":"try { await h.bash('echo not executed', {foreground_wait_ms:1}); return 'unexpected'; } catch (e) { return {code:e.code,message:e.message}; }",
        "timeout_ms":2000, "background":false, "rationale":"Verify strict run_code does not grant nested background capability",
    }), CancellationToken::new()).await;
    assert!(!strict.is_error, "{}", strict.output);
    let strict: Value = serde_json::from_str(&strict.output).unwrap();
    assert_eq!(strict["value"]["code"], "INVALID_ARGUMENT");
    assert!(strict["value"]["message"].as_str().unwrap().contains("omit both options"));
    assert!(strict.get("job_id").is_none());

    let mut hard_args = json!({"code":"while (true) {}", "timeout_ms":400, "foreground_wait_ms":10000,
        "rationale":"Verify the hard watchdog terminates a running script"});
    let (hard, detached) = tokio::time::timeout(
        Duration::from_secs(30),
        jobs::dispatch(
            runner.clone(),
            Some(&turn),
            &CallId::new("hard-first"),
            "run_code",
            &mut hard_args,
            CancellationToken::new(),
            Duration::from_secs(300),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!detached && hard.is_error && hard.output.contains("TIMEOUT"), "{}", hard.output);
    let explicit_args = json!({"code":"while (true) {}", "timeout_ms":400, "background":true,
        "rationale":"Verify detached jobs retain their hard watchdog"});
    let mut input = explicit_args;
    let (explicit, detached) = jobs::dispatch(
        runner.clone(),
        Some(&turn),
        &CallId::new("hard-detached"),
        "run_code",
        &mut input,
        CancellationToken::new(),
        Duration::from_secs(300),
    )
    .await
    .unwrap();
    assert!(detached && !explicit.is_error, "{}", explicit.output);
    let explicit: Value = serde_json::from_str(&explicit.output).unwrap();
    assert_eq!(explicit["detach_reason"], "explicit");
    assert_eq!(explicit["promoted"], false);
    assert_eq!(explicit["foreground_timed_out"], false);
    let query = json!({"job_id":explicit["job_id"],"action":"wait"});
    let terminal = tokio::time::timeout(
        Duration::from_secs(30),
        jobs::control(Some(&f.service.store), &sid, &runner.jobs, &query, CancellationToken::new()),
    )
    .await
    .unwrap();
    let terminal: Value = serde_json::from_str(&terminal.output).unwrap();
    assert_eq!(terminal["job"]["state"], "timed_out", "{terminal}");
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn user_stop_cancels_background_run_code_started_by_that_run() {
    use crate::agy_mcp::jobs::{self, TurnJobs};
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    seed_origin(&f, &sid, "stop-origin");
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let parent = CancellationToken::new();
    let turn = TurnJobs::new("stop-origin".into(), &parent);
    let (cmd, shell) = if cfg!(windows) { ("Start-Sleep -Seconds 60", "power_shell") } else { ("sleep 60", "sh") };
    let mut args = json!({
        "code":format!("return await h.bash({}, {{shell: {}, timeout_ms:60000}});", json!(cmd), json!(shell)),
        "rationale":"Verify a user stop ends detached scripts", "background":true, "timeout_ms":60000,
    });
    let (receipt, detached) = jobs::dispatch(
        runner.clone(),
        Some(&turn),
        &CallId::new("stop-script"),
        "run_code",
        &mut args,
        CancellationToken::new(),
        Duration::from_secs(300),
    )
    .await
    .unwrap();
    assert!(detached && !receipt.is_error, "{}", receipt.output);
    let id = serde_json::from_str::<Value>(&receipt.output).unwrap()["job_id"].as_str().unwrap().to_owned();
    assert_eq!(runner.jobs.get(&harness_types::JobId::new(&id)).unwrap().state, JobState::Running);
    f.service
        .turn_interrupt(
            &f.admin,
            w11_review_tests::command("stop-bg", json!({"session_id":sid,"run_id":"stop-origin"})),
        )
        .await
        .unwrap();
    let query = json!({"job_id":id,"action":"wait"});
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        jobs::control(Some(&f.service.store), &sid, &runner.jobs, &query, CancellationToken::new()),
    )
    .await
    .unwrap();
    let result: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(result["job"]["state"], "cancelled", "{result}");
    drop(runner);
    f.shutdown().await;
}

/// 从界面停止作业时抢先改库，会让作业自己的结算落空：输出和完成通知都丢，模型不知道作业停了。
/// Writing the row first on a UI stop made the job's own settlement a no-op, losing its output and notice.
#[harness_fixture_test::test]
async fn stopping_a_live_job_leaves_its_output_and_notice_to_its_settlement() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "stopped-job-origin");
    script_reply(&f);
    let cancel = CancelToken::new();
    let job = jobs.register_bridge_job(JobKind::Exec, "long build".into(), cancel.clone(), "stopped-job-origin");
    assert!(jobs.promote(&job).unwrap());
    let reply = f
        .service
        .job_cancel(&f.admin, w11_review_tests::command("stop-live-job", json!({"job_id":job,"session_id":sid})))
        .unwrap();
    assert_eq!(reply["cancelled"], true);
    assert!(cancel.is_cancelled());
    jobs.finish_job_with_result(&job, JobState::Cancelled, None, vec![], None, Some("partial build output".into()), 0);
    let id = job.to_string();
    let (state, result): (String, Option<String>) = f
        .service
        .store
        .read_with(move |c| {
            Ok(c.query_row("SELECT state,result_json FROM job WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })
        .unwrap();
    assert_eq!(state, "cancelled");
    assert!(result.unwrap_or_default().contains("partial build output"));
    assert!(f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().is_some());
    let ended: Vec<_> = f
        .events(&sid, "job.changed")
        .into_iter()
        .filter(|e| e["job_id"] == job.as_str() && e["state"] == "cancelled")
        .collect();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["output_summary"], "partial build output");
    f.shutdown().await;
}
