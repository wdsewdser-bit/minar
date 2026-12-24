//! Child results: batching, superseded failures and results held for the user.

use super::*;

#[harness_fixture_test::test]
async fn long_turn_coalesces_fresh_subagent_results_and_skips_superseded_failure() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    let release = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(release.clone());
    script_reply(&f);
    script_reply(&f);
    let busy = handle.submit_turn_channel(TurnRequest::new("long turn")).await.unwrap();
    insert_subagent_job(&f, &sid, "old", "child-a", 1);
    enqueue_subagent_result(&f, &sid, "old", "child-a", "STALE_403", false, 2);
    jobs.wake_notifications();
    // A continuation may be running even though it has not emitted a result.
    insert_subagent_job(&f, &sid, "new", "child-a", 3);
    for (id, child, result) in [("fresh-b", "child-b", "FRESH_B"), ("fresh-c", "child-c", "FRESH_C")] {
        insert_subagent_job(&f, &sid, id, child, 3);
        enqueue_subagent_result(&f, &sid, id, child, result, false, 4);
        jobs.wake_notifications();
    }
    assert!(f.events(&sid, "input.enqueued").is_empty());
    release.notify_one();
    assert_eq!(busy.await.unwrap().unwrap().status, RunStatus::Succeeded);
    wait_round(&mut rounds, 1).await;
    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["notification"]["jobs"].as_array().unwrap().len(), 2);
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let blocks = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(blocks.contains("FRESH_B") && blocks.contains("FRESH_C"));
    assert!(!blocks.contains("STALE_403"));
    drop(requests);
    let old = f.service.store.get_job_notification("notif-subagent-old").unwrap().unwrap();
    assert!(old.delivered_at.is_some());
    assert_eq!(serde_json::from_str::<Value>(&old.payload).unwrap()["superseded"], true);
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn deferred_retry_after_quota_failure_skips_superseded_cards_without_replay() {
    let f = Fixture::new();
    let sid = f.create();
    for (id, child, text) in [("old", "child-a", "STALE_QUOTA"), ("valid", "child-b", "CURRENT_QUOTA")] {
        insert_subagent_job(&f, &sid, id, child, 1);
        enqueue_subagent_result(&f, &sid, id, child, text, false, 2);
        let row = f.service.store.get_job_notification(&format!("notif-subagent-{id}")).unwrap().unwrap();
        assert!(accept_notification(&f.service.store, &f.service.dispatcher, &row).unwrap().is_some());
    }
    // The quota recovery path parks the previously attempted cards without a receipt.
    let parked_sid = sid.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true')) WHERE session_id=?1",[&parked_sid])?;
        Ok(())
    }).unwrap();
    insert_subagent_job(&f, &sid, "new", "child-a", 3);
    submit_deferred_results_turn(&f, &sid, "post-quota").await;
    let notes = latest_deferred_notes(&f);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("CURRENT_QUOTA"));
    submit_deferred_results_turn(&f, &sid, "after-receipt").await;
    assert!(latest_deferred_notes(&f).is_empty());
    assert_eq!(f.events(&sid, "input.enqueued").iter().filter(|e| e["role"] == "system_notification").count(), 2);
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn explicitly_deferred_subagent_result_waits_for_a_real_user_turn() {
    let f = Fixture::new();
    let sid = f.create();
    enqueue_subagent_result(&f, &sid, "parked", "child", "PARKED_RESULT_42", true, 1);
    let id = "notif-subagent-parked";
    let parked = f.service.store.get_job_notification(id).unwrap().unwrap();
    assert!(accept_notification(&f.service.store, &f.service.dispatcher, &parked).unwrap().is_none());
    f.service.ensure_session(&sid).unwrap();
    let (jobs, mut rounds) = worker_state(&f.service, &sid);
    jobs.wake_notifications();
    wait_round(&mut rounds, 1).await;
    assert!(f.model.requests.lock().unwrap().is_empty());
    assert!(f.service.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_none());

    submit_deferred_results_turn(&f, &sid, "new real input").await;
    let notes = latest_deferred_notes(&f);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("PARKED_RESULT_42"));
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "parked result must not start an auto-wake");
    assert!(f.service.store.get_job_notification(id).unwrap().unwrap().delivered_at.is_some());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn subagent_completions_keep_waking_without_user_input_after_twenty_turns() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();
    let (jobs, _) = worker_state(&f.service, &sid);

    for n in 1..=21 {
        let child = format!("child-{n}");
        let id = format!("notif-subagent-{child}");
        let result = format!("result for {child}");
        script_reply(&f);
        enqueue_subagent_result(&f, &sid, &child, &child, &result, false, n);
        jobs.wake_notifications();
        // Settle each result before enqueueing the next so all 21 wakes are separate.
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.service.store.get_job_notification(&id).unwrap().unwrap().delivered_at.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("completion {n} did not wake the session"));
    }
    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 21);
    assert!(inputs.iter().all(|input| input["role"] == "system_notification"));
    assert_eq!(inputs[20]["notification"]["output"], "result for child-21");
    assert_eq!(f.model.requests.lock().unwrap().len(), 21);
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn deferred_results_are_bounded_and_the_paused_backlog_stays_parked() {
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let pause_key = format!("job_wake_paused:{sid}");
    store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true')", [&pause_key])?;
            Ok(())
        })
        .unwrap();
    let huge = "结果长".repeat(2500);
    for (id, kind, data) in [
        ("big-child", "job.subagent", huge.as_str()),
        ("big-command", "job.bridge", huge.as_str()),
        ("leftover", "daemon", "LEFTOVER_RESULT"),
    ] {
        let payload = json!({"job_id":id,"status":"succeeded","output":data,"output_refs":["ref"]});
        store.enqueue_job_notification(id, &sid, kind, &payload.to_string(), 1).unwrap();
    }
    submit_deferred_results_turn(&f, &sid, "recover-pause").await;
    assert!(!store.read_with(|db| harness_store::job_notifications::job_wakes_paused(db, &sid)).unwrap());
    let first = latest_deferred_notes(&f);
    assert_eq!(first.len(), 2);
    assert!(first.iter().map(|s| s.len()).sum::<usize>() <= 8 * 1024);
    assert!(first[0].contains("结果已截断") && first[0].contains("子代理 big-child 的会话记录"));
    assert!(first[1].contains("结果已截断") && first[1].contains("job(action: wait, job_id: big-command)"));
    let row = |id| store.get_job_notification(id).unwrap().unwrap();
    for id in ["big-child", "big-command"] {
        let receipt = row(id);
        assert!(receipt.delivered_at.is_some());
        assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["output"], huge);
    }
    let leftover = row("leftover");
    assert!(leftover.delivered_at.is_none());
    assert_eq!(serde_json::from_str::<Value>(&leftover.payload).unwrap()["deferred_until_user"], true);
    submit_deferred_results_turn(&f, &sid, "drain-leftover").await;
    let second = latest_deferred_notes(&f);
    assert_eq!(second.len(), 1);
    assert!(second[0].contains("LEFTOVER_RESULT"));
    assert!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert_eq!(f.model.requests.lock().unwrap().len(), 2);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn context_rewind_reopens_discarded_deferred_deliveries_only_for_surviving_origins() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let store = &f.service.store;
    let enqueue = |id: &str, kind: &str, origin: Value| {
        let mut payload = origin;
        payload["job_id"] = json!(id);
        payload["deferred_until_user"] = json!(true);
        store.enqueue_job_notification(id, &sid, kind, &payload.to_string(), 1).unwrap();
    };
    seed_origin(&f, &sid, "surviving-origin");
    enqueue("already-kept", "job.bridge", json!({"origin_run_id":"surviving-origin"}));
    submit_deferred_results_turn(&f, &sid, "keep-delivery").await;
    let kept_checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    let kept_seq: u64 = f.seq(&sid).parse().unwrap();
    seed_origin(&f, &sid, "rewound-origin");
    enqueue("bridge-valid", "job.bridge", json!({"origin_run_id":"surviving-origin"}));
    enqueue("bridge-invalid", "job.bridge", json!({"origin_run_id":"rewound-origin"}));
    enqueue("child-valid", "job.subagent", json!({"dispatch_seq":1}));
    enqueue("child-invalid", "job.subagent", json!({"dispatch_seq":kept_seq+1}));
    submit_deferred_results_turn(&f, &sid, "discard-delivery").await;
    let row = |id| store.get_job_notification(id).unwrap().unwrap();
    for id in ["already-kept", "bridge-valid", "bridge-invalid", "child-valid", "child-invalid"] {
        let receipt = row(id);
        assert!(receipt.delivered_at.is_some());
        assert!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["deferred_delivery_message_id"].is_string());
    }
    f.service.session_context_mutate(&f.admin,"session.revert",w11_review_tests::command("rewind-deferred",json!({
        "session_id":sid,"target_checkpoint_id":kept_checkpoint,"expected_seq":f.seq(&sid),"mode":"context_only"
    }))).await.unwrap();
    assert!(row("already-kept").delivered_at.is_some());
    for id in ["bridge-valid", "child-valid"] {
        let receipt = row(id);
        assert!(receipt.delivered_at.is_none(), "{id}");
        let payload = serde_json::from_str::<Value>(&receipt.payload).unwrap();
        assert!(payload["deferred_delivery_message_id"].is_null());
        assert_eq!(payload["deferred_until_user"], true);
    }
    for id in ["bridge-invalid", "child-invalid"] {
        let receipt = row(id);
        assert!(receipt.delivered_at.is_some(), "{id}");
        assert_eq!(serde_json::from_str::<Value>(&receipt.payload).unwrap()["withdrawn"], true);
    }
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            w11_review_tests::command(
                "undo-deferred-rewind",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only","undo":true
                }),
            ),
        )
        .await
        .unwrap();
    for id in ["bridge-valid", "child-valid"] {
        assert!(row(id).delivered_at.is_some(), "{id}");
    }
    f.service.session_context_mutate(&f.admin,"session.revert",w11_review_tests::command("rewind-deferred-again",json!({
        "session_id":sid,"target_checkpoint_id":kept_checkpoint,"expected_seq":f.seq(&sid),"mode":"context_only"
    }))).await.unwrap();
    submit_deferred_results_turn(&f, &sid, "redeliver-survivors").await;
    let notes = latest_deferred_notes(&f);
    assert_eq!(notes.len(), 2);
    assert!(notes[0].contains("bridge-valid"));
    assert!(notes[1].contains("child-valid"));
    assert!(store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    f.shutdown().await;
}
