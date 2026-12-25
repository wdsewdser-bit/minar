//! How notices reach an idle or a busy session.

use super::*;
use crate::runtime_bridge::backend_streams::tests::poll_with_a_busy_writer;
use harness_runtime::TurnOutcome;

// A recovery trigger carries the exhausted member's account and route, not
// a model override for the actor that consumes the notification.
#[harness_fixture_test::test]
async fn quota_resume_does_not_override_the_receiving_session() {
    let f = Fixture::new();
    let sid = f.create();
    let payload = json!({"job_id":"foreign-resume","job_kind":"quota.resume","status":"ready",
        "quota_account":"gpt:member-account","provider_id":"chatgpt","model_id":"member-model"});
    f.service
        .store
        .enqueue_job_notification("foreign-resume", &sid, "quota.resume", &payload.to_string(), auth::now_ms())
        .unwrap();
    let pending = f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap();
    let req = accept_notification(&f.service.store, &f.service.dispatcher, &pending[0]).unwrap().unwrap();
    assert!(req.override_selector.is_none(), "recovery must let the receiver route its own turn");
    f.shutdown().await;
}

/// Left in the queue, a notice nobody can read ends every round before the later ones.
#[harness_fixture_test::test]
async fn an_unreadable_notice_is_recorded_and_the_later_ones_go_on() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    script_reply(&f);
    let store = &f.service.store;
    let no_text = r#"{"job_id":7}"#;
    let broken = [
        ("deploy.continue", no_text),
        ("quota.resume", no_text),
        ("quota.wrap", no_text),
        ("job.subagent", no_text),
        ("job.bridge", no_text),
        (AUTO_WAKE_KIND, r#"{"job_id":"no route"}"#),
    ];
    for (at, (kind, payload)) in (1..).zip(broken) {
        store.enqueue_job_notification(&format!("broken-{kind}"), &sid, kind, payload, at).unwrap();
    }
    let whole = json!({"job_id": "whole", "status": "succeeded", "summary": "WHOLE"}).to_string();
    store.enqueue_job_notification("whole", &sid, "job.bridge", &whole, 9).unwrap();
    jobs.wake_notifications();
    f.until("the notice behind the unreadable ones", || {
        store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty()
    })
    .await;
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(serde_json::to_string(&requests[0].messages).unwrap().contains("WHOLE"));
    let errors: Vec<_> = f.events(&sid, "error.recorded").iter().map(|e| e["message_key"].to_string()).collect();
    assert_eq!(errors.len(), broken.len(), "{errors:?}");
    for (kind, _) in broken {
        assert!(errors.iter().any(|error| error.contains(&format!("broken-{kind}"))), "{kind}: {errors:?}");
    }
    f.shutdown().await;
}

/// A round shares its worker threads with every other session, so none of its steps may wait there for a busy database.
#[harness_fixture_test::test]
async fn a_round_waits_for_the_database_off_the_worker_threads() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    script_reply(&f);
    let store = &f.service.store;
    let read = json!({"job_id": "read", "status": "exited", "result_read": true}).to_string();
    let whole = json!({"job_id": "whole", "status": "succeeded", "summary": "WHOLE"}).to_string();
    store.enqueue_job_notification("read", &sid, "daemon", &read, 1).unwrap();
    store.enqueue_job_notification("whole", &sid, "job.bridge", &whole, 2).unwrap();
    let drain = Arc::new(Drain::new(&f.service, sid.clone(), handle, jobs, Default::default()));
    poll_with_a_busy_writer(&f, drain.round(Scope::All), || ()).await.unwrap();
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "the notice was delivered");
    assert!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    drop(drain);
    f.shutdown().await;
}

