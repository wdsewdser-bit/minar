//! Notices and turns after a restart of the service or the end of a session actor.

use super::*;

#[harness_fixture_test::test]
async fn bridge_completions_coalesce_and_recovery_emits_interrupted() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    seed_origin(&f, &sid, "origin");
    script_reply(&f);
    let ids: Vec<_> = ["cargo", "npm"]
        .into_iter()
        .map(|name| {
            let id = jobs.register_bridge_job(JobKind::Exec, name.into(), CancelToken::new(), "origin");
            assert!(jobs.promote(&id).unwrap());
            id
        })
        .collect();
    for id in &ids {
        let output = f.service.store.put_blob(b"complete build output", "text/plain").unwrap();
        jobs.finish_job_with_result(
            id,
            JobState::Succeeded,
            Some(0),
            vec![output],
            None,
            Some("complete build output".into()),
            0,
        );
    }
    wait_round(&mut rounds, 1).await;
    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["notification"]["jobs"].as_array().unwrap().len(), 2);
    for id in &ids {
        assert!(f
            .service
            .store
            .get_job_notification(&format!("notif-job-{id}"))
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some());
    }
    assert!(f.model.requests.lock().unwrap()[0].messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::Text {text} if text.contains("job(action: wait") && text.contains("complete build output")))));
    let interrupted = jobs.register_bridge_job(JobKind::RunCode, "lost process".into(), CancelToken::new(), "origin");
    assert!(jobs.promote(&interrupted).unwrap());
    script_reply(&f);
    let restarted = f.restart();
    let (_, mut restarted_rounds) = worker_state(&restarted, &sid);
    wait_round(&mut restarted_rounds, 1).await;
    recover_bridge_jobs(&f.service.store, &f.service.dispatcher).unwrap();
    let receipt = f.service.store.get_job_notification(&format!("notif-job-{interrupted}")).unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["status"], "interrupted");
    assert!(receipt.delivered_at.is_some());
    assert_eq!(f.events(&sid, "job.changed").iter().filter(|e| e["state"] == "interrupted").count(), 1);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn bridge_recovery_reconciles_notification_and_terminal_event_failpoints() {
    let f = Fixture::new();
    let sid = f.create();
    seed_origin(&f, &sid, "fault-origin");
    let store = &f.service.store;
    let jobs = JobRegistry::new(Some(store.clone()));
    jobs.attach_session(SessionId::new(&sid), None);
    let register = || {
        let id =
            jobs.register_bridge_job(JobKind::RunCode, "test crash window".into(), CancelToken::new(), "fault-origin");
        assert!(jobs.promote(&id).unwrap());
        id
    };
    // Promotion must fail closed without a durably owned origin; no worker is launched here.
    let unowned =
        jobs.register_bridge_job(JobKind::RunCode, "missing origin".into(), CancelToken::new(), "missing-run");
    assert!(!jobs.promote(&unowned).unwrap());
    jobs.finish_job(&unowned, JobState::Failed, None, vec![], None);
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("crash-side-effect.txt"), "written once").unwrap();
    let before_notification = register();
    store.write_with(|tx, _| {
        tx.execute_batch("CREATE TEMP TRIGGER fail_bridge_notice BEFORE INSERT ON job_notification
                WHEN NEW.kind='job.bridge' BEGIN SELECT RAISE(ABORT, 'failpoint: before terminal and notification commit'); END;")?;
        Ok(())
    }).unwrap();
    jobs.finish_job_with_result(
        &before_notification,
        JobState::Succeeded,
        None,
        vec![],
        None,
        Some("not committed".into()),
        0,
    );
    assert!(store.get_job_notification(&format!("notif-job-{before_notification}")).unwrap().is_none());
    store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_bridge_notice")?;
            Ok(())
        })
        .unwrap();

    let before_event = register();
    store
        .write_with(|tx, _| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER fail_bridge_event BEFORE INSERT ON event WHEN NEW.type='job.changed'
                AND json_extract(NEW.payload_json,'$.state')='succeeded'
                BEGIN SELECT RAISE(ABORT, 'failpoint: after terminal and notification commit'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    jobs.finish_job_with_result(
        &before_event,
        JobState::Succeeded,
        None,
        vec![],
        None,
        Some("committed once".into()),
        0,
    );
    let notice_id = format!("notif-job-{before_event}");
    let original = store.get_job_notification(&notice_id).unwrap().unwrap();
    store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_bridge_event")?;
            Ok(())
        })
        .unwrap();
    assert!(!f
        .events(&sid, "job.changed")
        .iter()
        .any(|ev| ev["job_id"] == before_event.as_str() && ev["state"] == "succeeded"));
    drop(jobs);
    let restarted = f.restart();
    recover_bridge_jobs(store, &restarted.dispatcher).unwrap();
    let receipt = store.get_job_notification(&format!("notif-job-{before_notification}")).unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["status"], "interrupted");
    let retained = store.get_job_notification(&notice_id).unwrap().unwrap();
    assert_eq!(original.payload, retained.payload);
    assert_eq!(std::fs::read_to_string(root.join("crash-side-effect.txt")).unwrap(), "written once");
    for (id, state) in [(before_notification, "interrupted"), (before_event, "succeeded")] {
        let events = f.events(&sid, "job.changed");
        assert_eq!(events.iter().filter(|ev| ev["job_id"] == id.as_str() && ev["state"] == state).count(), 1);
    }
    f.shutdown().await;
}

