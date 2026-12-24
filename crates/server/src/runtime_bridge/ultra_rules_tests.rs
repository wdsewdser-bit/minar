//! Ultra changes nothing of a request but the rules at its end and the team tool.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_is_a_durable_api_system_suffix_without_routing_changes() {
    use harness_context::sandwich::{ultra_system_suffix, ULTRA_ORCHESTRATION_RULES};
    let expected_suffix = ultra_system_suffix();

    let f = Fixture::new();
    let sid = f.create();
    let get = |service: &RuntimeService| service.session_get(json!({"session_id":sid})).unwrap();
    assert_eq!(get(&f.service)["summary"]["ultra"], false);
    let submit = |service: Arc<RuntimeService>, n| {
        let f = &f;
        let sid = &sid;
        async move {
            f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: format!("reply {n}") }]);
            service
                .turn_send(
                    &f.admin,
                    command(
                        &format!("ultra-turn-{n}"),
                        json!({
                            "session_id": sid, "skip_prefetch": true, "content": [{"type":"text", "text":"task"}]
                        }),
                    ),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(30), async {
                while f.events(sid, "run.finished").len() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            f.model.requests.lock().unwrap().last().unwrap().clone()
        }
    };
    let update = |service: Arc<RuntimeService>, id: &str, patch: Value| {
        let params = command(id, json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":patch}));
        let admin = &f.admin;
        async move { service.session_update(admin, params).await }
    };

    let off = submit(f.service.clone(), 1).await;
    assert!(!off
        .system_layers
        .iter()
        .any(|layer| layer.contains(ULTRA_ORCHESTRATION_RULES) || layer.contains("Ultra 模式 · 审查视角库")));
    assert!(update(f.service.clone(), "ultra-invalid", json!({"ultra":"true"})).await.is_err());
    update(f.service.clone(), "ultra-on", json!({"ultra":true})).await.unwrap();
    assert_eq!(f.events(&sid, "session.changed").last().unwrap()["patch"], json!({"ultra":true}));
    let on = submit(f.service.clone(), 2).await;
    // The prompt's tool list names the added team tool; nothing else in the prefix may change.
    let without_team = |layers: &[String]| {
        let mut layers = layers.to_vec();
        assert!(layers[0].contains(", team]"));
        layers[0] = layers[0].replacen(", team]", "]", 1);
        layers
    };
    assert_eq!(without_team(&on.system_layers[..off.system_layers.len()]), off.system_layers);
    assert_eq!(&on.system_layers[off.system_layers.len()..], &[expected_suffix.as_str()]);
    assert!(on.system_layers.last().unwrap().contains("Ultra 模式 · 审查视角库"));
    assert_eq!(
        (&on.provider_id, &on.model_id, on.thinking, on.tier),
        (&off.provider_id, &off.model_id, off.thinking, off.tier)
    );
    // Native Ultra can start a board immediately if the main tier is bound to an API.
    // Its catalog changes only by the team tool and the two fresh-dispatch fields.
    let mut stripped = on.tools_schema.clone();
    let tools = stripped["tools"].as_array_mut().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "team"));
    tools.retain(|t| t["name"] != "team");
    let subagent = tools.iter_mut().find(|t| t["name"] == "subagent").unwrap();
    let fields = subagent["parameters"]["properties"].as_object_mut().unwrap();
    for name in ["kind", "team_card"] {
        assert!(fields.remove(name).is_some());
    }
    assert_eq!(stripped, off.tools_schema);
    let again = submit(f.service.clone(), 3).await;
    assert_eq!(again.system_layers, on.system_layers);
    assert_eq!(again.tools_schema, on.tools_schema);

    // A regular settings write must not discard Ultra when it replaces the model selector JSON.
    update(f.service.clone(), "ultra-rename", json!({"title":"Ultra regression"})).await.unwrap();
    update(f.service.clone(), "ultra-thinking", json!({"thinking":"high"})).await.unwrap();
    f.service.shutdown().await;
    let restarted = f.restart();
    assert_eq!(get(&restarted)["summary"]["ultra"], true);
    let directory = restarted.session_list(json!({})).unwrap();
    assert_eq!(directory["items"][0]["session_id"], sid);
    assert_eq!(directory["items"][0]["ultra"], true);
    let after_restart = submit(restarted.clone(), 4).await;
    assert_eq!(after_restart.system_layers.last().map(String::as_str), Some(expected_suffix.as_str()));
    update(restarted.clone(), "ultra-off", json!({"ultra":false})).await.unwrap();
    let disabled = submit(restarted.clone(), 5).await;
    assert_eq!(
        disabled.system_layers,
        without_team(&after_restart.system_layers[..after_restart.system_layers.len() - 1])
    );
    assert_eq!(disabled.tools_schema, off.tools_schema);
    assert_eq!(get(&restarted)["summary"]["ultra"], false);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_rules_follow_the_switch_on_a_resumed_prefix_on_every_channel() {
    let suffix = harness_context::sandwich::ultra_system_suffix();
    let rules = suffix.as_str();
    let f = Fixture::new();
    let sid = f.create();
    let request = |layers: Vec<String>| PreparedRequest {
        session_id: SessionId::new(&sid),
        run_id: RunId::new("r"),
        step_id: StepId::new("s"),
        provider_id: ProviderId::new("claude"),
        model_id: "m".into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: QuotaBucketId::new("q"),
        system_layers: layers,
        messages: Vec::new(),
        tools_schema: json!([]),
        max_output_tokens: 16,
    };
    let set = |on: &str| {
        let (sid, on) = (sid.clone(), on.to_owned());
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json(?1)) WHERE id=?2",
                    (on, sid),
                )?;
                Ok(())
            })
            .unwrap();
    };
    set("true");
    // A handoff prefix saved while Ultra was on already carries the rules.
    let saved = format!("base\n\n{rules}");
    let mut on = request(vec![saved.clone()]);
    provider_backend::append_ultra_rules(&mut on, Some(&f.service.store));
    assert_eq!(on.system_layers, ["base".to_owned(), rules.to_owned()]);
    assert_eq!(on.system_layers.join("\n\n"), saved);
    set("false");
    let mut off = request(vec![saved]);
    provider_backend::append_ultra_rules(&mut off, Some(&f.service.store));
    assert_eq!(off.system_layers, ["base".to_owned()]);
}
