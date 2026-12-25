//! Switches of the thinking level that lose the prompt cache.

use std::sync::Arc;

use harness_runtime::{
    ActorCompactRequest, ContextAssemblyConfig, ModelChannelKey, RoutingMode, SessionActorConfig, SessionActorHandle,
    TierRouter, TurnRequest, CACHE_INVALIDATION_WARNING_CODE, CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH,
};
use harness_types::events::PersistentEvent;
use harness_types::live::EphemeralNotification;
use harness_types::rpc::CompactMode;
use harness_types::{
    HarnessFeatures, ModelPoolItem, ModelSelector, OverrideDuration, ProviderId, RequestCapabilities, SessionId,
    ThinkingLevel, Tier,
};

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, shared_opus_router};
use crate::support::scripted::spawn_actor;
use crate::support::stored_config;

pub(crate) fn lossless_backend_with_opus_baseline() -> (Arc<FakeBackend>, SessionActorConfig) {
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = true;
    let backend = Arc::new(FakeBackend::new(caps));

    let mut router_cfg = agy_claude_router(Tier::High);
    let claude = ProviderId("claude".to_string());
    let bedrock = ProviderId("bedrock".to_string());
    router_cfg.enabled_pool.push(ModelPoolItem {
        provider_id: claude.clone(),
        model_id: "haiku".to_string(),
        alias: "claude/haiku".to_string(),
        default_thinking: ThinkingLevel::Off,
        supports_vision: false,
        context_window: 200_000,
        max_output_tokens: 8_192,
    });
    router_cfg.enabled_pool.push(ModelPoolItem {
        provider_id: bedrock,
        model_id: "opus".to_string(),
        alias: "bedrock/opus".to_string(),
        default_thinking: ThinkingLevel::High,
        supports_vision: true,
        context_window: 200_000,
        max_output_tokens: 16_384,
    });

    let cfg = stored_config(SessionId("sess-cache-guard".to_string()), HarnessFeatures::ultra_saver(), router_cfg)
        .with_estimated_window_tokens(12_000);
    (backend, cfg)
}

#[tokio::test]
async fn cache_guard_downgrades_on_60_percent_drop_warns_and_routes_next_switch_to_path_b() {
    let (backend, cfg) = lossless_backend_with_opus_baseline();
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm baseline", 10_000),
        FakeStepScript::text_with_cache_read("after thinking switch (60% drop)", 4_000),
        FakeStepScript::text_with_cache_read("next turn path B", 4_000),
    ]);

    let actor = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    // Turn 1 sets the baseline: 10_000 tokens read from the cache.
    let t1 = actor.submit_turn(TurnRequest::new("turn 1")).await.expect("t1");
    assert!(t1.cache_downgrades.is_empty());
    assert!(t1.warnings.is_empty());

    // Turn 2 only changes the thinking, in place. The cache read drops by 60 %: the capability is withdrawn, with a warning.
    let switch_sel = ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    let t2 = actor.submit_turn(TurnRequest::new("turn 2").with_override(switch_sel.clone())).await.expect("t2");
    assert_eq!(t2.override_outcomes.len(), 1);
    assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert_eq!(t2.cache_downgrades.len(), 1);
    assert_eq!(t2.cache_downgrades[0].key, ModelChannelKey::new(ProviderId("claude".into()), "opus"));
    assert_eq!(t2.cache_downgrades[0].drop_percent, 60);
    assert_eq!(t2.warnings.len(), 1);
    assert!(matches!(
        &t2.warnings[0],
        EphemeralNotification::ServerWarning { code, .. }
            if code == CACHE_INVALIDATION_WARNING_CODE
    ));

    // Turn 3 changes it again on the same channel: now beside the main line.
    let t3 = actor.submit_turn(TurnRequest::new("turn 3").with_override(switch_sel)).await.expect("t3");
    assert_eq!(t3.override_outcomes.len(), 1);
    assert_eq!(t3.override_outcomes[0].routing_mode, RoutingMode::ShadowConsultAndInject);
    assert!(t3.cache_downgrades.is_empty());

    actor.shutdown().await.expect("shutdown");
}