/// Only a full round knows whether a cue still waits: the other listeners never see one.
#[harness_fixture_test::test]
async fn rounds_of_the_other_listeners_do_not_restart_the_retry_delay() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    let drain = Arc::new(Drain::new(&f.service, sid, handle, jobs, Default::default()));
    drain.retry_attempt.store(3, Ordering::Release);
    for (scope, attempt) in [(Scope::Running, 3), (Scope::Urgent, 3), (Scope::All, 0)] {
        drain.round(scope).await.unwrap();
        assert_eq!(drain.retry_attempt.load(Ordering::Acquire), attempt);
    }
    drop(drain);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn subagent_completion_reaches_tool_boundary_inside_a_notification_turn() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("notice-read"),
            name: "read".into(),
            input: json!({"path":"missing"}),
        }],
        vec![ModelEvent::TextDelta { text: "second result handled".into() }],
    ]);
    enqueue_subagent_result(&f, &sid, "one", "one", "FIRST_NOTICE", false, 1);
    jobs.wake_notifications();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.model.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        enqueue_subagent_result(&f, &sid, "two", "two", "SECOND_NOTICE", false, 2);
        jobs.wake_notifications();
        while handle.snapshot().await.unwrap().pending_turns != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        release.notify_one();
        while !f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let text = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(text.find("notice-read").unwrap() < text.find("SECOND_NOTICE").unwrap());
    assert_eq!(f.events(&sid, "input.enqueued").len(), 2);
    f.shutdown().await;
}

/// A native run asks at each batch boundary whether to end for a queued input. A child report it
/// has already read must not end it: that notice is cancelled and nothing would start the next run.
#[harness_fixture_test::test]
async fn native_batch_boundary_forgets_a_child_report_already_read() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    script_reply(&f);
    let busy = handle.submit_turn_channel(TurnRequest::new("long turn")).await.unwrap();
    enqueue_subagent_result(&f, &sid, "read", "child-read", "READ_REPORT", false, 1);
    jobs.wake_notifications();
    tokio::time::timeout(Duration::from_secs(30), async {
        while handle.snapshot().await.unwrap().pending_turns != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child report was not queued behind the running turn");

    let mcp = f.service.registry.bridge_mcp();
    let control = Arc::new(harness_runtime::TurnInputControl::default());
    control.enqueue(false);
    mcp.bind_bridge_turn(
        &sid,
        "native-run".into(),
        &CancellationToken::new(),
        CancellationToken::new(),
        Some(("boundary-token".into(), control)),
    );
    mcp.input_waiting("boundary-token").await;
    assert_eq!(handle.snapshot().await.unwrap().pending_turns, 1, "an unread report still ends the run");

    f.service
        .store
        .write_with(|tx, _| harness_store::mark_job_notification_delivered_in_tx(tx, "notif-subagent-read", 2))
        .unwrap();
    mcp.input_waiting("boundary-token").await;
    let snapshot = handle.snapshot().await.unwrap();
    assert_eq!(snapshot.pending_turns, 0, "a read report must not end the run");
    assert_eq!(snapshot.state, SessionActorState::Running);
    release.notify_one();
    assert_eq!(busy.await.unwrap().unwrap().status, RunStatus::Succeeded);
    f.shutdown().await;
}

/// A command that ends while a turn runs is queued at once; it does not wait for an idle actor.
#[harness_fixture_test::test]
async fn native_completion_is_queued_while_the_turn_runs() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "detached-origin");
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    script_reply(&f);
    script_reply(&f);
    let busy = handle.submit_turn_channel(TurnRequest::new("another user turn")).await.unwrap();
    let id = jobs.register_bridge_job(JobKind::Exec, "busy completion".into(), CancelToken::new(), "detached-origin");
    assert!(jobs.promote(&id).unwrap());
    jobs.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
    queued_behind_the_run(&f, &sid, &handle).await;
    assert_eq!(f.events(&sid, "input.enqueued")[0]["role"], "system_notification");
    release.notify_one();
    assert_eq!(busy.await.unwrap().unwrap().status, RunStatus::Succeeded);
    wait_round(&mut rounds, 1).await;
    assert_eq!(f.model.requests.lock().unwrap().len(), 2);
    assert!(f.service.store.get_job_notification(&format!("notif-job-{id}")).unwrap().unwrap().delivered_at.is_some());
    f.shutdown().await;
}

