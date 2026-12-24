//! Tier and thinking level chosen for one step, one turn or for good.

use std::sync::Arc;

use harness_runtime::{
    FakeBackend, FakeStepScript, FakeToolRunner, RoutingMode, RuntimeError, SessionActorState, SlumpSignal, TierRouter,
    ToolExecResult, TurnRequest,
};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::{
    CallId, HarnessFeatures, ModelSelector, OverrideDuration, ProviderError, RejectionCode, RequestCapabilities,
    ThinkingLevel, Tier,
};
use serde_json::json;
use tokio::sync::Notify;

use crate::support::config::agy_claude_router;
use crate::support::scripted::{spawn_actor, BarrierToolRunner};

#[tokio::test]
async fn turn_override_fable_medium_reverts_on_success() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    // 第 1 步模型调用 effort 借调 claude/fable + medium（duration: "turn"），第 2 步以 fable 执行并结束。
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("c1".to_string()),
            "effort".to_string(),
            json!({
                "model": "claude/fable",
                "thinking": "medium",
                "duration": "turn",
                "reason": "deep check"
            }),
        )]),
        FakeStepScript::text("done with fable"),
        FakeStepScript::text("next turn on baseline"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let outcome = actor.submit_turn(TurnRequest::new("solve hard bug")).await.expect("turn 1");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.assistant_text, "done with fable");
    assert_eq!(outcome.effective_target.model_id, "fable");
    assert_eq!(outcome.effective_target.tier, Tier::XHigh);
    assert_eq!(outcome.effective_target.thinking, ThinkingLevel::Medium);
    assert!(outcome.reverted_to_baseline);
    assert_eq!(outcome.post_turn_target.model_id, "4h");
    assert_eq!(outcome.post_turn_target.tier, Tier::Med);
    assert_eq!(outcome.post_turn_target.thinking, ThinkingLevel::Medium);

    // 验证第 2 步真实发送给了 fable + medium，而下一回合恢复 agy/4h。
    let outcome2 = actor.submit_turn(TurnRequest::new("follow up")).await.expect("turn 2");
    assert_eq!(outcome2.status, RunStatus::Succeeded);
    assert!(!outcome2.reverted_to_baseline);

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].model_id, "4h");
    assert_eq!(reqs[1].model_id, "fable");
    assert_eq!(reqs[1].thinking, ThinkingLevel::Medium);
    assert_eq!(reqs[2].model_id, "4h");
    assert_eq!(reqs[2].tier, Tier::Med);

    let snap = actor.snapshot().await.expect("snapshot");
    assert_eq!(snap.state, SessionActorState::Idle);
    assert_eq!(snap.active.model_id, "4h");
    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn turn_override_fable_medium_reverts_on_error() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::error(ProviderError::Transport { message: "upstream timeout".to_string(), retryable: true }),
        FakeStepScript::text("recovered on baseline"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let selector = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };
    let outcome = actor
        .submit_turn(TurnRequest::new("risky step").with_override(selector))
        .await
        .expect("turn 1 completes with Failed status");

    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.error.as_deref().unwrap_or("").contains("timeout"));
    assert_eq!(outcome.effective_target.model_id, "fable");
    assert_eq!(outcome.effective_target.thinking, ThinkingLevel::Medium);
    assert!(outcome.reverted_to_baseline);
    assert_eq!(outcome.post_turn_target.model_id, "4h");
    assert_eq!(outcome.post_turn_target.tier, Tier::Med);
    assert!(outcome.hot_cache_preserved);
    assert!(!outcome.squash_triggered);

    let snap = actor.snapshot().await.expect("snapshot");
    assert_eq!(snap.state, SessionActorState::Idle);
    assert_eq!(snap.active.model_id, "4h");
    assert_eq!(snap.active_override_duration, None);

    // 下一回合应已自动恢复基准档位 / Next turn runs on baseline.
    let outcome2 = actor.submit_turn(TurnRequest::new("next")).await.expect("turn 2");
    assert_eq!(outcome2.effective_target.model_id, "4h");
    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn turn_override_fable_medium_reverts_on_cancel() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("should not emit").with_barriers(Arc::clone(&started), Arc::clone(&release)),
        FakeStepScript::text("after cancel on baseline"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let selector = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };

    let actor_clone = actor.clone();
    let turn_handle =
        tokio::spawn(
            async move { actor_clone.submit_turn(TurnRequest::new("long running").with_override(selector)).await },
        );

    started.notified().await;
    let mid_snap = actor.snapshot().await.expect("mid snapshot");
    assert_eq!(mid_snap.state, SessionActorState::Running);
    assert_eq!(mid_snap.active.model_id, "fable");
    assert_eq!(mid_snap.active.thinking, ThinkingLevel::Medium);

    let cancelled = actor.cancel_active_turn().await.expect("cancel call");
    assert!(cancelled);

    let outcome = turn_handle.await.expect("join").expect("turn 1");
    assert_eq!(outcome.status, RunStatus::Cancelled);
    assert_eq!(outcome.effective_target.model_id, "fable");
    assert!(outcome.reverted_to_baseline);
    assert_eq!(outcome.post_turn_target.model_id, "4h");
    assert_eq!(outcome.post_turn_target.tier, Tier::Med);
    assert!(outcome.hot_cache_preserved);

    let after_snap = actor.snapshot().await.expect("after snapshot");
    assert_eq!(after_snap.state, SessionActorState::Idle);
    assert_eq!(after_snap.active.model_id, "4h");

    let outcome2 = actor.submit_turn(TurnRequest::new("after cancel")).await.expect("turn 2");
    assert_eq!(outcome2.effective_target.model_id, "4h");
    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn pinned_override_persists_and_once_override_reverts_after_step() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("c1".to_string()),
            "h.read".to_string(),
            json!({"path": "src/lib.rs"}),
        )]),
        FakeStepScript::text("step 2 after once"),
        FakeStepScript::text("pinned stays"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    // Once 越级只在第 1 步生效，第 2 步立即弹回基准 / Once lasts 1 step only.
    let once_sel = ModelSelector {
        tier: Some(Tier::High),
        explicit_model: None,
        thinking: Some(ThinkingLevel::High),
        duration: OverrideDuration::Once,
    };
    let out1 = actor.submit_turn(TurnRequest::new("once test").with_override(once_sel)).await.expect("once turn");
    assert_eq!(out1.status, RunStatus::Succeeded);
    assert_eq!(out1.post_turn_target.model_id, "4h");

    // Pinned 越级应更新基准，回合结束后保留 / Pinned persists across turn boundary.
    let pinned_sel = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Pinned,
    };
    let out2 = actor.submit_turn(TurnRequest::new("pin test").with_override(pinned_sel)).await.expect("pinned turn");
    assert!(!out2.reverted_to_baseline);
    assert_eq!(out2.post_turn_target.model_id, "fable");
    assert_eq!(out2.baseline_target.model_id, "fable");

    let reqs = backend.recorded_requests();
    assert_eq!(reqs[0].model_id, "opus");
    assert_eq!(reqs[1].model_id, "4h");
    assert_eq!(reqs[2].model_id, "fable");
    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn duplicate_turn_overrides_overwrite_and_still_revert_to_original_baseline() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("c1".to_string()),
            "effort".to_string(),
            json!({
                "tier": "high",
                "duration": "turn",
                "reason": "first override"
            }),
        )]),
        FakeStepScript::tool_calls(vec![(
            CallId("c2".to_string()),
            "effort".to_string(),
            json!({
                "model": "claude/fable",
                "thinking": "medium",
                "duration": "turn",
                "reason": "second override replaces first"
            }),
        )]),
        FakeStepScript::text("completed after double override"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let outcome = actor.submit_turn(TurnRequest::new("double override")).await.expect("turn");

    assert_eq!(outcome.effective_target.model_id, "fable");
    assert_eq!(outcome.effective_target.thinking, ThinkingLevel::Medium);
    assert!(outcome.reverted_to_baseline);
    assert_eq!(outcome.post_turn_target.model_id, "4h");
    assert_eq!(outcome.post_turn_target.tier, Tier::Med);
    assert_eq!(outcome.baseline_target.model_id, "4h");

    let reqs = backend.recorded_requests();
    assert_eq!(reqs[0].model_id, "4h");
    assert_eq!(reqs[1].model_id, "opus");
    assert_eq!(reqs[2].model_id, "fable");
    assert_eq!(reqs[2].thinking, ThinkingLevel::Medium);
    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unavailable_model_override_returns_deterministic_rejection() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), backend, tools);

    let bad_sel = ModelSelector {
        tier: None,
        explicit_model: Some("openai/nonexistent".to_string()),
        thinking: None,
        duration: OverrideDuration::Turn,
    };

    let err = actor.set_effort(bad_sel).await.expect_err("must reject unknown model");
    match err {
        RuntimeError::Rejected(rej) => {
            assert_eq!(rej.code, RejectionCode::UnavailableModelOverride);
            let aliases = rej
                .detail
                .as_ref()
                .and_then(|d| d.get("available_aliases"))
                .and_then(|v| v.as_array())
                .expect("available_aliases in detail");
            assert!(aliases.iter().any(|v| v.as_str() == Some("claude/fable")));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let snap = actor.snapshot().await.expect("snapshot");
    assert_eq!(snap.active.model_id, "4h");
    actor.shutdown().await.expect("shutdown");
}

#[test]
fn routing_mode_respects_shadow_consult_and_pinned_handoff_thresholds() {
    let mut router = TierRouter::new(agy_claude_router(Tier::Med)).expect("init router");
    let caps = RequestCapabilities::native_api(300);

    // 大窗口 (> 4k) 跨模型 Turn 借调 -> ShadowConsultAndInject（保护主线热缓存）。
    let shadow_ov = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: Some("claude/fable".to_string()),
                thinking: Some(ThinkingLevel::Medium),
                duration: OverrideDuration::Turn,
            },
            &caps,
            12_000,
        )
        .expect("apply shadow override");
    assert_eq!(shadow_ov.routing_mode, RoutingMode::ShadowConsultAndInject);
    assert!(!shadow_ov.requires_skeletal_handoff);
    let rev = router.on_turn_finished();
    assert!(rev.reverted);

    // 同模型无损切思考 -> InPlace。
    let mut lossless_caps = caps.clone();
    lossless_caps.lossless_thinking_switch = true;
    let in_place_ov = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::High),
                duration: OverrideDuration::Turn,
            },
            &lossless_caps,
            20_000,
        )
        .expect("apply lossless thinking");
    assert_eq!(in_place_ov.routing_mode, RoutingMode::InPlace);
    let _ = router.on_turn_finished();

    // 大窗口 (> 15k) 跨模型 Pinned 切换 -> InPlace 且标记 requires_skeletal_handoff。
    let pinned_ov = router
        .apply_override(
            ModelSelector {
                tier: None,
                explicit_model: Some("claude/fable".to_string()),
                thinking: Some(ThinkingLevel::Medium),
                duration: OverrideDuration::Pinned,
            },
            &caps,
            16_000,
        )
        .expect("apply pinned override");
    assert_eq!(pinned_ov.routing_mode, RoutingMode::InPlace);
    assert!(pinned_ov.requires_skeletal_handoff);
}