/// A native turn's usage sums its requests; only the first request after a switch tells whether the prefix survived.
#[tokio::test]
async fn cache_guard_compares_single_requests_of_a_native_turn() {
    let native_turn = |reads: &[u64]| {
        let mut script = FakeStepScript::text_with_cache_read("native turn", reads.iter().sum());
        let requests = reads.iter().map(|read| {
            Ok(harness_types::ModelEvent::RequestCacheUsage { cache_read_tokens: *read, cache_write_tokens: 500 })
        });
        script.events.splice(0..0, requests);
        script
    };
    for (after_switch, downgrades) in [(vec![50_000], 0), (vec![5_000, 52_000], 1)] {
        let (backend, cfg) = lossless_backend_with_opus_baseline();
        backend.push_scripts([native_turn(&[40_000, 45_000, 50_000]), native_turn(&after_switch)]);
        let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).expect("spawn");
        actor.submit_turn(TurnRequest::new("t1")).await.expect("t1");
        let t2 = actor
            .submit_turn(TurnRequest::new("t2").with_override(ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::XHigh),
                duration: OverrideDuration::Turn,
            }))
            .await
            .expect("t2");
        assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);
        assert_eq!(t2.cache_downgrades.len(), downgrades, "{after_switch:?}");
        if let Some(alert) = t2.cache_downgrades.first() {
            assert_eq!((alert.expected_cache_read, alert.actual_cache_read), (50_000, 5_000));
        }
        actor.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn cache_guard_does_not_downgrade_on_40_percent_drop() {
    let (backend, cfg) = lossless_backend_with_opus_baseline();
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm baseline", 10_000),
        FakeStepScript::text_with_cache_read("40% drop is within threshold", 6_000),
        FakeStepScript::text_with_cache_read("next switch still path A", 6_000),
    ]);

    let actor = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    let _ = actor.submit_turn(TurnRequest::new("t1")).await.expect("t1");
    let switch_sel = ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    let t2 = actor.submit_turn(TurnRequest::new("t2").with_override(switch_sel.clone())).await.expect("t2");
    assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert!(t2.cache_downgrades.is_empty());
    assert!(t2.warnings.is_empty());

    // The next switch is still done in place.
    let t3 = actor.submit_turn(TurnRequest::new("t3").with_override(switch_sel)).await.expect("t3");
    assert_eq!(t3.override_outcomes[0].routing_mode, RoutingMode::InPlace);

    actor.shutdown().await.expect("shutdown");
}

#[test]
fn cache_guard_isolates_opus_downgrade_from_haiku_and_other_backend_same_model() {
    let (_, cfg) = lossless_backend_with_opus_baseline();
    let mut router = TierRouter::new(cfg.router_config).expect("router");
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = true;

    let claude = ProviderId("claude".into());
    let bedrock = ProviderId("bedrock".into());

    // A drop of 60 % withdraws the capability of claude/opus only.
    assert!(router.cache_guard_mut().observe_usage(&claude, "opus", 10_000).is_none());
    let ov1 = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::XHigh),
                duration: OverrideDuration::Turn,
            },
            &caps,
            12_000,
        )
        .expect("ov1");
    assert_eq!(ov1.routing_mode, RoutingMode::InPlace);
    let alert = router.cache_guard_mut().observe_usage(&claude, "opus", 4_000);
    assert!(alert.is_some());
    let _ = router.on_turn_finished();

    assert!(!router.cache_guard().effective_lossless_thinking_switch(&claude, "opus", true));
    assert!(router.cache_guard().effective_lossless_thinking_switch(&claude, "haiku", true));
    assert!(router.cache_guard().effective_lossless_thinking_switch(&bedrock, "opus", true));

    // From now on claude/opus switches beside the main line.
    let opus_again = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: Some("claude/opus".into()),
                thinking: Some(ThinkingLevel::Medium),
                duration: OverrideDuration::Turn,
            },
            &caps,
            12_000,
        )
        .expect("opus again");
    assert_eq!(opus_again.routing_mode, RoutingMode::ShadowConsultAndInject);
    let _ = router.on_turn_finished();

    // Another model of the provider still switches in place,
    let _ = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: Some("claude/haiku".into()),
                thinking: Some(ThinkingLevel::Off),
                duration: OverrideDuration::Pinned,
            },
            &caps,
            12_000,
        )
        .expect("pin haiku");
    let haiku_switch = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::Low),
                duration: OverrideDuration::Turn,
            },
            &caps,
            12_000,
        )
        .expect("haiku switch");
    assert_eq!(haiku_switch.routing_mode, RoutingMode::InPlace);
    let _ = router.on_turn_finished();

    // and so does the model of the same name at another provider.
    let _ = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: Some("bedrock/opus".into()),
                thinking: Some(ThinkingLevel::High),
                duration: OverrideDuration::Pinned,
            },
            &caps,
            12_000,
        )
        .expect("pin bedrock opus");
    let bedrock_switch = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::XHigh),
                duration: OverrideDuration::Turn,
            },
            &caps,
            12_000,
        )
        .expect("bedrock switch");
    assert_eq!(bedrock_switch.routing_mode, RoutingMode::InPlace);
}

