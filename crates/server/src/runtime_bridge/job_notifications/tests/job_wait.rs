//! Waiting for a job, and what a result that was read this way does to its notice.

use super::*;

/// The turn that read a job's result with job wait is not cut short by that job's notice,
/// and a job that changed no files gets no notice turn afterwards either.
#[harness_fixture_test::test]
async fn a_result_read_by_job_wait_is_not_delivered_mid_run() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "detached-origin");
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("read-missing"),
            name: "read".into(),
            input: json!({"path":"missing-file"}),
        }],
        vec![ModelEvent::TextDelta { text: "FIRST_RUN_WENT_ON".into() }],
    ]);
    let first = handle.submit_turn_channel(TurnRequest::new("a long task")).await.unwrap();
    let id = jobs.register_bridge_job(JobKind::Exec, "read mid-run".into(), CancelToken::new(), "detached-origin");
    assert!(jobs.promote(&id).unwrap());
    jobs.finish_job_with_result(&id, JobState::Succeeded, Some(0), vec![], None, Some("READ_COMMAND_OUTPUT".into()), 0);
    let read = crate::bridge_mcp::jobs::control(
        Some(&f.service.store),
        &sid,
        &jobs,
        &json!({"job_id":id,"action":"wait"}),
        CancellationToken::new(),
    )
    .await;
    assert!(read.output.contains("READ_COMMAND_OUTPUT"), "{}", read.output);
    // Longer than the delivery round's debounce.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(f.events(&sid, "input.enqueued").is_empty(), "a read result must not be queued behind the running turn");
    release.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(30), first).await.expect("first run").unwrap().unwrap();
    assert!(
        !first.events.iter().any(|event| matches!(event,
        PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")),
        "{:?}",
        first.events
    );
    wait_round(&mut rounds, 1).await;
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the first run went on to its next step; the read result gets no turn of its own");
    assert!(!serde_json::to_string(&requests[1].messages).unwrap().contains("READ_COMMAND_OUTPUT"));
    // No file changes to checkpoint: settled once idle, not delivered again.
    assert!(f.service.store.get_job_notification(&format!("notif-job-{id}")).unwrap().unwrap().delivered_at.is_some());
    assert!(f.events(&sid, "input.enqueued").iter().all(|event| event["role"] != "system_notification"));
    f.shutdown().await;
}

/// A job that ends because the model cancelled it is no news, but one that was faster than its cancellation is.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_end_that_the_model_did_not_ask_for_wakes_the_session() {
    for (end, requests) in [(JobState::Cancelled, 2), (JobState::Succeeded, 3)] {
        let f = Fixture::new();
        let sid = f.create();
        let handle = f.service.ensure_session(&sid).unwrap();
        let (jobs, mut rounds) = worker_state(&f.service, &sid);
        seed_origin(&f, &sid, "detached-origin");
        let token = CancelToken::new();
        let id = jobs.register_bridge_job(JobKind::Exec, "reminder".into(), token.clone(), "detached-origin");
        assert!(jobs.promote(&id).unwrap());
        let ending = (jobs.clone(), id.clone());
        std::thread::spawn(move || {
            while !token.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            ending.0.finish_job_with_result(&ending.1, end, None, vec![], None, Some("THE_OUTPUT".into()), 0);
        });
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("cancel"),
                name: "job".into(),
                input: json!({"job_id":id, "action":"cancel"}),
            }],
            vec![ModelEvent::TextDelta { text: "It is cancelled.".into() }],
            vec![ModelEvent::TextDelta { text: "It was faster.".into() }],
        ]);
        let out = handle.submit_turn(TurnRequest::new("Cancel the reminder")).await.unwrap();
        let answer: Value = serde_json::from_str(&out.tool_outputs[0].output).unwrap();
        assert_eq!((&answer["cancellation_requested"], &answer["job"]["state"]), (&json!(true), &json!(end)));
        wait_round(&mut rounds, 1).await;
        f.until("the notice is settled", || {
            f.service.store.get_job_notification(&format!("notif-job-{id}")).unwrap().unwrap().delivered_at.is_some()
        })
        .await;
        f.until("the last request", || f.model.requests.lock().unwrap().len() >= requests).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(f.model.requests.lock().unwrap().len(), requests, "{end:?}");
        f.shutdown().await;
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wait_of_a_program_ends_before_the_program_has_to() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "detached-origin");
    let id = jobs.register_bridge_job(JobKind::Exec, "long build".into(), CancelToken::new(), "detached-origin");
    assert!(jobs.promote(&id).unwrap());
    let code = format!(
        "const waited = await h.job({{ job_id: '{id}', action: 'wait', wait_ms: 600000 }});
         return [waited.job.state, waited.wait_timed_out];"
    );
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("wait"),
            name: "run_code".into(),
            input: json!({"code": code, "timeout_ms": 5000}),
        }],
        vec![ModelEvent::TextDelta { text: "done".into() }],
    ]);
    let out = handle.submit_turn(TurnRequest::new("Wait for the build")).await.unwrap();
    let result = &out.tool_outputs[0];
    assert!(!result.is_error, "{}", result.output);
    assert_eq!(serde_json::from_str::<Value>(&result.output).unwrap()["value"], json!(["running", true]));
    f.shutdown().await;
}