#[tokio::test]
async fn effort_tool_rejects_alias_and_unknown_fields_with_invalid_argument() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    // 传入旧别名 explicit_model 以及未知字段 extra_opt，均须按 INVALID_ARGUMENT 拒绝且不切换模型。
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (
                CallId("bad1".into()),
                "effort".into(),
                json!({
                    "explicit_model": "claude/fable",
                    "duration": "turn",
                    "reason": "alias should be rejected"
                }),
            ),
            (
                CallId("bad2".into()),
                "effort".into(),
                json!({
                    "model": "claude/fable",
                    "extra_opt": 123,
                    "reason": "unknown key should be rejected"
                }),
            ),
        ]),
        FakeStepScript::text("remained on baseline"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), tools);

    let outcome = actor.submit_turn(TurnRequest::new("test strict schema")).await.expect("turn");

    assert_eq!(outcome.tool_outputs.len(), 2);
    assert!(outcome.tool_outputs[0].is_error);
    assert!(outcome.tool_outputs[0].output.contains("INVALID_ARGUMENT"));
    assert!(outcome.tool_outputs[1].is_error);
    assert!(outcome.tool_outputs[1].output.contains("INVALID_ARGUMENT"));

    // 第 2 步仍然使用基准 agy/4h，未发生模型切换。
    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].model_id, "4h");
    assert_eq!(reqs[1].tier, Tier::Med);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn once_single_step_turn_emits_effort_changed_and_sets_run_finished_reverted_tier() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_script(FakeStepScript::text("single step on high"));
    let tools = Arc::new(FakeToolRunner::new());
    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), backend, tools);

    let outcome = handle
        .submit_turn(TurnRequest::new("once single step").with_override(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Once,
        }))
        .await
        .expect("turn ok");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(outcome.reverted_to_baseline);
    assert_eq!(outcome.effective_target.tier, Tier::High);
    assert_eq!(outcome.post_turn_target.tier, Tier::Low);

    assert!(
        outcome.events.iter().any(|ev| matches!(
            ev,
            PersistentEvent::EffortChanged {
                previous_tier: Tier::High,
                active_tier: Tier::Low,
                duration: OverrideDuration::Once,
                auto_reverted: true,
                ..
            }
        )),
        "expected Once auto-revert EffortChanged event, got {:?}",
        outcome.events
    );
    assert!(
        outcome.events.iter().any(|ev| matches!(
            ev,
            PersistentEvent::RunFinished {
                reverted_to_baseline_tier: Some(tier),
                ..
            } if tier == "low"
        )),
        "expected RunFinished.reverted_to_baseline_tier == Some(\"low\"), got {:?}",
        outcome.events
    );
}

