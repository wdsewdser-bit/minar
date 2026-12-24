//! The prefetch outcome of a turn counts what that turn read, and nothing else.

use super::*;
use crate::runtime_bridge::w11_review_tests::{command, Fixture};

/// Pauses the next model step after its first event.
fn hold_next_step(f: &Fixture) -> Arc<tokio::sync::Notify> {
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&gate));
    gate
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let waited = tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    waited.await.unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn send(f: &Fixture, sid: &str, text: &str, skip_prefetch: bool) {
    let input = json!({
        "session_id": sid, "content": [{"type":"text","text":text}], "skip_prefetch": skip_prefetch
    });
    f.service.turn_send(&f.admin, command(text, input)).await.unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_queued_during_a_turn_does_not_erase_what_the_turn_read() {
    let f = Fixture::new();
    let created = f.service.session_create(
        &f.admin,
        command(
            "create",
            json!({
                "workspace_id": "isolated",
                "features_override": {"tool_surface_mode":"classic_tools","enable_prefetch":true,
                    "enable_rationale":false,"enable_turn_quota":false}
            }),
        ),
    );
    let sid = created.unwrap()["session_id"].as_str().unwrap().to_owned();
    let source = f.service.resolve_workspace_path("isolated").unwrap().join("src");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("worker.rs"), (1..=60).map(|i| format!("// line {i}\n")).collect::<String>()).unwrap();
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("reread"),
            name: "read".into(),
            input: json!({"path":"src/worker.rs","start":41,"end":43}),
        }],
        vec![ModelEvent::TextDelta { text: "first answer".into() }],
        vec![ModelEvent::TextDelta { text: "second answer".into() }],
    ]);
    let steps = || f.model.started_requests.lock().unwrap().len();

    let read_step = hold_next_step(&f);
    send(&f, &sid, "explain src/worker.rs:40-44", false).await;
    until("the first step", || steps() == 1).await;
    let answer_step = hold_next_step(&f);
    read_step.notify_one();
    until("the step after the read", || steps() == 2).await;

    send(&f, &sid, "and then", true).await;
    let handle = f.service.ensure_session(&sid).unwrap();
    while handle.snapshot().await.unwrap().pending_turns == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    answer_step.notify_one();
    until("both turns", || f.events(&sid, "run.finished").len() == 2).await;

    let outcomes = f.events(&sid, "prefetch.outcome");
    assert_eq!(outcomes.len(), 1, "only the first turn had injected slices: {outcomes:?}");
    let reads = &outcomes[0]["files"][0]["reads"];
    assert_eq!((&reads[0]["start_line"], &reads[0]["end_line"]), (&json!(41), &json!(43)), "{outcomes:?}");
}
