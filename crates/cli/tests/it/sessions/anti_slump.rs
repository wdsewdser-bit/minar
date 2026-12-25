//! After two failures in a row a better model helps: it takes the next turn over, or it gives advice.

use harness_types::{tiers::Tier, PreparedRequest};
use serde_json::{json, Value};

use super::{ends_with_note, request_of, tool_outputs};
use crate::support::{Chat, TestServer};

/// What tells the model to try something else.
const WARNING: &str = "ANTI-SLUMP";

/// A session on the low tier.
async fn low_chat(server: &TestServer, name: &str, features: Value) -> Chat {
    let mut chat = super::chat_with(server, name, features).await;
    chat.update(json!({"baseline_tier": "low"})).await;
    chat
}

/// The calls of the turn, one for each step, and its last request on the model of the session. The answer reports a
/// short conversation: in a long one the better model would only give advice, to keep the cache of the other.
async fn after(server: &TestServer, chat: &mut Chat, calls: &[(&str, Value)]) -> PreparedRequest {
    for (tool, input) in calls {
        server.model.push_call(tool, input.clone());
    }
    server.model.push_text(&["recovered"]);
    let request = request_of(server, chat, "try it").await;
    assert_eq!(request.model_id, "model-low");
    request
}

fn failing() -> (&'static str, Value) {
    ("bash", json!({"cmd": "node -e \"process.exit(7)\""}))
}

/// One script with a command for each of these exit codes.
fn script(exit_codes: &[i32]) -> (&'static str, Value) {
    let run = |code: &i32| format!("await h.bash('node -e \"process.exit({code})\"');");
    let (last, before) = exit_codes.split_last().unwrap();
    let before: String = before.iter().map(run).collect();
    ("run_code", json!({"code": format!("{before}return {}", run(last))}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_failures_in_a_row_give_the_next_turn_to_a_better_model() {
    let server = TestServer::start(None).await;
    let cases = [
        ("classic", "classic_tools", vec![failing(), failing()]),
        ("two scripts", "compact_2", vec![script(&[7]), script(&[7])]),
        ("one script", "compact_2", vec![script(&[7, 7])]),
    ];
    for (name, surface, calls) in cases {
        for on in [false, true] {
            let features = json!({"tool_surface_mode": surface, "enable_anti_slump": on, "anti_slump_mode": "borrow"});
            let mut chat = low_chat(&server, &format!("{name}-{on}").replace(' ', "-"), features).await;
            let warned = tool_outputs(&after(&server, &mut chat, &calls).await).contains(WARNING);
            assert_eq!(warned, on, "{name}");
            let next = request_of(&server, &mut chat, "next turn").await;
            assert_eq!(next.model_id, if on { "model-a" } else { "model-low" }, "{name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_success_between_two_failures_starts_the_count_again() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let features = json!({"tool_surface_mode": "compact_2", "enable_anti_slump": on, "anti_slump_mode": "borrow"});
        let mut chat = low_chat(&server, &format!("between-{on}"), features).await;
        let request = after(&server, &mut chat, &[script(&[7]), script(&[0, 7])]).await;
        assert!(!tool_outputs(&request).contains(WARNING));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_gives_advice_and_the_session_keeps_its_model() {
    let server = TestServer::start(None).await;
    let advice = "subagent advice: check exit code";
    let mut chat = low_chat(&server, "advice", json!({"enable_anti_slump": true, "anti_slump_mode": "subagent"})).await;
    for (tool, input) in [failing(), failing()] {
        server.model.push_call(tool, input);
    }
    server.model.push_text(&[advice]);
    server.model.push_text(&["main-after-slump"]);
    chat.turn("try it").await;
    let requests = server.model.take_requests();
    let of_subagent = |request: &&PreparedRequest| request.run_id.as_str().contains("subagent");
    let asked = requests.iter().find(of_subagent).expect("a subagent");
    assert_eq!((asked.tier, asked.model_id.as_str()), (Tier::Med, "model-a"));
    let last = requests.iter().rfind(|request| !of_subagent(request)).unwrap();
    assert_eq!(last.model_id, "model-low");
    let outputs = tool_outputs(last);
    assert!(!outputs.contains("ANTI-SLUMP SUBAGENT") && !outputs.contains(advice), "{outputs}");
    assert!(ends_with_note(last, advice), "the advice is not at the end: {:?}", last.messages.last());
    assert_eq!(request_of(&server, &mut chat, "next turn").await.model_id, "model-low");
}