#[tokio::test]
async fn set_effort_once_during_waiting_gate_applies_to_next_step_and_is_not_eaten() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("c1".into()), "h.read".into(), json!({"path": "a.rs"}))]),
        FakeStepScript::text("step 2 on high"),
    ]);

    let gate_started = Arc::new(Notify::new());
    let gate_release = Arc::new(Notify::new());
    let tools = Arc::new(BarrierToolRunner::new(
        Arc::clone(&gate_started),
        Arc::clone(&gate_release),
        ToolExecResult::ok_readonly("read ok"),
    ));

    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), tools);
    let h2 = handle.clone();
    let turn_fut = tokio::spawn(async move { h2.submit_turn(TurnRequest::new("gate test")).await });

    gate_started.notified().await;
    let snap = handle.snapshot().await.expect("snapshot in WaitingGate");
    assert_eq!(snap.state, SessionActorState::WaitingGate);

    handle
        .set_effort(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Once,
        })
        .await
        .expect("set_effort once");

    gate_release.notify_one();
    let outcome = turn_fut.await.expect("join").expect("turn ok");
    assert_eq!(outcome.status, RunStatus::Succeeded);

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].tier, Tier::Low);
    assert_eq!(reqs[1].tier, Tier::High);
    assert_eq!(outcome.post_turn_target.tier, Tier::Low);
}