/// A run whose first answer makes these calls. A command ends before their results are there, so its notice waits for
/// the end of the batch. Returns the run, and what the model was sent in all.
async fn a_command_ends_during(calls: Vec<ModelEvent>) -> (Fixture, String, TurnOutcome, Vec<PreparedRequest>) {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "detached-origin");
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    let pauses = calls.len(); // the model waits after each of its events
    f.model.scripts.lock().unwrap().extend([
        calls,
        vec![ModelEvent::TextDelta { text: "notice handled".into() }],
        vec![ModelEvent::TextDelta { text: "LATER_STEP_OF_THE_FIRST_RUN".into() }],
    ]);
    let first = handle.submit_turn_channel(TurnRequest::new("a long task")).await.unwrap();
    let id =
        jobs.register_bridge_job(JobKind::Exec, "mid-run completion".into(), CancelToken::new(), "detached-origin");
    assert!(jobs.promote(&id).unwrap());
    let output = Some("MID_RUN_COMMAND_OUTPUT".into());
    jobs.finish_job_with_result(&id, JobState::Succeeded, Some(0), vec![], None, output, 0);
    queued_behind_the_run(&f, &sid, &handle).await;
    for pause in 1..=pauses {
        f.until("the model to wait", || f.model.paused_streams.load(Ordering::SeqCst) == pause).await;
        release.notify_one();
    }
    let first = first.await.unwrap().unwrap();
    assert_eq!(first.status, RunStatus::Succeeded);
    assert!(
        first.events.iter().any(|event| matches!(event,
        PersistentEvent::RunFinished { reason, .. } if reason == "batch_boundary")),
        "{:?}",
        first.events
    );
    wait_round(&mut rounds, 1).await;
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the first run must not request another model step before the notice");
    (f, sid, first, requests)
}

fn call(id: &str, name: &str, input: Value) -> ModelEvent {
    ModelEvent::ToolCall { call_id: CallId::new(id), name: name.into(), input }
}

