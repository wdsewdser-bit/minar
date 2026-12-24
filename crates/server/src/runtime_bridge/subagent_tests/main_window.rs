//! When the main conversation on an API model changes its window.

use super::*;

fn main_window_step(number: u64, tokens: u64, name: &str, input: Value) -> Vec<ModelEvent> {
    let mut events = tool_call_events(&format!("main-{number}"), name, input);
    events.insert(0, ModelEvent::ContextSnapshot { input_tokens: tokens });
    events
}

/// Runs a main API session against a 4k window and returns its requests and switch count.
async fn run_main_window(steps: Vec<Vec<ModelEvent>>) -> (Vec<PreparedRequest>, usize) {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-low");
    initialize_rollover_file(&f);
    for step in steps {
        provider.push_low(step);
    }
    provider.push_low(vec![ModelEvent::TextDelta { text: "main-done".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "main-window",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"MAIN_WINDOW_TASK"}]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "main-done");
    let switches = f.events(&sid, "context.activated").iter().filter(|e| e["reason"] == "skeletal_handoff").count();
    (provider.take_requests(), switches)
}

fn read_step(number: u64, tokens: u64) -> Vec<ModelEvent> {
    main_window_step(number, tokens, "read", json!({"path":"rollover.txt"}))
}

fn ledger_step(number: u64, tokens: u64) -> Vec<ModelEvent> {
    main_window_step(
        number,
        tokens,
        "ledger_append",
        json!({"task_id":"t","title":"Task","status":"in_progress",
        "text":"Did part one","next_step":"Do part two","standing":"MAIN_STANDING_RULE"}),
    )
}

fn request_text(request: &PreparedRequest) -> String {
    serde_json::to_string(&(&request.system_layers, &request.messages)).unwrap()
}

const NEED_LEDGER_TEXT: &str = "Ledger is stale. Call ledger_append";
const HANDOFF_TEXT: &str = "[Harness context handoff: continue the current task]";

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_api_window_asks_for_the_ledger_before_a_forced_switch() {
    let (requests, switches) = run_main_window(vec![read_step(1, 3_650), ledger_step(2, 3_650)]).await;
    assert_eq!((requests.len(), switches), (3, 1));
    let second = request_text(&requests[1]);
    assert!(second.contains(NEED_LEDGER_TEXT) && !second.contains(HANDOFF_TEXT), "{second}");
    assert_eq!(requests[0].system_layers, requests[1].system_layers);
    assert_eq!(requests[0].tools_schema, requests[1].tools_schema);
    let context =
        requests[0].tools_schema["tools"].as_array().unwrap().iter().find(|t| t["name"] == "context").unwrap();
    assert_eq!(context["parameters"]["properties"]["action"]["enum"], json!(["status", "new"]));
    let third = request_text(&requests[2]);
    for part in [
        HANDOFF_TEXT,
        "Task ledger (latest per task)",
        "Current disk anchors",
        "Recent completed actions",
        "Now carry out the next authorized unfinished step",
        "MAIN_WINDOW_TASK",
    ] {
        assert!(third.contains(part), "missing {part}: {third}");
    }
    assert_eq!(third.matches("MAIN_STANDING_RULE").count(), 1, "{third}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_api_window_delays_a_forced_switch_only_once() {
    let (requests, switches) = run_main_window(vec![read_step(1, 3_650), read_step(2, 3_650)]).await;
    assert_eq!((requests.len(), switches), (3, 1));
    assert!(request_text(&requests[2]).contains(HANDOFF_TEXT));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_api_window_switches_at_once_at_the_hard_limit() {
    let (requests, switches) = run_main_window(vec![read_step(1, 3_990)]).await;
    assert_eq!((requests.len(), switches), (2, 1));
    let second = request_text(&requests[1]);
    assert!(second.contains(HANDOFF_TEXT) && !second.contains(NEED_LEDGER_TEXT), "{second}");
}