#[tokio::test]
async fn set_effort_turn_while_queued_applies_to_queued_turn_without_early_revert() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    let turn1_started = Arc::new(Notify::new());
    let turn1_release = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("turn1").with_barriers(Arc::clone(&turn1_started), Arc::clone(&turn1_release)),
        FakeStepScript::text("turn2"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), tools);

    let h1 = handle.clone();
    let t1 = tokio::spawn(async move { h1.submit_turn(TurnRequest::new("t1")).await });
    turn1_started.notified().await;

    let h2 = handle.clone();
    let t2 = tokio::spawn(async move { h2.submit_turn(TurnRequest::new("t2")).await });
    loop {
        if handle.snapshot().await.expect("snap").pending_turns == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }

    let preview = handle
        .set_effort(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Turn,
        })
        .await
        .expect("set_effort queued");
    assert_eq!(preview.active.tier, Tier::High);

    turn1_release.notify_one();
    let o1 = t1.await.expect("join1").expect("o1 ok");
    let o2 = t2.await.expect("join2").expect("o2 ok");

    assert!(!o1.reverted_to_baseline);
    assert_eq!(o2.effective_target.tier, Tier::High);
    assert!(o2.reverted_to_baseline);
    assert_eq!(o2.post_turn_target.tier, Tier::Low);

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].tier, Tier::Low);
    assert_eq!(reqs[1].tier, Tier::High);
}

