//! Failed and stopped wakes, and what a revert does to notices.

use super::*;

#[harness_fixture_test::test]
async fn revert_cancels_pending_origin_jobs_before_the_checkpoint_change() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    script_reply(&f);
    let outcome =
        handle.submit_turn_channel(TurnRequest::new("checkpoint before job")).await.unwrap().await.unwrap().unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    script_reply(&f);
    let later = handle
        .submit_turn_channel(TurnRequest::new("context that will be reverted"))
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(later.status, RunStatus::Succeeded);
    let (cancelled_tx, cancelled_rx) = oneshot::channel();
    let cancel = CancelToken::new();
    cancel.register_abort_hook(move || {
        let _ = cancelled_tx.send(());
    });
    let id = jobs.register_bridge_job(JobKind::Exec, "must settle before revert".into(), cancel, later.run_id.as_str());
    assert!(jobs.promote(&id).unwrap());
    let already_queued = "success-before-revert";
    let data = json!({"job_id":already_queued,"job_kind":"exec","status":"succeeded","origin_run_id":later.run_id});
    f.service
        .store
        .enqueue_job_notification(already_queued, &sid, "job.bridge", &data.to_string(), auth::now_ms())
        .unwrap();
    let completed_race = jobs.register_bridge_job(
        JobKind::Exec,
        "finishes during rewind".into(),
        CancelToken::new(),
        later.run_id.as_str(),
    );
    assert!(jobs.promote(&completed_race).unwrap());
    let (stopping_tx, stopping_rx) = oneshot::channel();
    let (finish_tx, finish_rx) = oneshot::channel();
    let exec_jobs = jobs.clone();
    let exec_id = id.clone();
    let race_id = completed_race.clone();
    let worker = tokio::spawn(async move {
        cancelled_rx.await.unwrap();
        let _ = stopping_tx.send(());
        finish_rx.await.unwrap();
        exec_jobs.finish_job(&exec_id, JobState::Cancelled, None, vec![], None);
        exec_jobs.finish_job(&race_id, JobState::Succeeded, Some(0), vec![], None);
    });
    let params = test_support::command(
        "revert-job-origin",
        json!({"session_id":sid,"target_checkpoint_id":checkpoint,"expected_seq":f.seq(&sid),"mode":"context_only"}),
    );
    let other = f
        .service
        .session_create(&f.admin, test_support::command("create-independent", json!({"workspace_id":"isolated"})))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(sid, other);
    let undo = f.service.session_context_mutate(&f.admin, "session.revert", params);
    let concurrent = async {
        stopping_rx.await.unwrap();
        let input = |id: &str, session: &str| {
            test_support::command(
                id,
                json!({"session_id":session,"skip_prefetch":true,"content":[{"type":"text","text":"independent submission"}]}),
            )
        };
        assert!(f.service.turn_send(&f.admin, input("same-blocked", &sid)).await.is_err());
        f.service.turn_send(&f.admin, input("other-not-blocked", &other)).await.unwrap();
        finish_tx.send(()).unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(undo, concurrent) }).await.unwrap();
    outcome.unwrap();
    worker.await.unwrap();
    for job in [&id, &completed_race] {
        let notice = f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap();
        assert!(notice.delivered_at.is_some());
        assert_eq!(serde_json::from_str::<Value>(&notice.payload).unwrap()["withdrawn"], true);
    }
    assert_eq!(jobs.get(&id).unwrap().state, JobState::Cancelled);
    assert!(jobs.is_settled(&id));
    let withdrawn = f.service.store.get_job_notification(already_queued).unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&withdrawn.payload).unwrap()["withdrawn"], true);
    assert!(f.events(&sid, "input.enqueued").iter().all(|event| event["role"] != "system_notification"));
    // The independent session's turn is settled by a detached task; let it release the store first.
    f.at_rest(&other).await;
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn no_op_files_rewind_preserves_cancelled_job_notification() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    script_reply(&f);
    assert_eq!(
        handle.submit_turn_channel(TurnRequest::new("before job")).await.unwrap().await.unwrap().unwrap().status,
        RunStatus::Succeeded
    );
    let target = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    script_reply(&f);
    let later = handle
        .submit_turn_channel(TurnRequest::new("later turn with no file writes"))
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(later.status, RunStatus::Succeeded);
    let (stopped, stopping) = oneshot::channel();
    let cancel = CancelToken::new();
    cancel.register_abort_hook(move || {
        let _ = stopped.send(());
    });
    let job = jobs.register_bridge_job(JobKind::Exec, "no file writes".into(), cancel, later.run_id.as_str());
    assert!(jobs.promote(&job).unwrap());
    script_reply(&f);
    let settle = async {
        stopping.await.unwrap();
        jobs.finish_job(&job, JobState::Cancelled, None, vec![], None);
    };
    let params = test_support::command(
        "no-op-job-revert",
        json!({"session_id":sid,"target_checkpoint_id":target,"expected_seq":f.seq(&sid),"mode":"files_only"}),
    );
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(f.service.session_context_mutate(&f.admin, "session.revert", params), settle)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap_err().message, "NOTHING_TO_REVERT");
    let receipt = delivered(&f, &format!("notif-job-{job}")).await;
    let payload: Value = serde_json::from_str(&receipt.payload).unwrap();
    assert_eq!(payload["status"], "cancelled");
    assert_eq!(payload["origin_run_id"], later.run_id.as_str());
    assert!(payload["withdrawn"].is_null());
    assert!(f.events(&sid, "input.enqueued").iter().any(|e| e["role"] == "system_notification"));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn failed_wake_keeps_late_writes_revertible_without_acknowledging_receipt() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "before-B");
    let job = jobs.register_bridge_job(JobKind::RunCode, "late write".into(), CancelToken::new(), "before-B");
    assert!(jobs.promote(&job).unwrap());

    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let scope = crate::bridge_mcp::jobs::RunningJob {
        queue: Default::default(),
        id: job.clone(),
        origin: RunId::new("before-B"),
        execution: Default::default(),
        progress: Default::default(),
        full_output: Default::default(),
        exec_status: Default::default(),
    };
    let result = crate::bridge_mcp::jobs::RUNNING_JOB.scope(scope, runner.execute(CallId::new("late-write"),"run_code".into(),json!({"code":"return await h.write('late.txt', 'before B');","rationale":"Verify restoration of a journalled file written before the checkpoint"}), CancellationToken::new())).await;

    assert_eq!(result.applied_file_changes, 1, "{}", result.output);

    script_reply(&f);
    assert_eq!(
        handle.submit_turn_channel(TurnRequest::new("checkpoint B")).await.unwrap().await.unwrap().unwrap().status,
        RunStatus::Succeeded
    );
    let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    let (checkpoint_cut, prepared, completed): (i64, i64, i64) = f.service.store.read_with(|c| {
        Ok(c.query_row("SELECT cp.file_change_cut, fc.prepared_gseq, fc.completed_gseq FROM checkpoint cp CROSS JOIN file_change fc WHERE cp.id=?1 AND json_extract(fc.metadata_json,'$.bridge_job_id')=?2", (checkpoint.as_str(), job.as_str()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
    }).unwrap();
    assert!(prepared <= checkpoint_cut && completed <= checkpoint_cut);
    script_reply(&f);
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "notification failed".into(), retryable: false });
    jobs.finish_job_with_result(&job, JobState::Succeeded, Some(0), vec![], None, Some("wrote late.txt".into()), 1);
    wait_round(&mut rounds, 1).await;
    let receipt = f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap();
    assert!(receipt.delivered_at.is_none(), "failed wake must not acknowledge model delivery");
    let data: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT result_json FROM job WHERE id=?1", [job.as_str()], |r| r.get(0))?))
        .unwrap();
    let data: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(data["attribution"], "assigned");
    let wake_run = data["notification_run_id"].as_str().unwrap();
    let wake_checkpoint = data["checkpoint_id"].as_str().unwrap();
    let (status, wake_cut, membership): (String, i64, i64) = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(f.payload_json,'$.status'), cp.file_change_cut, fc.checkpoint_gseq
                FROM event f JOIN checkpoint cp ON cp.session_id=f.stream_id CROSS JOIN file_change fc
                WHERE f.stream_id=?1 AND f.run_id=?2 AND f.type='run.finished' AND cp.id=?3
                AND json_extract(fc.metadata_json,'$.bridge_job_id')=?4",
                (&sid, wake_run, wake_checkpoint, job.as_str()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(status, "failed");
    assert!(wake_cut > checkpoint_cut);
    assert_eq!(membership, wake_cut);
    let workspace = f.service.sessions.lock().unwrap()[&sid].workspace_root.clone();
    assert!(workspace.join("late.txt").is_file());
    let params = test_support::command(
        "late-revert",
        json!({"session_id":sid,"target_checkpoint_id":checkpoint,"expected_seq":f.seq(&sid),"mode":"files_only"}),
    );
    f.service.session_context_mutate(&f.admin, "session.revert", params).await.unwrap();
    assert!(!workspace.join("late.txt").exists());
    let result = runner.execute(CallId::new("another-write"), "run_code".into(),
        json!({"code":"return await h.write('another.txt', 'after first rewind');","rationale":"Exercise another journalled write before the second rewind"}),
        CancellationToken::new()).await;
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
    assert!(workspace.join("another.txt").is_file());
    let params = test_support::command(
        "late-revert-again",
        json!({"session_id":sid,"target_checkpoint_id":checkpoint,"expected_seq":f.seq(&sid),"mode":"files_only"}),
    );
    f.service.session_context_mutate(&f.admin, "session.revert", params).await.unwrap();
    assert!(!workspace.join("late.txt").exists());
    assert!(!workspace.join("another.txt").exists());
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn queued_user_checkpoint_follows_failed_wake_and_keeps_its_write() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "before-wake");
    let job = jobs.register_bridge_job(JobKind::RunCode, "wake write".into(), CancelToken::new(), "before-wake");
    assert!(jobs.promote(&job).unwrap());
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    *runner.policy_id.lock().unwrap() = "auto_approve".into();
    let scope = crate::bridge_mcp::jobs::RunningJob {
        queue: Default::default(),
        id: job.clone(),
        origin: RunId::new("before-wake"),
        execution: Default::default(),
        progress: Default::default(),
        full_output: Default::default(),
        exec_status: Default::default(),
    };
    let result = crate::bridge_mcp::jobs::RUNNING_JOB.scope(scope, runner.execute(CallId::new("wake-write"), "run_code".into(),
        json!({"code":"return await h.write('wake.txt', 'keep this');","rationale":"Journal a background write before the wake starts"}), CancellationToken::new())).await;
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "wake failed".into(), retryable: false });
    script_reply(&f);
    script_reply(&f);
    jobs.finish_job_with_result(&job, JobState::Succeeded, Some(0), vec![], None, Some("wrote wake.txt".into()), 1);
    f.until("a request to the model", || !f.model.requests.lock().unwrap().is_empty()).await;
    let mut request = TurnRequest::new("queued user input C").with_input_id("input-C");
    request.accepted_message_id = Some(MessageId::new("accepted-input-C"));
    let c = handle.submit_turn_channel(request).await.unwrap();
    let queued = handle.snapshot().await.unwrap();
    assert_eq!(queued.state, SessionActorState::Running);
    assert_eq!(queued.pending_turns, 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    release.notify_one();
    let c = tokio::time::timeout(Duration::from_secs(30), c).await.unwrap().unwrap().unwrap();
    assert_eq!(c.status, RunStatus::Succeeded);
    wait_round(&mut rounds, 1).await;
    let checkpoint_c = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    let (wake_cut, c_cut, wake_finished, c_sealed, status): (i64, i64, i64, i64, String) = f.service.store.read_with(|db| {
        Ok(db.query_row("SELECT w.file_change_cut, c.file_change_cut, e.gseq, c.through_gseq, json_extract(e.payload_json,'$.status')
                FROM job j JOIN checkpoint w ON w.id=json_extract(j.result_json,'$.checkpoint_id')
                JOIN event e ON e.stream_id=j.session_id AND e.run_id=json_extract(j.result_json,'$.notification_run_id') AND e.type='run.finished'
                CROSS JOIN checkpoint c WHERE j.id=?1 AND c.id=?2", (job.as_str(), checkpoint_c.as_str()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?)
    }).unwrap();
    assert_eq!(status, "failed");
    assert!(wake_cut < c_cut && wake_finished < c_sealed);
    assert!(f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap().delivered_at.is_some());
    let result = runner.execute(CallId::new("after-c"), "run_code".into(),
        json!({"code":"return await h.write('after-c.txt', 'revert this');","rationale":"Verify C keeps the background write while reverting a later regular write"}),
        CancellationToken::new()).await;
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
    let params = test_support::command(
        "revert-to-c",
        json!({"session_id":sid,"target_checkpoint_id":checkpoint_c,"expected_seq":f.seq(&sid),"mode":"files_only"}),
    );
    f.service.session_context_mutate(&f.admin, "session.revert", params).await.unwrap();
    let workspace = f.service.sessions.lock().unwrap()[&sid].workspace_root.clone();
    assert_eq!(std::fs::read_to_string(workspace.join("wake.txt")).unwrap(), "keep this");
    assert!(!workspace.join("after-c.txt").exists());
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn provider_failed_wake_pauses_all_notifications_across_restart_until_user_succeeds() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    let store = &f.service.store;
    let enqueue = |id: &str, kind: &str, token: &str| {
        let data = json!({"job_id": id,"job_kind":kind,"status":"failed","summary":token});
        assert!(store.enqueue_job_notification(id, &sid, kind, &data.to_string(), auth::now_ms()).unwrap());
    };
    let paused = || store.read_with(|db| harness_store::job_notifications::job_wakes_paused(db, &sid)).unwrap();
    let delivered = |id| store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some();
    let markers = ["ORIGINAL_NOTICE", "DAEMON_NOTICE", "COMMAND_NOTICE", "NEXT_CHILD_NOTICE"];
    *f.model.failure_after_script.lock().unwrap() = Some(ProviderError::RateLimited {
        message: "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore)".into(),
        retry_after_ms: None,
    });
    enqueue("first-child", "job.subagent", markers[0]);
    jobs.wake_notifications();
    wait_round(&mut rounds, 1).await;
    assert!(paused());
    assert!(!delivered("first-child"));
    let enqueued = f.events(&sid, "input.enqueued");
    assert_eq!(enqueued.len(), 1, "the failed card remains in the timeline");
    assert!(!handle
        .context_snapshot()
        .await
        .unwrap()
        .window_messages
        .iter()
        .any(|m| m.id.as_str() == enqueued[0]["message_id"].as_str().unwrap()));
    for ((id, kind), marker) in
        [("daemon", "daemon"), ("command", "job.bridge"), ("next-child", "job.subagent")].into_iter().zip(&markers[1..])
    {
        enqueue(id, kind, marker);
        jobs.wake_notifications();
    }
    wait_round(&mut rounds, 2).await;
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    f.service.shutdown().await;
    let restarted = f.restart();
    let (jobs, mut rounds) = worker_state(&restarted, &sid);
    wait_round(&mut rounds, 1).await;
    assert!(paused());
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    assert_eq!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 4);

    // A failed user attempt does not clear the circuit or consume results.
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "still offline".into(), retryable: false });
    let submit = |command_id| {
        test_support::command(
            command_id,
            json!({
                "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Check saved results"}]
            }),
        )
    };
    restarted.turn_send(&f.admin, submit("user-retry-failed")).await.unwrap();
    f.runs_finish(&sid, 2).await;
    assert!(paused());
    assert_eq!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 4);
    script_reply(&f);
    restarted.turn_send(&f.admin, submit("user-retry-ok")).await.unwrap();
    f.runs_finish(&sid, 3).await;
    assert!(!paused());
    for id in ["first-child", "daemon", "command", "next-child"] {
        assert!(delivered(id), "{id}");
    }
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let model_text = request.messages.iter().map(message_text).collect::<Vec<_>>().join("\n");
        for marker in markers {
            assert_eq!(model_text.matches(marker).count(), 1, "{model_text}");
        }
    }
    assert_eq!(f.events(&sid, "input.enqueued").iter().filter(|e| e["role"] == "system_notification").count(), 1);
    script_reply(&f);
    enqueue("normal-daemon", "daemon", "AFTER_RECOVERY_NOTICE");
    jobs.wake_notifications();
    f.until("the notice of the daemon", || delivered("normal-daemon")).await;
    assert_eq!(f.model.requests.lock().unwrap().len(), 4);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn failed_delivery_receipt_rolls_back_the_metered_terminal_event() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER fail_job_receipt BEFORE UPDATE OF delivered_at ON job_notification
                 BEGIN SELECT RAISE(ABORT, 'test receipt write failed'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::Usage {
        usage: TokenUsage { input_tokens: 96, output_tokens: 17, ..Default::default() },
    }]);
    let job = jobs.register_job(JobKind::Exec, "metered job", CancelToken::default());
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    f.until("a request to the model", || !f.model.requests.lock().unwrap().is_empty()).await;
    let queued = handle.submit_turn_channel(TurnRequest::new("must not start before receipt")).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1);
    // One usage item, followed by the gated terminal item.
    release.notify_one();
    wait_round(&mut rounds, 1).await;
    assert!(matches!(queued.await.unwrap(), Err(RuntimeError::ActorClosed)));

    let id = format!("notif-job-{}", job.as_str());
    assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none());
    assert!(f.events(&sid, "run.finished").is_empty());
    assert!(f.events(&sid, "checkpoint.sealed").is_empty());
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn cancelled_wake_seals_checkpoint_with_receipt() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "cancel-wake-origin");
    let job = jobs.register_bridge_job(JobKind::Exec, "cancel wake".into(), CancelToken::new(), "cancel-wake-origin");
    assert!(jobs.promote(&job).unwrap());
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    script_reply(&f);
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    f.until("a request to the model", || !f.model.requests.lock().unwrap().is_empty()).await;
    assert!(handle.cancel_active_turn().await.unwrap());
    wait_round(&mut rounds, 1).await;
    assert!(f.service.store.get_job_notification(&format!("notif-job-{job}")).unwrap().unwrap().delivered_at.is_some());
    let terminal_status = f.service.store.read_with(|db| {
        Ok(db.query_row("SELECT json_extract(e.payload_json,'$.status') FROM job j
                JOIN checkpoint c ON c.id=json_extract(j.result_json,'$.checkpoint_id')
                JOIN event e ON e.stream_id=c.session_id AND e.run_id=json_extract(j.result_json,'$.notification_run_id')
                WHERE j.id=?1 AND e.type='run.finished' AND e.gseq>c.through_gseq", [job.as_str()], |r| r.get::<_, String>(0))?)
    }).unwrap();
    assert_eq!(terminal_status, "cancelled");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn user_stop_keeps_old_and_late_receipts_without_starting_turns() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    let store = &f.service.store;
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release);
    script_reply(&f);
    let stopped = handle.submit_turn_channel(TurnRequest::new("stopped work")).await.unwrap();
    // The model holds its pause from here on. A stop that comes earlier leaves the pause to the next turn.
    f.until("the turn to take the first event", || f.model.paused_streams.load(Ordering::SeqCst) == 1).await;
    let run = f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
    let enqueue = |i: u32| {
        let id = format!("old-receipt-{i}");
        let kind = if i.is_multiple_of(2) { "job.bridge" } else { "job.subagent" };
        let payload = json!({"job_id":id,"job_kind":kind,"status":"succeeded","origin_run_id":run,"summary":format!("OLD_RESULT_{i}")});
        assert!(store.enqueue_job_notification(&id, &sid, kind, &payload.to_string(), auth::now_ms()).unwrap());
    };
    for i in 0..11 {
        enqueue(i);
    }
    // One notice was already admitted behind the old run before Stop acquired the gate.
    let row = store.get_job_notification("old-receipt-0").unwrap().unwrap();
    let queued = accept_notification(store, &f.service.dispatcher, &row).unwrap().unwrap();
    let receipt_reply = handle.submit_turn_channel(queued).await.unwrap();
    f.service
        .turn_interrupt(
            &f.admin,
            test_support::command(
                "explicit-stop",
                json!({
                    "session_id":sid,"run_id":run,"reason":"user_stop"
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(stopped.await.unwrap().unwrap().status, RunStatus::Cancelled);
    assert!(matches!(receipt_reply.await.unwrap(), Err(RuntimeError::JobWakeDeferred)));
    for i in 11..15 {
        enqueue(i);
    }
    let prior = *rounds.borrow_and_update();
    jobs.wake_notifications();
    wait_round(&mut rounds, prior + 1).await;
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    assert_eq!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 15);
    assert!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().iter().all(|row| serde_json::from_str::<
        Value,
    >(&row.payload)
    .unwrap()["deferred_until_user"]
        == true));

    let before_user = f.model.requests.lock().unwrap().len();
    submit_deferred_results_turn(&f, &sid, "resume-after-stop").await;
    assert!(latest_deferred_notes(&f).iter().any(|note| note.contains("OLD_RESULT_")));
    assert_eq!(f.model.requests.lock().unwrap().len(), before_user + 1);
    // A callback from the stopped generation is still parked even after a successful user turn.
    enqueue(15);
    assert_eq!(
        serde_json::from_str::<Value>(&store.get_job_notification("old-receipt-15").unwrap().unwrap().payload).unwrap()
            ["deferred_until_user"],
        true
    );
    f.shutdown().await;
}

/// A session whose job notice `child` started a turn that failed because the model could not be reached.
async fn session_with_a_failed_wake() -> (Fixture, String) {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "bridge start timed out".into(), retryable: true });
    let data = json!({"job_id":"child","job_kind":"job.subagent","status":"succeeded","summary":"CHILD_RESULT"});
    let store = &f.service.store;
    assert!(store.enqueue_job_notification("child", &sid, "job.subagent", &data.to_string(), 1).unwrap());
    jobs.wake_notifications();
    runs_finish(&f, &sid, 1).await;
    (f, sid)
}

