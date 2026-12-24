use super::w11_review_tests::{command, Fixture};
use super::*;

fn new_session(f: &Fixture, id: &str) -> String {
    f.service
        .session_create(
            &f.admin,
            command(
                id,
                json!({
                    "workspace_id": "isolated", "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "soft_gate": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_during_abandoned_drain_is_processed_once() {
    let f = Fixture::new();
    let sid = new_session(&f, "drain-s1");
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "done".into() }]);
    f.service.hot_drain.store(true, Ordering::Release);
    let svc = f.service.clone();
    let admin = f.admin.clone();
    let p = json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "hi"}]});
    let send = tokio::spawn({
        let (svc, admin, p) = (svc.clone(), admin.clone(), p.clone());
        async move { svc.turn_send(&admin, command("drain-send", p)).await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!send.is_finished(), "send must wait while draining");
    f.service.hot_drain.store(false, Ordering::Release);
    f.service.hot_drain_notify.notify_waiters();
    send.await.unwrap().unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "done");
    // Client retry with the same command id replays instead of running a second turn.
    svc.turn_send(&admin, command("drain-send", p)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_times_out_with_draining_error() {
    let f = Fixture::new();
    let sid = new_session(&f, "drain-s2");
    f.service.hot_drain_wait_ms.store(100, Ordering::Relaxed);
    f.service.hot_drain.store(true, Ordering::Release);
    let err = f
        .service
        .turn_send(
            &f.admin,
            command(
                "drain-timeout",
                json!({
                    "session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "hi"}]
                }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32006);
    assert!(f.events(&sid, "run.finished").is_empty());
}