#[tokio::test]
async fn update_baseline_preserves_active_slump_override_and_skips_fake_revert_when_matching() {
    // 场景 A：熔断升到 Med 时把 baseline 改为 High -> 本回合不中断，结束归还 High
    {
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        backend.push_scripts([
            FakeStepScript::tool_calls(vec![(CallId("c1".into()), "h.bash".into(), json!({}))]),
            FakeStepScript::tool_calls(vec![(CallId("c2".into()), "h.bash".into(), json!({}))]),
            FakeStepScript::tool_calls(vec![(CallId("c3".into()), "h.read".into(), json!({}))]),
            FakeStepScript::text("done"),
        ]);
        let gate_started = Arc::new(Notify::new());
        let gate_release = Arc::new(Notify::new());

        struct SlumpThenGateTools {
            step: std::sync::atomic::AtomicUsize,
            started: Arc<Notify>,
            release: Arc<Notify>,
        }
        impl harness_runtime::ToolRunner for SlumpThenGateTools {
            fn execute(
                &self,
                _call_id: CallId,
                _name: String,
                _input: serde_json::Value,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecResult> + Send + 'static>> {
                let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if idx < 2 {
                        ToolExecResult {
                            images: Vec::new(),
                            output: "bash fail".into(),
                            is_error: true,
                            applied_file_changes: 0,
                            tracked_op_succeeded: false,
                            squash_requested: false,
                            preflight_status: None,
                            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
                            slump_outcomes: Vec::new(),
                            harness_notes: Vec::new(),
                            hot_files: Vec::new(),
                        }
                    } else {
                        started.notify_waiters();
                        release.notified().await;
                        ToolExecResult::ok_readonly("ok")
                    }
                })
            }
        }

        let tools = Arc::new(SlumpThenGateTools {
            step: std::sync::atomic::AtomicUsize::new(0),
            started: Arc::clone(&gate_started),
            release: Arc::clone(&gate_release),
        });
        let features = HarnessFeatures { enable_anti_slump: true, ..Default::default() };
        let handle = spawn_actor(Tier::Low, features, Arc::clone(&backend), tools);
        let h2 = handle.clone();
        let t = tokio::spawn(async move { h2.submit_turn(TurnRequest::new("slump+update")).await });

        gate_started.notified().await;
        handle
            .update_baseline(ModelSelector {
                tier: Some(Tier::High),
                explicit_model: None,
                thinking: None,
                duration: OverrideDuration::Pinned,
            })
            .await
            .expect("update_baseline");
        let mid = handle.snapshot().await.expect("mid snap");
        assert_eq!(mid.baseline.tier, Tier::High);
        assert_eq!(mid.active.tier, Tier::High, "queued slump must not override an explicit baseline change");

        gate_release.notify_one();
        let outcome = t.await.expect("join").expect("turn ok");
        assert_eq!(outcome.baseline_target.tier, Tier::High);
        assert_eq!(outcome.post_turn_target.tier, Tier::High);
        assert!(!outcome.reverted_to_baseline);
    }

    // 场景 B：active == baseline 时（baseline 更新为与 slump active 一致的 Med）不产生假 Med->Med EffortChanged
    {
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        backend.push_scripts([
            FakeStepScript::tool_calls(vec![(CallId("c1".into()), "h.bash".into(), json!({}))]),
            FakeStepScript::tool_calls(vec![(CallId("c2".into()), "h.bash".into(), json!({}))]),
            FakeStepScript::tool_calls(vec![(CallId("c3".into()), "h.read".into(), json!({}))]),
            FakeStepScript::text("done"),
        ]);
        let gate_started = Arc::new(Notify::new());
        let gate_release = Arc::new(Notify::new());
        struct SlumpThenGateToolsB {
            step: std::sync::atomic::AtomicUsize,
            started: Arc<Notify>,
            release: Arc<Notify>,
        }
        impl harness_runtime::ToolRunner for SlumpThenGateToolsB {
            fn execute(
                &self,
                _call_id: CallId,
                _name: String,
                _input: serde_json::Value,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecResult> + Send + 'static>> {
                let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if idx < 2 {
                        ToolExecResult {
                            images: Vec::new(),
                            output: "bash fail".into(),
                            is_error: true,
                            applied_file_changes: 0,
                            tracked_op_succeeded: false,
                            squash_requested: false,
                            preflight_status: None,
                            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
                            slump_outcomes: Vec::new(),
                            harness_notes: Vec::new(),
                            hot_files: Vec::new(),
                        }
                    } else {
                        started.notify_waiters();
                        release.notified().await;
                        ToolExecResult::ok_readonly("ok")
                    }
                })
            }
        }
        let tools = Arc::new(SlumpThenGateToolsB {
            step: std::sync::atomic::AtomicUsize::new(0),
            started: Arc::clone(&gate_started),
            release: Arc::clone(&gate_release),
        });
        let features = HarnessFeatures { enable_anti_slump: true, ..Default::default() };
        let handle = spawn_actor(Tier::Low, features, Arc::clone(&backend), tools);
        let h2 = handle.clone();
        let t = tokio::spawn(async move { h2.submit_turn(TurnRequest::new("slump+match")).await });

        gate_started.notified().await;
        handle
            .update_baseline(ModelSelector {
                tier: Some(Tier::Med),
                explicit_model: None,
                thinking: None,
                duration: OverrideDuration::Pinned,
            })
            .await
            .expect("update_baseline to Med");
        gate_release.notify_one();

        let outcome = t.await.expect("join").expect("turn ok");
        assert!(!outcome.reverted_to_baseline, "active == baseline must not report revert");
        assert!(!outcome.events.iter().any(|ev| matches!(
            ev,
            PersistentEvent::EffortChanged {
                auto_reverted: true,
                previous_tier: Tier::Med,
                active_tier: Tier::Med,
                ..
            }
        )));
    }
}

