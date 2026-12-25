//! What becomes of a turn when the safety filter of a provider refuses a request.

use super::{test_support::*, *};

/// Claude is set up on this machine too. That alone must not send the retry to a new window of Claude.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_api_session_drops_a_refused_step_and_goes_on_although_a_claude_bridge_is_there() {
    let f = Fixture::new();
    f.service.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let sid = f.create();
    let says = |text: &str| vec![ModelEvent::TextDelta { text: text.into() }];
    f.model.scripts.lock().unwrap().extend([says("PARTIAL-REFUSED"), says("done")]);
    *f.model.failure_after_script.lock().unwrap() = Some(ProviderError::Transport {
        message: "HTTP 400: the safeguards flagged this message (https://www.anthropic.com/legal/aup)".into(),
        retryable: false,
    });
    let turn = json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "do it"}]});
    f.service.turn_send(&f.admin, command("refused", turn)).await.unwrap();
    f.runs_finish(&sid, 1).await;

    let finished = &f.events(&sid, "run.finished")[0];
    assert_eq!(finished["status"], "succeeded", "{finished}");
    let warnings: Vec<_> = f.events(&sid, "provider.warning").iter().map(|event| event["code"].clone()).collect();
    assert_eq!(warnings, ["SAFETY_BLOCK_RETRY"]);
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let retry = format!("{:?}", requests[1].messages);
    assert!(retry.contains("do it") && retry.contains("that step was discarded"), "{retry}");
    assert!(!retry.contains("PARTIAL-REFUSED"), "{retry}");
    let answer = f.events(&sid, "message.finalized").pop().unwrap();
    assert_eq!((&answer["role"], &answer["text"]), (&json!("assistant"), &json!("done")));
}