/// A blocked job wait returns at once when a hot drain begins (and for waits started during
/// the drain); the job keeps running and is not cancelled.
#[harness_fixture_test::test]
async fn job_wait_returns_early_on_hot_drain_and_keeps_the_job_running() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, _rounds) = worker_state(&f.service, &sid);
    jobs.attach_hot_drain(harness_tools::HotDrainSignal {
        flag: f.service.hot_drain.clone(),
        started: f.service.hot_drain_started.clone(),
    });
    seed_origin(&f, &sid, "detached-origin");
    let token = CancelToken::new();
    let id = jobs.register_bridge_job(JobKind::Exec, "long job".into(), token.clone(), "detached-origin");
    assert!(jobs.promote(&id).unwrap());
    let wait = |jobs: JobRegistry, store: Store, sid: String, id: harness_types::JobId| {
        tokio::spawn(async move {
            crate::bridge_mcp::jobs::control(
                Some(&store),
                &sid,
                &jobs,
                &json!({"job_id":id,"action":"wait","wait_ms":600000}),
                CancellationToken::new(),
            )
            .await
        })
    };
    let blocked = wait(jobs.clone(), f.service.store.clone(), sid.clone(), id.clone());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!blocked.is_finished(), "wait must block while no drain is running");
    f.service.hot_drain.store(true, Ordering::Release);
    f.service.hot_drain_started.notify_waiters();
    let early = tokio::time::timeout(Duration::from_secs(30), blocked).await.expect("wait returns on drain").unwrap();
    assert!(!early.is_error, "{}", early.output);
    let value: Value = serde_json::from_str(&early.output).unwrap();
    assert_eq!(value["hot_update"], true, "{value}");
    assert_eq!(value["wait_interrupted"], true);
    assert_eq!(value["job"]["state"], "running", "{value}");
    assert!(value["reason"].as_str().unwrap().contains("still running"));
    // A wait that starts after the drain began also returns immediately.
    let late = tokio::time::timeout(
        Duration::from_secs(30),
        wait(jobs.clone(), f.service.store.clone(), sid.clone(), id.clone()),
    )
    .await
    .expect("late wait returns")
    .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&late.output).unwrap()["hot_update"], true);
    assert!(!token.is_cancelled(), "the job must not be cancelled");
    assert!(!jobs.is_settled(&id));
    f.service.hot_drain.store(false, Ordering::Release);
    f.service.hot_drain_notify.notify_waiters();
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn hot_keeper_daemon_terminal_wait_settles_notice_without_waking_owner() {
    use harness_process::keeper::*;
    use harness_tools::{jobs::KeeperJobWait, DaemonStartOptions};

    // The fixture replaces only the keeper wire: daemon lifecycle, durable
    // notification, top-level wait, and the notification drain are real.
    #[derive(Default)]
    struct Keeper(AtomicBool);
    impl KeeperProcesses for Keeper {
        fn spawn(&self, _: SpawnProcess) -> std::io::Result<ProcessStatus> {
            self.status("")
        }
        fn status(&self, _: &str) -> std::io::Result<ProcessStatus> {
            let exited = self.0.load(Ordering::Acquire);
            Ok(ProcessStatus {
                pid: 42,
                running: !exited,
                exit_code: exited.then_some(0),
                timed_out: false,
                endpoint: None,
            })
        }
        fn read(&self, _: &str, _: OutputStream, offset: u64) -> std::io::Result<OutputChunk> {
            Ok(OutputChunk { start: offset, end: offset, data: vec![], eof: self.0.load(Ordering::Acquire) })
        }
        fn stop(&self, id: &str) -> std::io::Result<ProcessStatus> {
            self.0.store(true, Ordering::Release);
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
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let status =
        runner.gateway.lock().unwrap().daemon_start("keeper-test", "echo done", DaemonStartOptions::default()).unwrap();
    let id = status.job_id.unwrap();
    let call = CallId::new("keeper-retry");
    let mut args = json!({"job_id":id,"action":"wait","wait_ms":1});
    let timed = crate::bridge_mcp::jobs::control_keyed_in_turn(
        Some(&f.service.store),
        &sid,
        &jobs,
        &args,
        CancellationToken::new(),
        None,
        Some(&call),
    )
    .await;
    assert_eq!(serde_json::from_str::<Value>(&timed.output).unwrap()["wait_timed_out"], true);
    assert!(f.service.store.get_job_notification(&id).unwrap().is_none());

    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("read-missing"),
            name: "read".into(),
            input: json!({"path":"missing-file"}),
        }],
        vec![ModelEvent::TextDelta { text: "DAEMON_WAIT_DID_NOT_INTERRUPT".into() }],
    ]);
    let first = handle.submit_turn_channel(TurnRequest::new("a long task")).await.unwrap();
    // Reattach the timed-out wait. Let the daemon finish before the adapter retries.
    jobs.restore_keeper_wait(&call, KeeperJobWait { job_id: id.clone(), deadline_ms: Some(1), finished: None });
    keeper.0.store(true, Ordering::Release);
    let drain = Drain::new(&f.service, sid.clone(), handle.clone(), jobs.clone(), runner.features.clone());
    f.until("the end of the fixture daemon", || {
        jobs.keeper_daemon(&id).unwrap().borrow().state != harness_types::events::DaemonState::Running
    })
    .await;
    assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none());
    assert!(drain.pending(Scope::Running).unwrap().is_empty(), "completion must wait for the adapter to claim it");
    assert!(drain.pending(Scope::All).unwrap().is_empty());

    args["wait_ms"] = json!(1000);
    let done = crate::bridge_mcp::jobs::control_keyed_in_turn(
        Some(&f.service.store),
        &sid,
        &jobs,
        &args,
        CancellationToken::new(),
        None,
        Some(&call),
    )
    .await;
    let output: Value = serde_json::from_str(&done.output).unwrap();
    assert_eq!(output["job"]["exit_code"], 0);
    assert!(output.get("wait_timed_out").is_none());
    let notice = f.service.store.get_job_notification(&id).unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&notice.payload).unwrap()["result_read"], true);
    assert!(drain.pending(Scope::Running).unwrap().is_empty());
    assert!(drain.pending(Scope::All).unwrap().is_empty());
    assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_some());

    let before_idle = *rounds.borrow_and_update();
    release.notify_one();
    let first = first.await.unwrap().unwrap();
    assert!(!first.events.iter().any(|event| matches!(event,
        PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")));
    wait_round(&mut rounds, before_idle + 1).await;
    assert_eq!(f.model.requests.lock().unwrap().len(), 2, "two steps of the original turn, no wake turn");
    assert!(f.events(&sid, "input.enqueued").is_empty());
    drop(drain);
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_job_answers_although_the_wait_does_not_fit_its_action_or_its_limits() {
    let f = Fixture::new();
    let sid = f.create();
    seed_origin(&f, &sid, "wait-origin");
    let store = &f.service.store;
    let jobs = JobRegistry::new(Some(store.clone()));
    jobs.attach_session(SessionId::new(&sid), None);
    let id = jobs.register_bridge_job(JobKind::Exec, "build".into(), CancelToken::new(), "wait-origin");
    assert!(jobs.promote(&id).unwrap());
    let ask = async |action: &str, wait: Value| {
        let args = json!({"job_id":id, "action":action, "wait_ms":wait});
        crate::bridge_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new()).await
    };
    let answer = |result: ToolExecResult| {
        assert!(!result.is_error, "{}", result.output);
        serde_json::from_str::<Value>(&result.output).unwrap()
    };
    assert_eq!(answer(ask("status", json!(0)).await)["job"]["state"], "running");
    assert_eq!(answer(ask("wait", json!(0)).await)["wait_timed_out"], true);
    assert!(ask("wait", json!("soon")).await.is_error);
    jobs.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
    assert_eq!(answer(ask("wait", json!(9_000_000)).await)["job"]["state"], "succeeded");
}

#[harness_fixture_test::test]
async fn a_job_wait_ends_when_the_user_sends_a_message_and_marks_a_result_it_returns_as_read() {
    let f = Fixture::new();
    let sid = f.create();
    seed_origin(&f, &sid, "wait-origin");
    let store = &f.service.store;
    let jobs = JobRegistry::new(Some(store.clone()));
    jobs.attach_session(SessionId::new(&sid), None);
    let id = jobs.register_bridge_job(JobKind::Exec, "long build".into(), CancelToken::new(), "wait-origin");
    assert!(jobs.promote(&id).unwrap());
    let args = json!({"job_id":id,"action":"wait"});
    let control = harness_runtime::TurnInputControl::default();
    let wait = crate::bridge_mcp::jobs::control_in_turn(
        Some(store),
        &sid,
        &jobs,
        &args,
        CancellationToken::new(),
        Some(&control),
    );
    tokio::pin!(wait);
    // A background notice leaves the wait alone; a queued user message ends it and the job keeps running.
    control.enqueue(false);
    tokio::select! {
        biased;
        _ = &mut wait => panic!("a background notice must not end the wait"),
        _ = tokio::time::sleep(Duration::from_millis(50)) => {},
    }
    control.mark_user_waiting();
    let result = tokio::time::timeout(Duration::from_secs(30), &mut wait).await.expect("the message ends the wait");
    let data: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(data["wait_interrupted"], true, "{data}");
    assert!(!jobs.get(&id).unwrap().state.is_terminal());
    let notice = format!("notif-job-{id}");
    assert!(store.get_job_notification(&notice).unwrap().is_none());

    jobs.finish_job_with_result(&id, JobState::Succeeded, Some(0), vec![], None, Some("build ok".into()), 0);
    let pending = store.get_job_notification(&notice).unwrap().unwrap();
    assert_ne!(serde_json::from_str::<Value>(&pending.payload).unwrap()["result_read"], true);
    // A finished job's status tells the model what the notice would.
    let status = json!({"job_id":id,"action":"status"});
    crate::bridge_mcp::jobs::control(Some(store), &sid, &jobs, &status, CancellationToken::new()).await;
    assert_eq!(
        serde_json::from_str::<Value>(&store.get_job_notification(&notice).unwrap().unwrap().payload).unwrap()
            ["result_read"],
        true
    );
    let result = crate::bridge_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new()).await;
    assert_eq!(serde_json::from_str::<Value>(&result.output).unwrap()["output"], "build ok");
    // Still pending for the idle delivery, which checkpoints the job's file changes.
    let read = store.get_job_notification(&notice).unwrap().unwrap();
    assert!(read.delivered_at.is_none());
    assert_eq!(
        serde_json::from_str::<Value>(&read.payload).unwrap()["result_read"],
        true,
        "a result the model has read must not cut its turn short"
    );
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_main_session_waits_a_minute_at_most_and_is_told_to_end_the_turn() {
    let f = Fixture::new();
    let sid = f.create();
    seed_origin(&f, &sid, "wait-origin");
    let store = &f.service.store;
    let jobs = JobRegistry::new(Some(store.clone()));
    jobs.attach_session(SessionId::new(&sid), None);
    let id = jobs.register_bridge_job(JobKind::Exec, "long build".into(), CancelToken::new(), "wait-origin");
    assert!(jobs.promote(&id).unwrap());
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let result = crate::bridge_mcp::jobs::control(
        Some(store),
        &sid,
        &jobs,
        &json!({"job_id":id,"action":"wait","wait_ms":600000}),
        CancellationToken::new(),
    )
    .await;
    let waited = started.elapsed();
    tokio::time::resume();
    assert!(waited >= Duration::from_secs(60) && waited < Duration::from_secs(70), "{waited:?}");
    let data: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(data["wait_timed_out"], true);
    assert!(data["next"].as_str().unwrap().contains("end the turn"), "{data}");
    assert!(!jobs.get(&id).unwrap().state.is_terminal(), "the job keeps running");
    assert!(
        !crate::bridge_mcp::jobs::woken_when_done(&format!("{sid}-subagent-1-run-2")),
        "a child is not woken, so it may wait longer"
    );
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn bridge_job_cache_evicts_lru_and_wait_reads_persisted_blob() {
    let f = Fixture::new();
    let sid = f.create();
    seed_origin(&f, &sid, "cache-origin");
    // Exercise the real store without starting a worker to consume the notices.
    let store = &f.service.store;
    let jobs = JobRegistry::new(Some(store.clone()));
    jobs.attach_session(SessionId::new(&sid), None);
    let register = || jobs.register_bridge_job(JobKind::Exec, "cache test".into(), CancelToken::new(), "cache-origin");
    for _ in 0..140 {
        let foreground = register();
        jobs.finish_job(&foreground, JobState::Succeeded, Some(0), vec![], None);
        assert!(jobs.get(&foreground).is_none());
        assert!(!jobs.promote(&foreground).unwrap());
    }
    let running = register();
    assert!(jobs.promote(&running).unwrap());
    let oldest = register();
    assert!(jobs.promote(&oldest).unwrap());
    jobs.finish_job(&oldest, JobState::Succeeded, Some(0), vec![], None);
    let evicted = register();
    assert!(jobs.promote(&evicted).unwrap());
    let args = json!({"job_id":evicted,"action":"wait"});
    let wait = crate::bridge_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new());
    tokio::pin!(wait);
    // Poll wait while the job is still running, then evict it before polling again.
    tokio::select! {
        biased;
        _ = &mut wait => panic!("wait returned before settlement"),
        _ = std::future::ready(()) => {},
    }
    let output = "日志".repeat(1000);
    jobs.finish_job_with_result(&evicted, JobState::TimedOut, None, vec![], None, Some(output.clone()), 0);
    assert!(jobs.get(&oldest).is_some());
    for _ in 0..127 {
        let id = register();
        assert!(jobs.promote(&id).unwrap());
        jobs.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
    }
    assert_eq!(jobs.list().len(), 129); // 128 durable terminal + one running
    assert_eq!(jobs.get(&running).unwrap().state, JobState::Running);
    assert!(jobs.get(&oldest).is_some());
    assert!(jobs.get(&evicted).is_none());
    let result = tokio::time::timeout(Duration::from_secs(30), &mut wait).await.unwrap();
    assert!(!result.is_error, "{}", result.output);
    let data: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(data["job"]["state"], "timed_out");
    assert_eq!(data["output"], output);
    // A new wait also finds the evicted job, but not from another session.
    let result = crate::bridge_mcp::jobs::control(Some(store), &sid, &jobs, &args, CancellationToken::new()).await;
    assert!(!result.is_error);
    assert_eq!(serde_json::from_str::<Value>(&result.output).unwrap()["output"], output);
    let result =
        crate::bridge_mcp::jobs::control(Some(store), "wrong-session", &jobs, &args, CancellationToken::new()).await;
    assert!(result.is_error);
    f.shutdown().await;
}