#[tokio::test]
async fn set_effort_turn_binds_to_next_queued_turn_and_rejects_conflict_with_explicit_error() {
    // Part 1: T1 运行中，T2（无请求越级）与 T3（自带 claude/opus 越级）均在排队；SetEffort(Turn -> High) 必须落到 T2 而非队尾 T3
    {
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        let s1 = Arc::new(Notify::new());
        let r1 = Arc::new(Notify::new());
        backend.push_scripts([
            FakeStepScript::text("t1").with_barriers(Arc::clone(&s1), Arc::clone(&r1)),
            FakeStepScript::text("t2"),
            FakeStepScript::text("t3"),
        ]);
        let handle =
            spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), Arc::new(FakeToolRunner::new()));

        let rx1 = handle.submit_turn_channel(TurnRequest::new("t1")).await.expect("s1");
        s1.notified().await;

        let rx2 = handle.submit_turn_channel(TurnRequest::new("t2")).await.expect("s2");
        let rx3 = handle
            .submit_turn_channel(TurnRequest::new("t3").with_override(ModelSelector {
                tier: None,
                explicit_model: Some("claude/fable".into()),
                thinking: None,
                duration: OverrideDuration::Turn,
            }))
            .await
            .expect("s3");
        while handle.snapshot().await.expect("snap").pending_turns < 2 {
            tokio::task::yield_now().await;
        }

        let out = handle
            .set_effort(ModelSelector {
                tier: Some(Tier::High),
                explicit_model: None,
                thinking: None,
                duration: OverrideDuration::Turn,
            })
            .await
            .expect("binds cleanly to T2");
        assert_eq!(out.active.tier, Tier::High);

        r1.notify_one();
        let o1 = rx1.await.expect("r1").expect("o1");
        let o2 = rx2.await.expect("r2").expect("o2");
        let o3 = rx3.await.expect("r3").expect("o3");

        assert_eq!(o1.effective_target.tier, Tier::Low);
        assert_eq!(o2.effective_target.tier, Tier::High);
        assert_eq!(o3.effective_target.model_id, "fable");
    }

    // Part 2: 下一回合（T2）已有请求级越级，SetEffort(Turn) 必须显式报冲突错误并保留 T2 与 T3 原配置
    {
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        let s1 = Arc::new(Notify::new());
        let r1 = Arc::new(Notify::new());
        backend.push_scripts([
            FakeStepScript::text("t1").with_barriers(Arc::clone(&s1), Arc::clone(&r1)),
            FakeStepScript::text("t2"),
            FakeStepScript::text("t3"),
        ]);
        let handle =
            spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), Arc::new(FakeToolRunner::new()));

        let rx1 = handle.submit_turn_channel(TurnRequest::new("t1")).await.expect("s1");
        s1.notified().await;

        let rx2 = handle
            .submit_turn_channel(TurnRequest::new("t2").with_override(ModelSelector {
                tier: None,
                explicit_model: Some("claude/fable".into()),
                thinking: None,
                duration: OverrideDuration::Turn,
            }))
            .await
            .expect("s2");
        let rx3 = handle.submit_turn_channel(TurnRequest::new("t3")).await.expect("s3");
        while handle.snapshot().await.expect("snap").pending_turns < 2 {
            tokio::task::yield_now().await;
        }

        let err = handle
            .set_effort(ModelSelector {
                tier: Some(Tier::High),
                explicit_model: None,
                thinking: None,
                duration: OverrideDuration::Turn,
            })
            .await
            .expect_err("conflict must be rejected explicitly");
        assert!(matches!(err, RuntimeError::EffortOverrideConflict { .. }), "got {:?}", err);

        r1.notify_one();
        let _o1 = rx1.await.expect("r1").expect("o1");
        let o2 = rx2.await.expect("r2").expect("o2");
        let o3 = rx3.await.expect("r3").expect("o3");
        assert_eq!(o2.effective_target.model_id, "fable");
        assert_eq!(o3.effective_target.tier, Tier::Low);
    }
}

