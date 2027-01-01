use super::*;
use crate::runtime_bridge::test_support::{command, Fixture};
use futures_util::StreamExt;
use harness_providers::{AgyBridge, AgyBridgeConfig, AgyCommandRunner, AgyTurnOptions, SpawnedAgyTurn};
use harness_types::tiers::UltraDefaultTiers;
use harness_types::{BackendEvent, ProviderError};

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn switches_for_a_project_are_refused_because_nothing_reads_them() {
    let f = Fixture::new();
    let set = f
        .service
        .features_set(
            &f.admin,
            command(
                "project-switch",
                json!({
                    "scope": "project", "id": "isolated", "patch": {"enable_browser": false}
                }),
            ),
        )
        .await;
    assert_eq!(set.unwrap_err().code, Error::invalid().code);
    let get = f.service.features_get(json!({"scope": "project", "id": "isolated"}));
    assert_eq!(get.unwrap_err().code, Error::invalid().code);
    assert!(f.service.features_get(json!({})).is_ok(), "no scope still means this machine");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_patch_with_a_wrong_value_changes_nothing_and_tells_nobody() {
    let f = Fixture::new();
    let sid = f.create();
    let before = f.seq(&sid);
    let wrong = [
        json!({"archived": "yes"}),
        json!({"title": 7}),
        json!({"title": null}),
        json!({"policy_id": "yolo"}),
        json!({"policy_id": true}),
        json!({"baseline_tier": 3}),
        json!({"thinking": ["high"]}),
        json!({"explicit_model": ""}),
        json!({"ultra": "on"}),
        json!({"title": "New name", "archived": 1}),
    ];
    for (n, patch) in wrong.into_iter().enumerate() {
        let request = json!({"session_id": sid, "expected_seq": before, "patch": patch});
        let answer = f.service.session_update(&f.admin, command(&format!("wrong-{n}"), request)).await;
        assert_eq!(answer.expect_err(&patch.to_string()).code, Error::invalid().code, "{patch}");
    }
    let unknown = json!({"session_id": sid, "expected_seq": before, "patch": {"title": "New name", "titel": "x"}});
    let answer = f.service.session_update(&f.admin, command("unknown-field", unknown)).await.unwrap_err();
    assert_eq!((answer.code, answer.message), (-32019, "PATCH_FIELD_UNSUPPORTED"));
    let policy = command("wrong-policy", json!({"workspace_id": "isolated", "policy_id": "yolo"}));
    assert_eq!(f.service.session_create(&f.admin, policy).unwrap_err().code, Error::invalid().code);

    assert_eq!(f.seq(&sid), before, "a refused patch is not an event");
    let summary = f.service.session_get(json!({"session_id": sid})).unwrap()["summary"].clone();
    assert_eq!((&summary["state"], &summary["policy_id"]), (&json!("idle"), &json!("default")));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_on_auto_approve_needs_a_managing_device() {
    let f = Fixture::new();
    let sid = f.create();
    let mut phone = f.admin.clone();
    phone.scopes.retain(|scope| *scope != harness_types::DeviceScope::Manage);
    let set = |id: &str, policy: &str| {
        command(
            id,
            json!({
                "session_id": sid, "expected_seq": f.seq(&sid), "patch": {"policy_id": policy}
            }),
        )
    };

    let denied = f.service.session_update(&phone, set("raise-phone", "auto_approve")).await.unwrap_err();
    assert_eq!(denied.code, -32002);
    let denied = f
        .service
        .session_create(
            &phone,
            command(
                "create-phone",
                json!({
                    "workspace_id": "isolated", "policy_id": "auto_approve"
                }),
            ),
        )
        .unwrap_err();
    assert_eq!(denied.code, -32002);

    f.service.session_update(&f.admin, set("raise-admin", "auto_approve")).await.unwrap();
    // Asking for more confirmation is never an escalation.
    f.service.session_update(&phone, set("lower-phone", "default")).await.unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_the_model_keeps_settings_the_selector_does_not_own() {
    let f = Fixture::new();
    let sid = f.create();
    let target = sid.clone();
    f.service.store.write_with(move |tx, _| {
        tx.execute(
            "UPDATE session SET settings_json=json_set(settings_json,'$.origin','automation','$.automation_id','nightly',
                 '$.completion_markers',json('[\"[done]\"]'),'$.forked_from','ses_parent') WHERE id=?1",
            [&target],
        )?;
        Ok(())
    }).unwrap();
    for (id, patch) in [
        ("pick", json!({"explicit_model":"test/two","thinking":"high"})),
        ("clear", json!({"explicit_model":null,"thinking":null})),
    ] {
        f.service
            .session_update(
                &f.admin,
                command(
                    id,
                    json!({
                        "session_id": sid, "expected_seq": f.seq(&sid), "patch": patch
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let settings: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT settings_json FROM session WHERE id=?1", [&sid], |r| r.get(0))?))
        .unwrap();
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["origin"], "automation");
    assert_eq!(settings["automation_id"], "nightly");
    assert_eq!(settings["completion_markers"], json!(["[done]"]));
    assert_eq!(settings["forked_from"], "ses_parent");
    // The selector's own keys are replaced, not merged with the earlier choice.
    assert!(settings["explicit_model"].is_null() && settings["thinking"].is_null(), "{settings}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_role_defaults_are_five_independent_machine_settings() {
    let f = Fixture::new();
    let read = |service: &RuntimeService| service.features_get(json!({"scope":"machine"})).unwrap();
    let mut expected = json!({
        "main":"high", "lead":"med", "one_shot":"low", "resident":"med", "review":"high"
    });
    let before = read(&f.service);
    assert_eq!(before["ultra_default_tiers"], expected);
    for (role, tier) in
        [("main", "med"), ("lead", "xhigh"), ("one_shot", "high"), ("resident", "low"), ("review", "med")]
    {
        expected[role] = json!(tier);
        f.service
            .features_set(
                &f.admin,
                command(
                    role,
                    json!({
                        "scope":"machine", "ultra_default_tiers":expected
                    }),
                ),
            )
            .await
            .unwrap();
        let updated = read(&f.service);
        assert_eq!(updated["ultra_default_tiers"], expected);
        assert_eq!(updated["features"], before["features"]);
    }
    let mut bad = expected.clone();
    bad["review"] = json!("max");
    assert!(f
        .service
        .features_set(
            &f.admin,
            command(
                "bad-tier",
                json!({
                    "scope":"machine", "ultra_default_tiers":bad
                })
            )
        )
        .await
        .is_err());
    f.service
        .features_set(
            &f.admin,
            command(
                "preset",
                json!({
                    "scope":"machine","preset":"balanced"
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(read(&f.restart())["ultra_default_tiers"], expected);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_main_uses_role_only_at_creation_without_explicit_tier() {
    let f = Fixture::new();
    let create = |id: &str, mut params: Value| {
        params["workspace_id"] = json!("isolated");
        f.service.session_create(&f.admin, command(id, params)).unwrap()["session_id"].as_str().unwrap().to_owned()
    };
    let tier = |sid: &str| auto_selection::load(&f.service.store, sid).unwrap().baseline_tier;
    create("ordinary-selection", json!({"baseline_tier":"low"}));
    let root = create("ultra-root", json!({"ultra":true,"inherit_auto_selection":true}));
    assert_eq!(tier(&root), Tier::High);
    // Automatically starting Ultra shouldn't become the user's last manual selection.
    assert_eq!(tier(&create("ordinary-next", json!({}))), Tier::Low);

    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "working".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "run",
                json!({
                    "session_id":root,"skip_prefetch":true,"content":[{"type":"text","text":"synthetic task"}]
                }),
            ),
        )
        .await
        .unwrap();
    let run = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(id) = f.model.started_requests.lock().unwrap().first().cloned() {
                break id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut changed = UltraDefaultTiers::default();
    changed.main = Tier::XHigh;
    f.service
        .features_set(
            &f.admin,
            command(
                "change-main",
                json!({
                    "scope":"machine","ultra_default_tiers":changed
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.service.ensure_session(&root).unwrap().snapshot().await.unwrap().baseline.tier, Tier::High);
    assert_eq!(tier(&root), Tier::High);
    assert_eq!(tier(&create("future-root", json!({"ultra":true}))), Tier::XHigh);
    assert_eq!(
        tier(&create(
            "explicit-root",
            json!({
                "ultra":true,"inherit_auto_selection":true,"baseline_tier":"med"
            })
        )),
        Tier::Med
    );
    f.service.turn_interrupt(&f.admin, command("finish", json!({"session_id":root,"run_id":run}))).await.unwrap();
}

struct PrintOnly;

impl AgyCommandRunner for PrintOnly {
    fn version(&self, _: &Path) -> std::result::Result<String, ProviderError> {
        Ok("agy test".to_owned())
    }

    fn usage(&self, _: &Path) -> std::result::Result<String, ProviderError> {
        unreachable!("no usage request in this test")
    }

    fn mcp_add(&self, _: &Path, _: &str) -> std::result::Result<(), ProviderError> {
        unreachable!("registration disabled")
    }

    fn spawn_turn(
        &self,
        _: &Path,
        _: &[String],
        _: &Path,
        _: &str,
        _: &[(String, String)],
    ) -> std::result::Result<SpawnedAgyTurn, ProviderError> {
        Err(ProviderError::Transport { message: "print path fixture".to_owned(), retryable: false })
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_committed_session_feature_updates_retire_agy_but_rejected_cas_does_not() {
    let f = Fixture::new();
    let sid = f.create();
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, brain_dir: None, ..Default::default() },
        Arc::new(PrintOnly),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());

    for disable_with_patch in [false, true] {
        let set = |id: &str, enabled: bool| {
            command(
                id,
                json!({
                    "scope": "session", "id": sid, "patch": {"agy_resident": enabled}
                }),
            )
        };
        let update = |id: &str, seq: String| {
            command(
                id,
                json!({
                    "session_id": sid, "expected_seq": seq,
                    "patch": {"features_patch": {"agy_resident": false}}
                }),
            )
        };
        // Pass a stale resident=true option deliberately. A committed off
        // setting must still bypass the resident attempt in the provider.
        let attempted_resident = |run: String| async {
            let mut stream = bridge
                .run_turn_with_options(
                    &sid,
                    run,
                    "gemini-4-hydrogen-low",
                    "",
                    vec![],
                    "hi",
                    AgyTurnOptions { resident: true, ..Default::default() },
                    CancellationToken::new(),
                )
                .await
                .unwrap();
            let mut attempted = false;
            while let Some(event) = stream.next().await {
                attempted |=
                    matches!(event, Ok(BackendEvent::Warning { message }) if message.contains("AGY_RESIDENT_FALLBACK"));
            }
            attempted
        };

        f.service.features_set(&f.admin, set(&format!("enable-{disable_with_patch}"), true)).await.unwrap();
        assert!(f
            .service
            .session_update(&f.admin, update(&format!("stale-{disable_with_patch}"), "0".to_owned()))
            .await
            .is_err());
        assert!(attempted_resident(format!("after-rejected-{disable_with_patch}")).await);
        if disable_with_patch {
            f.service.session_update(&f.admin, update("disable-with-patch", f.seq(&sid))).await.unwrap();
        } else {
            f.service.features_set(&f.admin, set("disable-with-set", false)).await.unwrap();
        }
        assert!(!attempted_resident(format!("after-commit-{disable_with_patch}")).await);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_model_override_leaves_no_trace_of_the_command() {
    let f = Fixture::new();
    let bad = json!({ "scope": "machine", "model_overrides": { "invalid_no_slash": { "context_window": 1000 } } });
    assert!(f.service.features_set(&f.admin, command("bad-override", bad)).await.is_err());
    let kept: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM command_dedupe WHERE command_id = 'bad-override'", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(kept, 0, "a repeat of the command is checked again");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn persistent_tier_is_explicit_native_or_responses_and_selectable() {
    let f = Fixture::new();
    let model = harness_providers::chatgpt::persistent::MODEL;
    f.service.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model.into()],
        has_key: true,
        provider: None,
    });
    f.service.registry.chatgpt.set_test_account("tier-owner");
    let primary = json!({"provider_id":"chatgpt","model_id":model,"default_thinking":"persistent"});
    let binding =
        |p: &Value, fallback: Value| json!({"scope":"machine","tier":"xhigh","primary":p,"fallback":fallback});
    let refused =
        f.service.tier_set(&f.admin, command("unverified", binding(&primary, Value::Null))).await.unwrap_err();
    assert_eq!(refused.message, "PERSISTENT_NATIVE_CAPABILITY_REQUIRED");
    f.service.registry.chatgpt.set_test_persistent_policy();
    let fake = json!({"provider_id":"relay","model_id":model,"default_thinking":"persistent"});
    assert_eq!(
        f.service.tier_set(&f.admin, command("relay", binding(&fake, Value::Null))).await.unwrap_err().message,
        "PERSISTENT_NATIVE_CAPABILITY_REQUIRED"
    );
    assert_eq!(
        f.service
            .tier_set(&f.admin, command("fallback", binding(&primary, primary.clone())))
            .await
            .unwrap_err()
            .message,
        "PERSISTENT_FALLBACK_UNSUPPORTED"
    );
    f.service.tier_set(&f.admin, command("verified", binding(&primary, Value::Null))).await.unwrap();
    f.service.registry.register(ProviderEntry {
        id: "relay".into(),
        kind: "responses".into(),
        base_url: "https://relay.example.invalid/v1".into(),
        models: vec![model.into(), "gpt-6.2-astra".into()],
        has_key: true,
        provider: None,
    });
    let items = f.service.provider_list();
    let p = items["items"].as_array().unwrap().iter().find(|p| p["provider_id"] == "relay").unwrap();
    assert_eq!(p["thinking_capabilities"][model]["responses_persistent"], true);
    assert_eq!(p["resolved_model_capabilities"][model]["responses_persistent"], true);
    assert!(p["thinking_capabilities"]["gpt-6.2-astra"].get("responses_persistent").is_none());
    f.service.tier_set(&f.admin, command("relay-verified", binding(&fake, Value::Null))).await.unwrap();
    let listed = f.service.tier_list().unwrap();
    let row = listed["tiers"].as_array().unwrap().iter().find(|row| row["tier"] == "xhigh").unwrap();
    assert_eq!(row["primary"]["default_thinking"], "persistent");
    assert_eq!(row["primary"]["provider_id"], "relay");
    let router = TierRouter::new(f.service.load_tier_config("_test", Tier::XHigh, None).unwrap()).unwrap();
    assert_eq!(router.baseline().thinking, ThinkingLevel::Persistent);
}
