//! Which model a turn asks: the tier of the session, of the turn, of the project or of the computer.

use serde_json::{json, Value};

use crate::support::{command, Chat, TestServer};

/// Name, model and thinking of each tier of the test server.
const TIERS: [(&str, &str, &str); 4] = [
    ("low", "model-low", "off"),
    ("med", "model-a", "medium"),
    ("high", "model-b", "high"),
    ("xhigh", "model-xhigh", "xhigh"),
];

/// Model and thinking of the only request of a turn.
async fn asked(server: &TestServer, chat: &mut Chat, options: Value) -> (String, String) {
    server.model.take_requests();
    // This answer reports a small window. A large one would keep its model and ask the other one for advice only.
    server.model.push_text(&["done"]);
    chat.send_with("short", options).await;
    chat.finish("once").await;
    let requests = server.model.take_requests();
    assert_eq!(requests.len(), 1);
    let thinking = serde_json::to_value(requests[0].thinking).unwrap();
    (requests[0].model_id.clone(), thinking.as_str().unwrap().to_owned())
}

fn choice(model: &str, thinking: &str) -> (String, String) {
    (model.to_owned(), thinking.to_owned())
}

/// Binds a tier to another model for the whole computer or for one project.
async fn bind(chat: &mut Chat, scope: Value, tier: &str, model: &str, thinking: &str) {
    let mut params = json!({
        "tier": tier,
        "primary": {"provider_id": "fake", "model_id": model, "default_thinking": thinking},
        "command": command(),
    });
    params.as_object_mut().unwrap().extend(scope.as_object().unwrap().clone());
    chat.call("tier.set", params).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_and_a_turn_choose_their_model_and_other_sessions_keep_theirs() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("chooses", "vanilla_classic").await;
    let mut other = server.chat("other", "vanilla_classic").await;
    for (tier, model, thinking) in TIERS {
        chat.update(json!({"baseline_tier": tier, "explicit_model": null, "thinking": null})).await;
        assert_eq!(asked(&server, &mut chat, json!({"skip_prefetch": true})).await, choice(model, thinking));
        chat.update(json!({"baseline_tier": tier, "explicit_model": "model-xhigh", "thinking": "low"})).await;
        assert_eq!(asked(&server, &mut chat, json!({"skip_prefetch": true})).await, choice("model-xhigh", "low"));
        let once = json!({"tier_override": tier, "skip_prefetch": true});
        assert_eq!(asked(&server, &mut other, once).await, choice(model, thinking));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_model_of_a_tier_counts_from_the_next_turn() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("machine", "vanilla_classic").await;
    assert_eq!(asked(&server, &mut chat, json!({})).await, choice("model-a", "medium"));
    bind(&mut chat, json!({"scope": "machine"}), "med", "model-b", "high").await;
    assert_eq!(asked(&server, &mut chat, json!({})).await, choice("model-b", "high"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_model_for_a_project_is_only_for_its_sessions() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("project-a", "vanilla_classic").await;
    let mut other = server.chat("project-b", "vanilla_classic").await;
    let project = json!({"scope": "project", "owner_id": "project-a"});
    bind(&mut chat, project, "high", "model-xhigh", "xhigh").await;
    let high = json!({"tier_override": "high"});
    assert_eq!(asked(&server, &mut chat, high.clone()).await.0, "model-xhigh");
    assert_eq!(asked(&server, &mut other, high).await.0, "model-b");
}
