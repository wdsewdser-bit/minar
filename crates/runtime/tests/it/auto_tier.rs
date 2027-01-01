//! The tier a session chooses by itself.

use std::sync::Arc;

use harness_runtime::{SlumpSignal, TierRouter, ToolExecResult, TurnRequest, CACHE_INVALIDATION_WARNING_CODE};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::live::EphemeralNotification;
use harness_types::{CallId, HarnessFeatures, ModelSelector, OverrideDuration, ProviderId, ThinkingLevel, Tier};
use serde_json::json;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::agy_claude_router;
use crate::support::scripted::spawn_actor;

#[tokio::test]
async fn auto_tier_runs_only_at_boundary_persists_and_respects_user_override() {
    use harness_types::auto_tier::TierAdvice;
    let backend = Arc::new(FakeBackend::default());
    backend.push_scripts((0..6).map(|_| FakeStepScript::text("done")));
    let mut features = HarnessFeatures::default();
    features.enable_anti_slump = false;
    let handle = spawn_actor(Tier::Low, features, backend.clone(), Arc::new(FakeToolRunner::new()));
    let request = |tier: Option<Tier>| {
        let mut r = TurnRequest::new("task");
        r.tier_advice = Some(TierAdvice {
            input_id: "accepted-input".into(),
            mode: harness_types::auto_tier::AutoTierMode::Tier,
            suggested: tier,
            suggested_thinking: None,
            baseline_tier: Tier::Low,
            baseline_thinking: ThinkingLevel::Off,
            score: Some(0.5),
            reason: "rubric".into(),
            downgrade_confirmations: 2,
            shadow: false,
            direction: None,
            confidence: None,
        });
        r
    };
    let first = handle.submit_turn(request(Some(Tier::Med))).await.unwrap();
    assert_eq!(first.status, RunStatus::Succeeded);
    assert_eq!(handle.snapshot().await.unwrap().active.tier, Tier::Med);
    handle.submit_turn(request(Some(Tier::Low))).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().active.tier, Tier::Med);
    handle.submit_turn(request(Some(Tier::Low))).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().active.tier, Tier::Low);
    handle.submit_turn(request(None)).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().active.tier, Tier::Low);
    let explicit = request(Some(Tier::High)).with_override(ModelSelector {
        tier: Some(Tier::Med),
        explicit_model: None,
        thinking: None,
        duration: OverrideDuration::Turn,
    });
    handle.submit_turn(explicit).await.unwrap();
    assert_eq!(handle.snapshot().await.unwrap().active.tier, Tier::Low);
    handle.submit_turn(request(None)).await.unwrap();
    let requests = backend.recorded_requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(
        requests.iter().map(|r| r.model_id.as_str()).collect::<Vec<_>>(),
        vec!["4h", "4h", "gemini-flash", "gemini-flash", "4h", "gemini-flash"]
    );
    handle.shutdown().await.unwrap();
}

#[test]
fn auto_subscription_thinking_cache_zero_uses_existing_durable_warning() {
    let mut router = TierRouter::new(agy_claude_router(Tier::High)).unwrap();
    let provider = ProviderId::new("claude");
    router.cache_guard_mut().observe_usage(&provider, "opus", 10000);
    router
        .apply_auto_selection(
            ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::Low),
                duration: OverrideDuration::Pinned,
            },
            100,
            false,
        )
        .unwrap();
    assert!(router.cache_guard().pending_check().is_some());
    let warning = router.cache_guard_mut().observe_usage(&provider, "opus", 0).expect("lossless claim must be checked");
    assert!(matches!(
        warning.persistent_event,
        PersistentEvent::BackendCapabilityDowngraded { actual_cache_read: 0, .. }
    ));
    assert!(
        matches!(warning.notification,EphemeralNotification::ServerWarning{ref code,..} if code==CACHE_INVALIDATION_WARNING_CODE)
    );
}

#[tokio::test]
async fn auto_relative_effort_is_blocked_for_three_turns_after_slump() {
    use harness_types::auto_tier::{AutoTierMode, TierAdvice};
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    for _ in 0..2 {
        let mut r = ToolExecResult::ok_readonly("failed");
        r.is_error = true;
        r.slump_signal = Some(SlumpSignal::StaleRevision);
        tools.push_result(r);
    }
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("e1"), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId::new("e2"), "h.edit".into(), json!({}))]),
        FakeStepScript::text("failed task"),
    ]);
    backend.push_scripts((0..7).map(|_| FakeStepScript::text("done")));
    let actor = spawn_actor(
        Tier::Low,
        HarnessFeatures {
            anti_slump_mode: harness_types::features::AntiSlumpMode::Borrow,
            ..HarnessFeatures::ultra_saver()
        },
        backend.clone(),
        tools,
    );
    actor
        .update_baseline(ModelSelector {
            tier: Some(Tier::Low),
            explicit_model: None,
            thinking: Some(ThinkingLevel::High),
            duration: OverrideDuration::Pinned,
        })
        .await
        .unwrap();
    actor.submit_turn(TurnRequest::new("hard task")).await.unwrap();
    let req = || {
        let mut r = TurnRequest::new("继续");
        r.tier_advice = Some(TierAdvice {
            input_id: "i".into(),
            mode: AutoTierMode::Effort,
            suggested: None,
            suggested_thinking: None,
            baseline_tier: Tier::Low,
            baseline_thinking: ThinkingLevel::Off,
            score: Some(0.99),
            reason: "short followup".into(),
            downgrade_confirmations: 2,
            shadow: false,
            direction: Some("down".into()),
            confidence: Some(0.99),
        });
        r
    };
    let borrowed = actor.submit_turn(req()).await.unwrap();
    assert_eq!(borrowed.effective_target.tier, Tier::Med);
    // Borrowed turn restores baseline; no automatic downgrade for the next three turns.
    for _ in 0..3 {
        actor.submit_turn(req()).await.unwrap();
    }
    assert_eq!(actor.snapshot().await.unwrap().active.thinking, ThinkingLevel::High);
    actor.submit_turn(req()).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().active.thinking, ThinkingLevel::High);
    actor.submit_turn(req()).await.unwrap();
    assert_eq!(actor.snapshot().await.unwrap().active.thinking, ThinkingLevel::Medium);
    actor.shutdown().await.unwrap();
    let requests = backend.recorded_requests();
    assert_eq!(requests[3].tier, Tier::Med);
    assert_eq!(requests[3].thinking, ThinkingLevel::Medium);
}

#[test]
fn configured_persistent_is_manual_only_never_automatic_escalation() {
    let mut config = agy_claude_router(Tier::Low);
    let med = config.tier_bindings.iter_mut().find(|b| b.tier == Tier::Med).unwrap();
    med.primary.provider_id = ProviderId::new("chatgpt");
    med.primary.model_id = "gpt-6.3-astra".into();
    med.primary.default_thinking = ThinkingLevel::Persistent;
    let mut router = TierRouter::new(config).unwrap();
    let manual = ModelSelector {
        tier: Some(Tier::Med),
        explicit_model: None,
        thinking: None,
        duration: OverrideDuration::Pinned,
    };
    assert!(router.apply_auto_selection(manual.clone(), 0, false).is_err());
    assert!(router.escalate_from_slump(&harness_types::RequestCapabilities::default(), 0).is_none());
    router.update_baseline(manual).unwrap();
    assert_eq!(router.active().thinking, ThinkingLevel::Persistent);
}