#[tokio::test]
async fn once_step_revert_then_pinned_step_reports_last_executed_target_as_effective_target() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("e1".into()),
            "effort".into(),
            json!({
                "tier": "med",
                "duration": "pinned"
            }),
        )]),
        FakeStepScript::text("step 2 executed on pinned med"),
    ]);
    let handle =
        spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), Arc::new(FakeToolRunner::new()));

    let outcome = handle
        .submit_turn(TurnRequest::new("once then pinned").with_override(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Once,
        }))
        .await
        .expect("turn ok");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(outcome.reverted_to_baseline, "step 1 Once revert occurred mid-turn");
    assert_eq!(
        outcome.effective_target.tier,
        Tier::Med,
        "effective_target must reflect last executed target (Med), not initial Once (High)"
    );
    assert_eq!(outcome.post_turn_target.tier, Tier::Med);
    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].tier, Tier::High);
    assert_eq!(reqs[1].tier, Tier::Med);
}

#[tokio::test]
async fn set_effort_once_during_ending_step_does_not_pollute_current_turn_and_applies_next_request() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    let s1 = Arc::new(Notify::new());
    let r1 = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("t1 ends directly").with_barriers(Arc::clone(&s1), Arc::clone(&r1)),
        FakeStepScript::text("t2 uses Once"),
        FakeStepScript::text("t3 back on low"),
    ]);
    let handle =
        spawn_actor(Tier::Low, HarnessFeatures::default(), Arc::clone(&backend), Arc::new(FakeToolRunner::new()));

    let rx1 = handle.submit_turn_channel(TurnRequest::new("t1")).await.expect("s1");
    s1.notified().await;

    handle
        .set_effort(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Once,
        })
        .await
        .expect("stage Once");

    r1.notify_one();
    let o1 = rx1.await.expect("r1").expect("o1");
    assert_eq!(o1.effective_target.tier, Tier::Low);
    assert!(!o1.reverted_to_baseline);
    assert!(
        !o1.events.iter().any(|ev| matches!(ev, PersistentEvent::EffortChanged { .. })),
        "unexecuted Once must not pollute ending turn: {:?}",
        o1.events
    );

    // 下一次实际发出的模型请求（T2）消费该 Once 并正确归还。
    let o2 = handle.submit_turn(TurnRequest::new("t2")).await.expect("o2");
    assert_eq!(o2.effective_target.tier, Tier::High);
    assert!(o2.reverted_to_baseline);
    assert_eq!(o2.post_turn_target.tier, Tier::Low);

    let o3 = handle.submit_turn(TurnRequest::new("t3")).await.expect("o3");
    assert_eq!(o3.effective_target.tier, Tier::Low);
    let reqs = backend.recorded_requests();
    assert_eq!(reqs.iter().map(|r| r.tier).collect::<Vec<_>>(), vec![Tier::Low, Tier::High, Tier::Low]);
}
