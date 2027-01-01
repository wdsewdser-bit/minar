//! Which model a child runs on.

use super::*;

fn tiered_bindings(low: &str, med: &str) -> Vec<TierBindingInfo> {
    [
        (Tier::Low, low, ThinkingLevel::Off),
        (Tier::Med, med, ThinkingLevel::Medium),
        (Tier::High, "model-high", ThinkingLevel::High),
        (Tier::XHigh, "model-high", ThinkingLevel::XHigh),
    ]
    .into_iter()
    .map(|(tier, model, th)| TierBindingInfo {
        tier,
        primary: TierBindingTarget {
            provider_id: ProviderId::new("tiered"),
            model_id: model.into(),
            default_thinking: th,
        },
        fallback: None,
    })
    .collect()
}

fn machine_model(f: &Fixture, tier: &str) -> String {
    let tier = tier.to_owned();
    f.service
        .store
        .read_with(move |c| {
            Ok(c.query_row(
                "SELECT primary_model_id FROM tier_binding WHERE scope='machine' AND owner_id='default' AND tier=?1",
                [tier],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

/// After the database was seeded, a changed med tier in config.json drives the anti-slump subagent, not the older
/// binding in the database (the built-in default). Tiers changed via tier.set stay while their config entry is the same.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_follows_user_config_med_over_stale_db_binding() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    // In the database: med is model-med (the built-in default), and the UI set low to model-ui-low.
    f.service
        .tier_set(&f.admin, command("ui-low", json!({"scope":"machine","tier":"low","primary":{"provider_id":"tiered","model_id":"model-ui-low","default_thinking":"off"}})))
        .await
        .unwrap();
    let builtin = tiered_bindings("model-low", "model-med");
    *f.service.default_bindings.lock().unwrap() = tiered_bindings("model-low", "model-user-med");
    assert_eq!(f.service.sync_config_tiers(&builtin).unwrap(), vec![Tier::Med]);
    assert_eq!(machine_model(&f, "med"), "model-user-med");
    assert_eq!(machine_model(&f, "low"), "model-ui-low", "UI-set tier with unchanged config must survive");

    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f._dir.path().join("data/workspaces/isolated"),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures {
            enable_anti_slump: true,
            anti_slump_mode: harness_types::features::AntiSlumpMode::Subagent,
            enable_rationale: false,
            ..Default::default()
        })),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        Arc::clone(&f.service.permissions),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    runner.on_turn_context("config med regression".into(), Tier::Low);
    provider.push_med(vec![ModelEvent::TextDelta { text: "DIAG_USER_MED".into() }]);
    let cancel = CancellationToken::new();
    runner
        .execute(CallId::new("cm-1"), "bash".into(), json!({"cmd": "node -e \"process.exit(4)\""}), cancel.clone())
        .await;
    runner.execute(CallId::new("cm-2"), "bash".into(), json!({"cmd": "node -e \"process.exit(5)\""}), cancel).await;
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["tier"], "med");
    assert_eq!(started[0]["model"], "model-user-med");

    // A later change of med in the UI survives a restart (another sync) while the config is the same.
    f.service
        .tier_set(&f.admin, command("ui-med", json!({"scope":"machine","tier":"med","primary":{"provider_id":"tiered","model_id":"model-high","default_thinking":"medium"}})))
        .await
        .unwrap();
    assert!(f.service.sync_config_tiers(&builtin).unwrap().is_empty());
    assert_eq!(machine_model(&f, "med"), "model-high");
}

#[harness_fixture_test::test]
async fn startup_can_name_the_tiers_whose_provider_is_gone() {
    let (f, _provider, _sid) = setup_tiered_fixture("auto_approve").await;
    assert!(f.service.tiers_without_provider().unwrap().is_empty());
    f.service
        .store
        .write_with(|tx, _| {
            Ok(tx.execute(
                "UPDATE tier_binding SET primary_provider_id='gone' WHERE scope='machine' AND tier='high'",
                [],
            )?)
        })
        .unwrap();
    assert_eq!(f.service.tiers_without_provider().unwrap(), [(Tier::High, "gone".to_owned())]);
}

/// Shipping a new default is not a config edit, so a tier set in the UI stays. Writing the old
/// default back into the config is one.
#[harness_fixture_test::test]
async fn a_new_shipped_default_is_not_a_config_edit() {
    let (f, _provider, _sid) = setup_tiered_fixture("auto_approve").await;
    let retired = tiered_bindings("model-low", "model-med");
    let current = tiered_bindings("model-high", "model-med");
    let shipped: Vec<_> = retired[..1].iter().chain(&current).cloned().collect();
    let sync = |config: &[TierBindingInfo]| {
        *f.service.default_bindings.lock().unwrap() = config.to_vec();
        f.service.sync_config_tiers(&shipped).unwrap()
    };
    f.service
        .tier_set(&f.admin, command("ui-low", json!({"scope":"machine","tier":"low","primary":{"provider_id":"tiered","model_id":"model-ui-low","default_thinking":"off"}})))
        .await
        .unwrap();
    for config in [&retired, &current] {
        assert!(sync(config).is_empty());
        assert_eq!(machine_model(&f, "low"), "model-ui-low");
    }
    assert_eq!(sync(&retired), vec![Tier::Low]);
    assert_eq!(machine_model(&f, "low"), "model-low");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_bare_model_routes_to_matching_provider_instead_of_tier() {
    let (f, parent, sid) = setup_tiered_fixture("auto_approve").await;
    let other = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "other".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["claude-opus-5-5".into()],
        has_key: true,
        provider: Some(other.clone()),
    });
    parent.push_low(tool_call_events(
        "delegate",
        "subagent",
        json!({
            "background":false, "context":"fresh", "task":"check route", "tier":"xhigh", "model":"claude-opus-5-5"
        }),
    ));
    parent.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "bare-route",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"delegate"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    assert!(parent.take_requests().iter().all(|r| r.session_id.as_str() == sid));
    let requests = other.take_requests();
    assert!(requests.iter().any(|r| r.provider_id.as_str() == "other" && r.model_id == "claude-opus-5-5"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_can_request_persistent_on_chatgpt_astra() {
    let (f, parent, sid) = setup_tiered_fixture("auto_approve").await;
    let model = harness_providers::chatgpt::persistent::MODEL;
    let child = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model.into()],
        has_key: true,
        provider: Some(child.clone()),
    });
    f.service.registry.chatgpt.set_test_account("owner");
    parent.push_low(tool_call_events(
        "delegate",
        "subagent",
        json!({"background":false,"context":"fresh","task":"check route",
               "model":format!("chatgpt/{model}"),"thinking":"persistent"}),
    ));
    parent.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    let turn = json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"delegate"}]});
    f.service.turn_send(&f.admin, command("persistent-child", turn)).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    let parent_requests = parent.take_requests();
    let tools = parent_requests[0].tools_schema["tools"].as_array().unwrap();
    let subagent = tools.iter().find(|tool| tool["name"] == "subagent").unwrap();
    assert!(subagent["parameters"]["properties"]["thinking"]["enum"]
        .as_array()
        .unwrap()
        .contains(&json!("persistent")));
    let requests = child.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].thinking, ThinkingLevel::Persistent);
    assert_eq!(requests[0].model_id, model);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_can_request_persistent_on_responses_astra_without_chatgpt_account() {
    let (f, parent, sid) = setup_tiered_fixture("auto_approve").await;
    let model = harness_providers::chatgpt::persistent::MODEL;
    let child = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "relay".into(),
        kind: "responses".into(),
        base_url: String::new(),
        models: vec![model.into()],
        has_key: true,
        provider: Some(child.clone()),
    });
    parent.push_low(tool_call_events(
        "delegate",
        "subagent",
        json!({"background":false,"context":"fresh","task":"check relay route",
               "model":format!("relay/{model}"),"thinking":"persistent"}),
    ));
    parent.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    let turn = json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"delegate"}]});
    f.service.turn_send(&f.admin, command("persistent-relay-child", turn)).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    let requests = child.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].provider_id.as_str(), "relay");
    assert_eq!(requests[0].thinking, ThinkingLevel::Persistent);
    assert_eq!(requests[0].model_id, model);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_unknown_model_or_provider_fails_before_dispatch() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let invalid = ["no-such-model", "missing/model-high", "tiered/no-such-model"];
    for model in invalid {
        provider.push_low(tool_call_events(
            model,
            "subagent",
            json!({
                "background":false, "context":"fresh", "task":"check route", "tier":"high", "model":model
            }),
        ));
    }
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "bad-route",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"delegate"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    assert!(f.events(&sid, "subagent.started").is_empty());
    let requests = provider.take_requests();
    assert!(requests.iter().all(|r| r.session_id.as_str() == sid));
    let received = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    for model in invalid {
        assert!(received.contains(&format!("Unknown or unavailable subagent model '{model}'")), "{received}");
    }
    assert!(received.contains("provider/model"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_fork_rejects_conflicting_route_options_before_starting_child() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(tool_call_events(
        "bad-fork",
        "subagent",
        json!({
            "background":false,"task":"conflicting fork","tier":"high","model":"tiered/model-high","thinking":"max"
        }),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_RECOVERED".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "fork-conflict",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"delegate"}]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_RECOVERED");
    assert!(f.events(&sid, "subagent.started").is_empty());
    let requests = provider.take_requests();
    assert!(requests.iter().all(|r| r.session_id.as_str() == sid));
    let received = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(received.contains("conflicting tier, model, thinking") && received.contains("context=fresh"), "{received}");
}

#[harness_fixture_test::test]
async fn a_tier_stands_for_the_model_of_the_project_and_else_of_the_machine() {
    let f = Fixture::new();
    let store = &f.service.store;
    let bind = |scope: &'static str, owner: &'static str, model: &'static str| {
        store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO tier_binding(scope,owner_id,tier,primary_provider_id,primary_model_id,default_thinking,updated_at_ms) VALUES (?1,?2,'high','p',?3,'low',1)",
                    [scope, owner, model],
                )?;
                Ok(())
            })
            .unwrap();
    };
    let model = |workspace: &str| {
        session_settings::tier_target(store, Tier::High, workspace).unwrap().map(|target| target.model_id)
    };
    store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM tier_binding", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(model("ws"), None);
    bind("machine", "default", "everywhere");
    bind("project", "ws", "here");
    assert_eq!((model("ws").as_deref(), model("other").as_deref()), (Some("here"), Some("everywhere")));
}