/// The run does not go on to its next model step with a finished command still waiting behind it.
#[harness_fixture_test::test]
async fn a_finished_command_is_delivered_after_the_current_tool_batch() {
    let calls = vec![call("read-missing", "read", json!({"path":"missing-file"}))];
    let (f, _, first, requests) = a_command_ends_during(calls).await;
    assert_eq!(first.tool_outputs.len(), 1, "the tool batch in flight was completed first");
    let sent = serde_json::to_string(&requests[1].messages).unwrap();
    let (tool_at, notice_at) = (
        sent.find("read-missing").expect("tool batch kept in context"),
        sent.find("MID_RUN_COMMAND_OUTPUT").expect("notice delivered"),
    );
    assert!(tool_at < notice_at, "the notice follows the finished tool batch");
    assert!(sent.contains("continue that work"), "the model is told it may be mid-task");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_notice_is_delivered_in_the_window_that_the_model_asked_for_in_the_same_batch() {
    let ledger =
        json!({"task_id":"t","title":"Task","status":"in_progress","text":"Did part one","next_step":"Do part two"});
    let calls = vec![call("save", "ledger_append", ledger), call("switch", "context", json!({"action":"new"}))];
    let (f, sid, first, requests) = a_command_ends_during(calls).await;
    assert!(first.tool_outputs.iter().all(|output| !output.is_error), "{:?}", first.tool_outputs);
    assert_eq!(f.events(&sid, "context.api_window").len(), 1);
    let sent = serde_json::to_string(&requests[1].messages).unwrap();
    let (window, notice) = (sent.find("[Harness context handoff"), sent.find("MID_RUN_COMMAND_OUTPUT"));
    assert!(window.is_some() && window < notice, "{sent}");
    f.shutdown().await;
}

/// Subagent results keep waiting for an idle actor: only command and daemon notices are queued mid-turn.
#[test]
fn commands_children_and_daemons_follow_the_tool_boundary() {
    for kind in ["job.bridge", "job.exec", "job.run_code", "daemon", "job.subagent"] {
        assert!(delivers_at_tool_boundary(kind), "{kind}");
    }
    for kind in ["quota.wrap", "quota.resume", AUTO_WAKE_KIND] {
        assert!(!delivers_at_tool_boundary(kind), "{kind}");
    }
}

#[harness_fixture_test::test]
async fn stale_notification_batch_is_refused_without_accepting_pending_member() {
    let f = Fixture::new();
    let sid = f.create();
    let notice = |id: &str| {
        let payload = json!({"job_id":id,"job_kind":"exec","status":"succeeded"});
        f.service.store.enqueue_job_notification(id, &sid, "job.bridge", &payload.to_string(), 1).unwrap();
        f.service.store.get_job_notification(id).unwrap().unwrap()
    };
    let pending = notice("pending-member");
    let stale = notice("withdrawn-member");
    f.service
        .store
        .write_with(|tx, _| {
            harness_store::mark_job_notification_delivered_in_tx(tx, "withdrawn-member", 2)?;
            Ok(())
        })
        .unwrap();
    assert!(accept_notifications(&f.service.store, &f.service.dispatcher, &[pending.clone(), stale], None)
        .unwrap()
        .is_none());
    assert!(f.events(&sid, "input.enqueued").is_empty());
    assert!(f.service.store.get_job_notification("pending-member").unwrap().unwrap().delivered_at.is_none());
    assert!(accept_notification(&f.service.store, &f.service.dispatcher, &pending).unwrap().is_some());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn idle_actor_is_woken_by_job_completion() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Idle);
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    script_metered_reply(&f);
    let job = jobs.register_job(JobKind::Exec, "build <output>", CancelToken::default());
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    let id = format!("notif-job-{}", job.as_str());
    assert!(f.service.store.get_job_notification(&id).unwrap().is_some());
    wait_round(&mut rounds, 1).await;

    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["role"], "system_notification");
    assert_eq!(inputs[0]["notification"]["id"], id);
    assert!(!inputs[0]["text"].as_str().unwrap().contains("<task-notification>"));
    let row = f.service.store.get_job_notification(&id).unwrap().unwrap();
    assert!(row.delivered_at.is_some());
    assert_eq!(f.events(&sid, "run.started")[0]["input_ids"], json!([inputs[0]["input_id"]]));
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished[0]["status"], "succeeded");
    assert_eq!(finished[0]["usage"]["input_tokens"], 128);
    assert_eq!(finished[0]["usage"]["output_tokens"], 17);
    {
        let requests = f.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].messages.iter().any(|m| m.source == Provenance::CoreSynthetic
            && m.blocks.iter().any(|b| matches!(b, Block::Text { text } if
                text.contains("<task-notification>") && text.contains("build &lt;output&gt;")))));
    }
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn busy_actor_queues_the_notice_and_delivers_it_after_the_active_turn() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&release));
    script_reply(&f);
    script_reply(&f);
    let active = handle.submit_turn_channel(TurnRequest::new("ordinary input")).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().state, SessionActorState::Running);
    let job = jobs.register_job(JobKind::Exec, "finish during the turn", CancelToken::default());
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    // The notice is queued behind the running turn at once, so its card and tool-boundary delivery do not wait for idle.
    queued_behind_the_run(&f, &sid, &handle).await;
    assert_eq!(*rounds.borrow(), 0);
    release.notify_one();
    assert_eq!(active.await.unwrap().unwrap().status, RunStatus::Succeeded);
    wait_round(&mut rounds, 1).await;
    assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), 2);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn repeated_completion_and_queue_rescan_do_not_repeat_the_model_turn() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    let job = jobs.register_job(JobKind::Exec, "first", CancelToken::default());
    script_reply(&f);
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    wait_round(&mut rounds, 1).await;
    let id = format!("notif-job-{}", job.as_str());
    let row = f.service.store.get_job_notification(&id).unwrap().unwrap();
    assert!(row.delivered_at.is_some());
    assert!(!f.service.store.enqueue_job_notification(&id, &sid, &row.kind, &row.payload, 2).unwrap());
    let next = jobs.register_job(JobKind::Exec, "second", CancelToken::default());
    script_reply(&f);
    let prior_round = *rounds.borrow_and_update();
    jobs.finish_job(&next, JobState::Succeeded, Some(0), vec![], None);
    wait_round(&mut rounds, prior_round + 1).await;

    assert_eq!(f.service.store.get_job_notification(&id).unwrap().unwrap(), row);
    assert_eq!(f.events(&sid, "input.enqueued").len(), 2);
    assert_eq!(f.events(&sid, "run.finished").len(), 2);
    assert_eq!(f.model.requests.lock().unwrap().len(), 2);
    f.shutdown().await;
}