#[tokio::test]
async fn cache_guard_no_switch_drop_does_not_downgrade() {
    let (backend, cfg) = lossless_backend_with_opus_baseline();
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("ttl expired without switch", 1_000),
        FakeStepScript::text_with_cache_read("cross-model borrow", 500),
        FakeStepScript::text_with_cache_read("still lossless", 10_000),
    ]);

    let actor = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    let _ = actor.submit_turn(TurnRequest::new("t1")).await.expect("t1");
    // Turn 2 switches nothing: even a drop of 90 % withdraws nothing.
    let t2 = actor.submit_turn(TurnRequest::new("t2")).await.expect("t2");
    assert!(t2.cache_downgrades.is_empty());
    assert!(t2.warnings.is_empty());

    // Turn 3 borrows another model: nothing is withdrawn either.
    let cross_sel = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".into()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };
    let t3 = actor.submit_turn(TurnRequest::new("t3").with_override(cross_sel)).await.expect("t3");
    assert_eq!(t3.override_outcomes[0].routing_mode, RoutingMode::ShadowConsultAndInject);
    assert!(t3.cache_downgrades.is_empty());

    // Turn 4: the thinking of claude/opus still changes in place.
    let t4 = actor
        .submit_turn(TurnRequest::new("t4").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("t4");
    assert_eq!(t4.override_outcomes[0].routing_mode, RoutingMode::InPlace);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cache_guard_cold_start_zero_does_not_false_positive() {
    let (backend, cfg) = lossless_backend_with_opus_baseline();
    let tools = Arc::new(FakeToolRunner::new());

    // Nothing was cached before the switch, so nothing can drop.
    backend.push_scripts([
        FakeStepScript::text_with_cache_read("cold switch", 0),
        FakeStepScript::text_with_cache_read("second switch still path A", 0),
    ]);

    let actor = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    let switch_sel = ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    let t1 = actor.submit_turn(TurnRequest::new("t1").with_override(switch_sel.clone())).await.expect("t1");
    assert_eq!(t1.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert!(t1.cache_downgrades.is_empty());
    assert!(t1.warnings.is_empty());

    let t2 = actor.submit_turn(TurnRequest::new("t2").with_override(switch_sel)).await.expect("t2");
    assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cache_guard_backend_declared_false_is_not_monitored() {
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = false;
    let backend = Arc::new(FakeBackend::new(caps));
    let tools = Arc::new(FakeToolRunner::new());

    // A small window switches in place even though its cache does not survive that; no check follows.
    let cfg = stored_config(
        SessionId("sess-declared-false".into()),
        HarnessFeatures::ultra_saver(),
        agy_claude_router(Tier::High),
    )
    .with_estimated_window_tokens(1_000);

    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("dropped", 1_000),
    ]);

    let actor = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");
    let _ = actor.submit_turn(TurnRequest::new("t1")).await.expect("t1");
    let t2 = actor
        .submit_turn(TurnRequest::new("t2").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("t2");
    assert!(t2.cache_downgrades.is_empty());
    assert!(t2.warnings.is_empty());

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cache_guard_emits_both_persistent_event_and_ephemeral_warning() {
    let (backend, cfg) = lossless_backend_with_opus_baseline();
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("60% drop", 4_000),
    ]);

    let actor = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");
    let _ = actor.submit_turn(TurnRequest::new("t1")).await.expect("t1");
    let t2 = actor
        .submit_turn(TurnRequest::new("t2").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("t2");

    // Both the stored event and the warning on the wire.
    assert!(t2.events.iter().any(|ev| matches!(
        ev,
        PersistentEvent::BackendCapabilityDowngraded {
            provider_id,
            model_id,
            capability,
            expected_cache_read: 10_000,
            actual_cache_read: 4_000,
            capability_table_version,
        } if provider_id.0 == "claude"
            && model_id == "opus"
            && capability == CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH
            && capability_table_version == "v1"
    )));
    assert!(t2.warnings.iter().any(|w| matches!(
        w,
        EphemeralNotification::ServerWarning { code, .. }
            if code == CACHE_INVALIDATION_WARNING_CODE
    )));

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cache_guard_multi_frame_usage_pinned_cross_turn_and_shadow_compaction_protection() {
    let caps = RequestCapabilities { lossless_thinking_switch: true, ..Default::default() };
    let backend = Arc::new(FakeBackend::new(caps));
    backend.push_scripts([
        FakeStepScript::from_events(vec![
            Ok(harness_types::ModelEvent::Usage {
                usage: harness_types::TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 50,
                    cache_read_tokens: 10_000,
                    cache_write_tokens: 0,
                    reasoning_tokens: None,
                    ..Default::default()
                },
            }),
            Ok(harness_types::ModelEvent::Usage {
                usage: harness_types::TokenUsage {
                    input_tokens: 0,
                    output_tokens: 50,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: None,
                    ..Default::default()
                },
            }),
            Ok(harness_types::ModelEvent::TextDelta { text: "warmed".into() }),
            Ok(harness_types::ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
        ]),
        FakeStepScript::from_events(vec![
            Ok(harness_types::ModelEvent::Usage {
                usage: harness_types::TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 50,
                    cache_read_tokens: 9_000,
                    cache_write_tokens: 0,
                    reasoning_tokens: None,
                    ..Default::default()
                },
            }),
            Ok(harness_types::ModelEvent::Usage {
                usage: harness_types::TokenUsage {
                    input_tokens: 0,
                    output_tokens: 50,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: None,
                    ..Default::default()
                },
            }),
            Ok(harness_types::ModelEvent::TextDelta { text: "still cached".into() }),
            Ok(harness_types::ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
        ]),
        FakeStepScript::text_with_cache_read("pinned dropped", 2_000),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), tools);

    let o1 = handle.submit_turn(TurnRequest::new("t1")).await.expect("o1");
    assert!(o1.cache_downgrades.is_empty());

    let o2 = handle
        .submit_turn(TurnRequest::new("t2").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::Medium),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("o2");
    assert!(o2.cache_downgrades.is_empty());

    // A pinned switch between turns: the drop shows in the next turn.
    handle
        .set_effort(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::High),
            duration: OverrideDuration::Pinned,
        })
        .await
        .expect("set pinned");
    let o3 = handle.submit_turn(TurnRequest::new("t3")).await.expect("o3");
    assert_eq!(o3.cache_downgrades.len(), 1);

    // Neither a compaction nor a shadow consult may be taken for a lost cache.
    let backend2 =
        Arc::new(FakeBackend::new(RequestCapabilities { lossless_thinking_switch: true, ..Default::default() }));
    backend2.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("post-compact", 500),
        FakeStepScript::text_with_cache_read("re-warmed", 10_000),
        FakeStepScript::text_with_cache_read("shadow low", 100),
    ]);
    let tools2 = Arc::new(FakeToolRunner::new());
    let cfg = stored_config(
        SessionId("sess-shadow-compact".into()),
        HarnessFeatures::default(),
        agy_claude_router(Tier::Low),
    )
    .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false))
    .with_estimated_window_tokens(50_000);
    let handle2 = SessionActorHandle::spawn(cfg, backend2, tools2).expect("spawn2");

    assert!(handle2.submit_turn(TurnRequest::new("warm")).await.expect("warm").cache_downgrades.is_empty());
    handle2
        .set_effort(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::Medium),
            duration: OverrideDuration::Pinned,
        })
        .await
        .expect("pinned switch");
    let compacted = handle2
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .expect("compact");
    assert_eq!(compacted.epoch_no, 2);
    assert!(handle2
        .submit_turn(TurnRequest::new("after compact"))
        .await
        .expect("after compact")
        .cache_downgrades
        .is_empty());

    assert!(handle2.submit_turn(TurnRequest::new("rewarm")).await.expect("rewarm").cache_downgrades.is_empty());
    let shadow_turn = handle2
        .submit_turn(TurnRequest::new("shadow").with_override(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: Some(ThinkingLevel::High),
            duration: OverrideDuration::Once,
        }))
        .await
        .expect("shadow");
    assert_eq!(shadow_turn.override_outcomes[0].routing_mode, RoutingMode::ShadowConsultAndInject);
    assert!(shadow_turn.cache_downgrades.is_empty());
}