async fn runs_finish(f: &Fixture, sid: &str, runs: usize) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while f.events(sid, "run.finished").len() < runs {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run starts and ends by itself");
}

fn wake_retry_at(f: &Fixture, sid: &str) -> Option<i64> {
    f.service.store.read_with(|db| harness_store::job_notifications::wake_retry_at(db, sid)).unwrap()
}

/// Instead of in half a minute.
fn end_pause_soon(f: &Fixture, sid: &str) {
    let (key, value) = (format!("job_wake_paused:{sid}"), json!({"retry_at_ms": auth::now_ms() + 300}));
    f.service.store.write_with(move |tx, _| meta::set(tx, &key, &value)).unwrap();
}

/// The second try delivered the notice, and nothing of the failure is left.
async fn assert_second_try_worked(f: &Fixture, sid: &str) {
    runs_finish(f, sid, 2).await;
    let second = &f.events(sid, "run.finished")[1];
    assert_eq!((&second["status"], &second["retry_at_ms"]), (&json!("succeeded"), &Value::Null));
    assert!(delivered(f, "child").await.delivered_at.is_some());
    assert_eq!(f.events(sid, "input.enqueued").len(), 1, "both tries belong to the same card");
    assert_eq!(wake_retry_at(f, sid), None);
    let failures = f.service.store.read_with(|db| meta::get_raw(db, &format!("job_wake_failures:{sid}")));
    assert_eq!(failures.unwrap(), None, "the next failure is the first one again");
}