/// A backlog of finished daemons and commands is delivered as one notice in one turn.
#[harness_fixture_test::test]
async fn a_backlog_of_daemon_and_command_notices_is_delivered_in_one_turn() {
    let f = Fixture::new();
    let sid = f.create();
    for n in 0..10i64 {
        let payload = json!({"version":1,"job_id":format!("daemon-{n}"),"job_kind":"daemon","status":"succeeded","summary":format!("BACKLOG_{n}_DONE")});
        assert!(f
            .service
            .store
            .enqueue_job_notification(&format!("notif-daemon-{n}"), &sid, "daemon", &payload.to_string(), 1 + n)
            .unwrap());
    }
    let payload = json!({"version":1,"job_id":"job-1","job_kind":"exec","status":"succeeded","summary":"COMMAND_DONE","applied_file_changes":1});
    assert!(f
        .service
        .store
        .enqueue_job_notification("notif-job-job-1", &sid, "job.bridge", &payload.to_string(), 20)
        .unwrap());
    script_reply(&f);
    // A restart resumes the pending notices.
    let restarted = f.restart();
    let (_, mut rounds) = worker_state(&restarted, &sid);
    wait_round(&mut rounds, 1).await;

    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1, "one notice for the whole backlog");
    assert_eq!(inputs[0]["notification"]["jobs"].as_array().unwrap().len(), 11);
    // A command later in the batch changed a file: the count is still carried by the notice, whose turn checkpoints it.
    assert_eq!(inputs[0]["notification"]["applied_file_changes"], 1);
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "one model turn for the whole backlog");
    let sent = serde_json::to_string(&requests[0].messages).unwrap();
    for mark in ["BACKLOG_0_DONE", "BACKLOG_9_DONE", "COMMAND_DONE"] {
        assert!(sent.contains(mark), "{mark}");
    }
    for id in (0..10).map(|n| format!("notif-daemon-{n}")).chain(["notif-job-job-1".to_owned()]) {
        assert!(f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_some(), "{id}");
    }
    f.shutdown().await;
}

/// A result the model already read, with no file changes to checkpoint, is settled without a turn.
#[harness_fixture_test::test]
async fn a_read_result_without_file_changes_is_settled_without_a_turn() {
    let f = Fixture::new();
    let sid = f.create();
    let read = json!({"version":1,"job_id":"job-read","job_kind":"exec","status":"succeeded","summary":"READ_ALREADY","result_read":true,"applied_file_changes":0});
    assert!(f
        .service
        .store
        .enqueue_job_notification("notif-job-job-read", &sid, "job.bridge", &read.to_string(), 1)
        .unwrap());
    // One with file changes is still delivered: its turn checkpoints them.
    let changed = json!({"version":1,"job_id":"job-changed","job_kind":"exec","status":"succeeded","summary":"CHANGED_FILES","result_read":true,"applied_file_changes":1});
    assert!(f
        .service
        .store
        .enqueue_job_notification("notif-job-job-changed", &sid, "job.bridge", &changed.to_string(), 2)
        .unwrap());
    script_reply(&f);
    // A restart resumes the pending notices.
    let restarted = f.restart();
    let (_, mut rounds) = worker_state(&restarted, &sid);
    wait_round(&mut rounds, 1).await;

    for id in ["notif-job-job-read", "notif-job-job-changed"] {
        assert!(f.service.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some(), "{id}");
    }
    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["notification"]["id"], "notif-job-job-changed");
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let sent = serde_json::to_string(&requests[0].messages).unwrap();
    assert!(sent.contains("CHANGED_FILES") && !sent.contains("READ_ALREADY"), "{sent}");
    f.shutdown().await;
}

/// A daemon stopped on request already reported its final state as the tool result: no completion notice. One that exits by itself still notifies.
#[harness_fixture_test::test]
async fn a_daemon_stopped_on_request_sends_no_completion_notice() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let gateway = Arc::clone(&f.service.sessions.lock().unwrap()[sid.as_str()].session_tool_runner.gateway);
    let notices =
        || {
            f.service
                .store
                .read_with(|c| {
                    Ok(c.query_row(
        "SELECT COUNT(*),COUNT(delivered_at) FROM job_notification WHERE session_id=?1 AND kind='daemon'", [&sid],
        |r| Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?)))?)
                })
                .unwrap()
        };
    gateway
        .lock()
        .unwrap()
        .daemon_start("keeper", "ping -n 60 127.0.0.1", harness_tools::DaemonStartOptions::default())
        .unwrap();
    let stopped = gateway.lock().unwrap().daemon_stop("keeper").unwrap();
    assert!(stopped.pid.is_none());
    assert_eq!(notices().0, 0, "the stop result already told the model");
    assert!(!f.events(&sid, "daemon.changed").is_empty(), "the UI still learns the daemon stopped");

    script_reply(&f);
    gateway.lock().unwrap().daemon_start("oneshot", "echo done", harness_tools::DaemonStartOptions::default()).unwrap();
    f.until("the report of a daemon that exits by itself", || notices() == (1, 1)).await;
    f.shutdown().await;
}