#[test]
fn tier_router_arms_reverse_thinking_switch_check_on_revert_and_compares_against_previous() {
    let mut router = TierRouter::new(shared_opus_router("w08-rev", Tier::High)).unwrap();
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = true;

    // Establish warm cache baseline on baseline target (claude/opus, High thinking).
    let claude = ProviderId::new("claude");
    assert!(router.cache_guard_mut().observe_usage(&claude, "opus", 20_000).is_none());

    // Temporary Turn override on the same model changing thinking High -> XHigh.
    let sel = ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    let out = router.apply_override(sel, &caps, 50_000).unwrap();
    assert_eq!(out.routing_mode, RoutingMode::InPlace);
    assert!(router.cache_guard().pending_check().is_some());

    // Forward step succeeds with warm cache (consumes forward check).
    assert!(router.cache_guard_mut().observe_usage(&claude, "opus", 20_000).is_none());
    assert!(router.cache_guard().pending_check().is_none());

    // The turn ends and goes back from XHigh to High.
    let rev = router.on_turn_finished();
    assert!(rev.reverted);
    assert!(
        router.cache_guard().pending_check().is_some(),
        "the way back to the baseline is a thinking switch of its own and needs a check"
    );

    // If cache drops >50% on the return leg back at baseline thinking, downgrade triggers!
    let alert = router.cache_guard_mut().observe_usage(&claude, "opus", 2_000);
    assert!(alert.is_some(), "reverse thinking-switch cache drop must trigger dynamic capability downgrade");
}