#[harness_fixture_test::test]
async fn a_wake_that_failed_for_a_passing_reason_is_tried_again_without_the_user() {
    let before = auth::now_ms();
    let (f, sid) = session_with_a_failed_wake().await;
    let at_ms = wake_retry_at(&f, &sid).expect("the pause has an end");
    assert!((before + 30_000..=auth::now_ms() + 30_000).contains(&at_ms));
    assert_eq!(f.events(&sid, "run.finished")[0]["retry_at_ms"], at_ms, "the page can say when");
    assert_eq!(f.service.store.get_job_notification("child").unwrap().unwrap().delivered_at, None);

    // One round during the pause sets the timer. Nobody wakes the session after that.
    script_reply(&f);
    end_pause_soon(&f, &sid);
    worker_state(&f.service, &sid).0.wake_notifications();
    assert_second_try_worked(&f, &sid).await;
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_failed_wake_is_tried_again_after_a_restart() {
    let (f, sid) = session_with_a_failed_wake().await;
    f.service.shutdown().await;
    script_reply(&f);
    end_pause_soon(&f, &sid);
    f.restart();
    assert_second_try_worked(&f, &sid).await;
    f.shutdown().await;
}

/// A user's turn that took the held notice `child` along. It waits in its first step, which calls a tool.
async fn user_turn_with_the_held_notice(f: &Fixture, sid: &str) -> Arc<tokio::sync::Notify> {
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    let read = ModelEvent::ToolCall {
        call_id: CallId::new("read-missing"),
        name: "read".into(),
        input: json!({"path":"missing-file"}),
    };
    f.model.scripts.lock().unwrap().push_back(vec![read]);
    script_reply(f);
    let content = json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"go on"}]});
    f.service.turn_send(&f.admin, test_support::command("user-goes-on", content)).await.unwrap();
    f.until("the model to call the tool", || f.model.paused_streams.load(Ordering::SeqCst) == 1).await;
    assert!(latest_deferred_notes(f).iter().any(|note| note.contains("CHILD_RESULT")));
    release
}

