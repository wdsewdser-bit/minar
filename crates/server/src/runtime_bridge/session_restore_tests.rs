//! Sessions that come back after a restart.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_restore_has_one_actor_and_unique_run_ids() {
    let f = Fixture::new();
    let sid = f.create();
    commit_event(
        &f.service.dispatcher,
        &sid,
        "run.started",
        Some(&format!("{sid}-run-8")),
        json!({}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    let restored = f.restart();
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut jobs = Vec::new();
    for _ in 0..8 {
        let service = restored.clone();
        let sid = sid.clone();
        let barrier = barrier.clone();
        jobs.push(tokio::task::spawn_blocking(move || {
            barrier.wait();
            service.ensure_session(&sid).unwrap()
        }));
    }
    let mut turns = Vec::new();
    for job in jobs {
        let handle = job.await.unwrap();
        turns.push(tokio::spawn(async move {
            handle.submit_turn(TurnRequest::new("hello")).await.unwrap().run_id.to_string()
        }));
    }
    let mut ids = BTreeSet::new();
    for turn in turns {
        assert!(ids.insert(turn.await.unwrap()));
    }
    assert_eq!(ids.len(), 8);
    for n in 9..17 {
        assert!(ids.contains(&format!("{sid}-run-{n}")));
    }
    assert_eq!(restored.sessions.lock().unwrap().len(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_cannot_resume_does_not_keep_the_others_parked() {
    let f = Fixture::new();
    for id in ["resume-a", "resume-b"] {
        let sid = f
            .service
            .session_create(
                &f.admin,
                command(
                    id,
                    json!({
                        "workspace_id": id, "policy_id": "auto_approve",
                        "features_override": {"tool_surface_mode":"classic_tools","enable_prefetch":false,
                            "enable_rationale":false,"enable_turn_quota":false}
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        f.service.ensure_session(&sid).unwrap();
    }
    // Release walks this order, so break the first actor and park the one behind it.
    let sessions = f.service.hot_sessions();
    let ((broken_sid, broken, _), (parked_sid, parked, _)) = (&sessions[0], &sessions[1]);
    let stream = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(stream.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("look"),
        name: "glob".into(),
        input: json!({"pattern":"*.none"}),
    }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "resume-send",
                json!({
                    "session_id": parked_sid, "content": [{"type":"text","text":"look around"}], "skip_prefetch": true
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.model.started_requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        parked.hot_arm_native(71).await.unwrap();
        stream.notify_one();
        while !parked.hot_native_parked(71).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    broken.shutdown().await.unwrap();

    let error = f.service.hot_resume_native(71, None, Some("[Deployment 71] Switched to next.")).await.unwrap_err();
    assert!(error.contains(broken_sid.as_str()), "the failing session is named: {error}");
    f.finalized(parked_sid).await;
}