/// 让一个通知回合的收尾写库失败，会话的执行体随之退出；期间排了一条用户消息。
/// Fails the terminal commit of a notification turn, which ends the actor, with one user message queued.
async fn session_whose_actor_exited(f: &Fixture) -> (String, String) {
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);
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
    script_reply(f);
    let job = jobs.register_job(JobKind::Exec, "lost receipt", CancelToken::default());
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.model.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    f.service.turn_send(&f.admin, plain_message("queued-before-exit", &sid, "queued before the exit")).await.unwrap();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(30), async {
        while handle.snapshot().await.is_ok() || f.service.pending_submissions.lock().unwrap().contains_key(&sid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the failed commit must end the actor");
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_job_receipt")?;
            Ok(())
        })
        .unwrap();
    assert!(f.events(&sid, "run.finished").is_empty());
    let run = f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
    (sid, run)
}

fn plain_message(id: &str, sid: &str, text: &str) -> Value {
    w11_review_tests::command(
        id,
        json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":text}]}),
    )
}

/// 以前执行体退出后，这个会话的每次发送都报内部错误，只能重启服务。
/// Every send to a session whose actor had exited used to fail until the server restarted.
#[harness_fixture_test::test]
async fn sending_to_a_session_whose_actor_exited_rebuilds_it_and_loses_nothing() {
    let f = Fixture::new();
    let (sid, lost) = session_whose_actor_exited(&f).await;
    for _ in 0..4 {
        script_reply(&f);
    }
    f.service.turn_send(&f.admin, plain_message("after-exit", &sid, "sent after the exit")).await.unwrap();
    let texts = |request: &PreparedRequest| {
        request
            .messages
            .iter()
            .flat_map(|m| m.blocks.iter())
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let seen = f.model.requests.lock().unwrap().last().map(&texts).unwrap_or_default();
            let delivered = f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty();
            if delivered && seen.contains("queued before the exit") && seen.contains("sent after the exit") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the queued message, the new message and the lost notice must all be handled");
    let last = f.model.requests.lock().unwrap().last().map(&texts).unwrap();
    for text in ["queued before the exit", "sent after the exit"] {
        assert_eq!(last.matches(text).count(), 1, "{text} must reach the model once");
    }
    let ended: Vec<_> = f.events(&sid, "run.finished").into_iter().filter(|e| e["run_id"] == lost.as_str()).collect();
    assert_eq!(ended.len(), 1);
    assert_eq!((&ended[0]["status"], &ended[0]["reason"]), (&json!("cancelled"), &json!("会话意外中断，可重试")));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn stop_ends_the_run_left_open_by_an_exited_actor() {
    let f = Fixture::new();
    let (sid, lost) = session_whose_actor_exited(&f).await;
    f.service
        .turn_interrupt(&f.admin, w11_review_tests::command("stop-exited", json!({"session_id":sid,"run_id":lost})))
        .await
        .unwrap();
    let ended = f.events(&sid, "run.finished");
    assert_eq!((ended.len(), &ended[0]["run_id"], &ended[0]["status"]), (1, &json!(lost), &json!("cancelled")));
    // 热部署排空前也要先重建，否则已退出的执行体会让每次切换都失败。
    // A hot switch rebuilds it first; an actor that never answers would fail every switch.
    assert!(f.service.live_handle(&sid).is_none());
    f.service.rebuild_exited_sessions();
    assert!(f.service.live_handle(&sid).is_some());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn startup_resumes_pending_notification_without_a_second_card() {
    let f = Fixture::new();
    let sid = f.create();
    let id = "pending-before-restart";
    let payload = json!({"job_id":"daemon-1","job_kind":"daemon","status":"failed"});
    assert!(f.service.store.enqueue_job_notification(id, &sid, "daemon", &payload.to_string(), 1).unwrap());
    let row = f.service.store.get_job_notification(id).unwrap().unwrap();
    // Simulate a process dying after the input/card commits but before the actor finishes.
    assert!(accept_notification(&f.service.store, &f.service.dispatcher, &row).unwrap().is_some());
    assert!(row.delivered_at.is_none());
    script_reply(&f);
    let restarted = f.restart();
    let (_, mut rounds) = worker_state(&restarted, &sid);
    wait_round(&mut rounds, 1).await;

    assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    assert!(restarted.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some());
    f.shutdown().await;
}