/// The turn went on after its tool, and nothing is left to deliver.
async fn assert_turn_was_not_cut(f: &Fixture, sid: &str) {
    runs_finish(f, sid, 2).await;
    assert_eq!(f.events(sid, "run.finished")[1]["reason"], "succeeded", "a notice it carries must not end the turn");
    assert!(delivered(f, "child").await.delivered_at.is_some());
    assert_eq!(f.events(sid, "run.started").len(), 2, "the notice needs no turn of its own");
}

#[harness_fixture_test::test]
async fn the_end_of_the_pause_does_not_queue_a_notice_that_the_running_turn_carries() {
    let (f, sid) = session_with_a_failed_wake().await;
    let release = user_turn_with_the_held_notice(&f, &sid).await;
    let handle = f.service.ensure_session(&sid).unwrap();
    end_pause_soon(&f, &sid);
    worker_state(&f.service, &sid).0.wake_notifications();
    f.until("the pause to end", || wake_retry_at(&f, &sid).is_none()).await;
    for _ in 0..100 {
        assert_eq!(handle.snapshot().await.unwrap().pending_turns, 0);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    release.notify_one();
    assert_turn_was_not_cut(&f, &sid).await;
    f.shutdown().await;
}

/// The notice can also be in the queue already when the user's turn before it begins and takes it along.
#[harness_fixture_test::test]
async fn a_turn_does_not_end_for_a_queued_notice_that_it_carries() {
    let (f, sid) = session_with_a_failed_wake().await;
    let release = user_turn_with_the_held_notice(&f, &sid).await;
    let handle = f.service.ensure_session(&sid).unwrap();
    let store = &f.service.store;
    let pause = format!("job_wake_paused:{sid}");
    store.write_with(move |tx, _| meta::delete(tx, &pause)).unwrap();
    let row = store.get_job_notification("child").unwrap().unwrap();
    let notice = accept_notification(store, &f.service.dispatcher, &row).unwrap().unwrap();
    let notice = handle.submit_turn_channel(notice).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1);
    release.notify_one();
    assert_turn_was_not_cut(&f, &sid).await;
    assert!(matches!(notice.await.unwrap(), Err(RuntimeError::JobWakeDeferred)));
    f.shutdown().await;
}
