use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;

/// A card that was shown as running needs an end, or the history keeps a call that never stops.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_never_got_its_approval_ends_on_its_card() {
    let f = Fixture::new();
    let sid = f.create();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let write = json!({"path": "asked.txt", "content": "x"});
    let last_card =
        |call: &str| f.events(&sid, "tool.state").into_iter().rfind(|card| card["call_id"] == call).expect("no card");

    let stop = CancellationToken::new();
    let waiting = tokio::spawn(runner.execute(CallId::new("stopped"), "write".into(), write.clone(), stop.clone()));
    while f.events(&sid, "permission.requested").is_empty() {
        assert!(!waiting.is_finished(), "the call ended without asking");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop.cancel();
    let result = waiting.await.unwrap();
    assert!(result.is_error);
    let card = last_card("stopped");
    assert_eq!((&card["state"], &card["error"]), (&json!("cancelled"), &json!(result.output)));

    let refuse = "CREATE TEMP TRIGGER refuse_request BEFORE INSERT ON event WHEN NEW.type='permission.requested' BEGIN SELECT RAISE(ABORT,'disk full'); END";
    f.service.store.write_with(move |tx, _| Ok(tx.execute_batch(refuse)?)).unwrap();
    let result = runner.execute(CallId::new("unasked"), "write".into(), write, CancellationToken::new()).await;
    assert!(result.is_error);
    let card = last_card("unasked");
    assert_eq!((&card["state"], &card["error"]), (&json!("failed"), &json!(result.output)));
    assert!(!runner.workspace_root.join("asked.txt").exists());
}
