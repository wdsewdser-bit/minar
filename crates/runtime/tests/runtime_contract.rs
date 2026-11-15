//! harness-runtime 契约测试（W05）。
//! Contract test suite for harness-runtime (W05).

use std::sync::Arc;
use std::time::Duration;

use harness_runtime::{
    default_capability_downgrades_path, evaluate_idle_squash_policy, CacheInvalidationGuard,
    CapabilityDowngradeStore, Clock, DowngradeRecord, FakeBackend, FakeStepScript,
    FakeToolRunner, FileCapabilityDowngradeStore, IdleSquashContext, ManualClock, ModelChannelKey,
    RoutingMode, RuntimeError, SessionActorConfig, SessionActorHandle, SessionActorState,
    SlumpGuard, SlumpSignal, SquashDecision, SquashSkipReason, TierRouter, TierRouterConfig,
    ToolExecResult, TurnRequest, CACHE_INVALIDATION_WARNING_CODE,
    CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE,
    CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH, RUN_FINISHED_REASON_EMPTY_RESPONSE,
    RUN_FINISHED_REASON_SUCCEEDED, SLUMP_HEADER,
};
use harness_types::events::{
    EphemeralNotification, PersistentEvent, PreflightCompileStatus, RunStatus,
};
use harness_types::{
    CallId, HarnessFeatures, ModelPoolItem, ModelSelector, OverrideDuration, ProviderError,
    ProviderId, RejectionCode, RequestCapabilities, SessionId, ThinkingLevel, Tier,
    TierBindingInfo, TierBindingTarget,
};
use serde_json::json;
use tokio::sync::Notify;

fn test_router_config(baseline_tier: Tier) -> TierRouterConfig {
    let agy = ProviderId("agy".to_string());
    let claude = ProviderId("claude".to_string());
    TierRouterConfig {
        session_id: SessionId("sess-test".to_string()),
        baseline_tier,
        tier_bindings: vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "gemini-flash".to_string(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "4h".to_string(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::High,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "opus".to_string(),
                    default_thinking: ThinkingLevel::High,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::XHigh,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "fable".to_string(),
                    default_thinking: ThinkingLevel::XHigh,
                },
                fallback: None,
            },
        ],
        enabled_pool: vec![
            ModelPoolItem {
                provider_id: agy.clone(),
                model_id: "gemini-flash".to_string(),
                alias: "agy/flash".to_string(),
                default_thinking: ThinkingLevel::Off,
                supports_vision: false,
                context_window: 128_000,
                max_output_tokens: 8_192,
            },
            ModelPoolItem {
                provider_id: agy,
                model_id: "4h".to_string(),
                alias: "agy/4h".to_string(),
                default_thinking: ThinkingLevel::Medium,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude.clone(),
                model_id: "opus".to_string(),
                alias: "claude/opus".to_string(),
                default_thinking: ThinkingLevel::High,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude,
                model_id: "fable".to_string(),
                alias: "claude/fable".to_string(),
                default_thinking: ThinkingLevel::XHigh,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 32_768,
            },
        ],
    }
}

fn spawn_actor(
    baseline_tier: Tier,
    features: HarnessFeatures,
    backend: Arc<FakeBackend>,
    tools: Arc<FakeToolRunner>,
) -> SessionActorHandle {
    let cfg = SessionActorConfig::new(
        SessionId("sess-test".to_string()),
        features,
        test_router_config(baseline_tier),
    );
    SessionActorHandle::spawn(cfg, backend, tools).expect("spawn session actor")
}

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

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let outcome = actor
        .submit_turn(TurnRequest::new("solve hard bug"))
        .await
        .expect("turn 1");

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
    let outcome2 = actor
        .submit_turn(TurnRequest::new("follow up"))
        .await
        .expect("turn 2");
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
        FakeStepScript::error(ProviderError::Transport {
            message: "upstream timeout".to_string(),
            retryable: true,
        }),
        FakeStepScript::text("recovered on baseline"),
    ]);

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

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
    let outcome2 = actor
        .submit_turn(TurnRequest::new("next"))
        .await
        .expect("turn 2");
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
        FakeStepScript::text("should not emit")
            .with_barriers(Arc::clone(&started), Arc::clone(&release)),
        FakeStepScript::text("after cancel on baseline"),
    ]);

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let selector = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };

    let actor_clone = actor.clone();
    let turn_handle = tokio::spawn(async move {
        actor_clone
            .submit_turn(TurnRequest::new("long running").with_override(selector))
            .await
    });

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

    let outcome2 = actor
        .submit_turn(TurnRequest::new("after cancel"))
        .await
        .expect("turn 2");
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

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    // Once 越级只在第 1 步生效，第 2 步立即弹回基准 / Once lasts 1 step only.
    let once_sel = ModelSelector {
        tier: Some(Tier::High),
        explicit_model: None,
        thinking: Some(ThinkingLevel::High),
        duration: OverrideDuration::Once,
    };
    let out1 = actor
        .submit_turn(TurnRequest::new("once test").with_override(once_sel))
        .await
        .expect("once turn");
    assert_eq!(out1.status, RunStatus::Succeeded);
    assert_eq!(out1.post_turn_target.model_id, "4h");

    // Pinned 越级应更新基准，回合结束后保留 / Pinned persists across turn boundary.
    let pinned_sel = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Pinned,
    };
    let out2 = actor
        .submit_turn(TurnRequest::new("pin test").with_override(pinned_sel))
        .await
        .expect("pinned turn");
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

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let outcome = actor
        .submit_turn(TurnRequest::new("double override"))
        .await
        .expect("turn");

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
    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        backend,
        tools,
    );

    let bad_sel = ModelSelector {
        tier: None,
        explicit_model: Some("openai/nonexistent".to_string()),
        thinking: None,
        duration: OverrideDuration::Turn,
    };

    let err = actor
        .set_effort(bad_sel)
        .await
        .expect_err("must reject unknown model");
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

#[tokio::test]
async fn readonly_turn_skips_squash_and_preserves_hot_cache() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (
                CallId("r1".to_string()),
                "h.read".to_string(),
                json!({"path": "src/main.rs"}),
            ),
            (
                CallId("r2".to_string()),
                "h.grep".to_string(),
                json!({"pattern": "TierRouter"}),
            ),
        ]),
        FakeStepScript::text("read summary"),
    ]);

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        Arc::clone(&tools),
    );

    let outcome = actor
        .submit_turn(TurnRequest::new("inspect codebase"))
        .await
        .expect("readonly turn");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.applied_file_changes, 0);
    assert!(!outcome.squash_triggered);
    assert!(outcome.hot_cache_preserved);
    assert!(matches!(
        outcome.squash_decision,
        SquashDecision::Skip {
            reason: SquashSkipReason::ReadonlyTxNoAutoSquash,
            keep_hot_cache: true,
            ..
        }
    ));
    assert!(outcome
        .rejections
        .iter()
        .any(|r| r.code == RejectionCode::ReadonlyTxNoAutoSquash));

    // 对比：存在 applied 写入且 preflight 通过时允许 Squash；preflight 失败时禁止 Squash 且保留热缓存。
    let pass_decision = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        has_tx_start_checkpoint: true,
        applied_file_changes: 1,
        explicit_squash_requested: false,
        preflight_status: Some(PreflightCompileStatus::Passed),
    });
    assert!(pass_decision.should_squash());
    assert!(!pass_decision.keep_hot_cache());

    let fail_decision = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        has_tx_start_checkpoint: true,
        applied_file_changes: 1,
        explicit_squash_requested: true,
        preflight_status: Some(PreflightCompileStatus::Failed),
    });
    assert!(!fail_decision.should_squash());
    assert!(fail_decision.keep_hot_cache());
    assert!(matches!(
        fail_decision,
        SquashDecision::Skip {
            reason: SquashSkipReason::PreflightFailedNoSquash,
            ..
        }
    ));

    // agy-bridge 不支持 Rewind-Squash，应跳过并保持热缓存。
    let agy_decision = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::agy_cli(),
        has_tx_start_checkpoint: true,
        applied_file_changes: 2,
        explicit_squash_requested: true,
        preflight_status: Some(PreflightCompileStatus::Passed),
    });
    assert!(!agy_decision.should_squash());
    assert!(agy_decision.keep_hot_cache());

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn slump_guard_escalates_on_two_consecutive_failures_and_injects_header() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    // 连续两次失败：第 1 次 STALE_REVISION，第 2 次 ANCHOR_MISMATCH（或 h.bash 非零退出）
    tools.push_results([
        ToolExecResult {
            output: "stale rev a1b2c3d4".to_string(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult {
            output: "exit code 1: cargo test failed".to_string(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
        },
    ]);

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("e1".to_string()),
            "h.edit".to_string(),
            json!({}),
        )]),
        FakeStepScript::tool_calls(vec![(
            CallId("b1".to_string()),
            "h.bash".to_string(),
            json!({"cmd": "cargo test"}),
        )]),
        FakeStepScript::text("fixed on med"),
    ]);

    let actor = spawn_actor(
        Tier::Low,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let outcome = actor
        .submit_turn(TurnRequest::new("fix compile"))
        .await
        .expect("turn");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.slump_escalations.len(), 1);
    assert_eq!(
        outcome.slump_escalations[0].rejection.code,
        RejectionCode::SlumpGuardEscalated
    );
    assert_eq!(outcome.slump_escalations[0].from_tier, Tier::Low);
    assert_eq!(outcome.slump_escalations[0].to_tier, Tier::Med);
    assert_eq!(outcome.slump_escalations[0].header, SLUMP_HEADER);

    // 验证第 2 次工具输出头部已注入标准提示 / Header injected into 2nd tool output.
    assert!(!outcome.tool_outputs[0].output.starts_with(SLUMP_HEADER));
    assert!(outcome.tool_outputs[1].output.starts_with(SLUMP_HEADER));

    // 验证第 3 步已自动提档至 Med（agy/4h）发送给模型，且回合结束后按 turn 归还基准 Low（不改写 baseline_tier）。
    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].tier, Tier::Low);
    assert_eq!(reqs[1].tier, Tier::Low);
    assert_eq!(reqs[2].tier, Tier::Med);
    assert_eq!(reqs[2].model_id, "4h");
    assert!(outcome.reverted_to_baseline);
    assert_eq!(outcome.baseline_target.tier, Tier::Low);
    assert_eq!(outcome.post_turn_target.tier, Tier::Low);
    assert!(outcome.events.iter().any(|ev| matches!(
        ev,
        PersistentEvent::RunFinished {
            reverted_to_baseline_tier: Some(t),
            ..
        } if t == "low"
    )));

    actor.shutdown().await.expect("shutdown");
}

#[test]
fn slump_guard_single_failure_and_intermediate_success_do_not_escalate() {
    let features = HarnessFeatures::ultra_saver();
    let mut guard = SlumpGuard::new();

    // 1 次报错不提档 / Single failure must not escalate.
    let first = guard.observe_failure(&features, Tier::Low, SlumpSignal::AnchorMismatch);
    assert!(first.is_none());
    assert_eq!(guard.consecutive_failures(), 1);

    // 中间被计数操作成功清零 / Tracked tool success resets streak to zero.
    guard.record_tool_success("h.edit");
    assert_eq!(guard.consecutive_failures(), 0);

    // 再来 1 次报错仍不提档 / Another single failure does not escalate.
    let second = guard.observe_failure(
        &features,
        Tier::Low,
        SlumpSignal::BashNonZeroExit { exit_code: 2 },
    );
    assert!(second.is_none());
    assert_eq!(guard.consecutive_failures(), 1);
}

#[test]
fn slump_guard_disabled_by_feature_flag_does_not_escalate() {
    let mut features = HarnessFeatures::ultra_saver();
    features.enable_anti_slump = false;
    let mut guard = SlumpGuard::new();

    for _ in 0..4 {
        assert!(guard
            .observe_failure(&features, Tier::Low, SlumpSignal::StaleRevision)
            .is_none());
    }
    assert_eq!(guard.consecutive_failures(), 0);
}

#[test]
fn slump_guard_non_low_tier_does_not_escalate() {
    let features = HarnessFeatures::ultra_saver();
    let mut guard = SlumpGuard::new();

    for tier in [Tier::Med, Tier::High, Tier::XHigh] {
        for _ in 0..3 {
            assert!(guard
                .observe_failure(
                    &features,
                    tier,
                    SlumpSignal::BashNonZeroExit { exit_code: 1 }
                )
                .is_none());
        }
    }
    assert_eq!(guard.consecutive_failures(), 0);
}

#[tokio::test]
async fn empty_model_turn_and_empty_user_input_behave_cleanly() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());
    backend.push_script(FakeStepScript::empty());

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    // 空输入边界拒绝，不影响状态机继续服务 / Empty user input rejected cleanly.
    let err = actor
        .submit_turn(TurnRequest::new("   
	 "))
        .await
        .expect_err("empty input rejected");
    assert_eq!(err, RuntimeError::EmptyTurnInput);
    assert_eq!(
        actor.snapshot().await.expect("snap").state,
        SessionActorState::Idle
    );

    // 模型空回合（无文本、无工具调用），仍执行归还档位与只读保缓存。
    let sel = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".to_string()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };
    let empty_turn = actor
        .submit_turn(TurnRequest::new("say nothing").with_override(sel))
        .await
        .expect("empty model turn");
    assert_eq!(empty_turn.status, RunStatus::Succeeded);
    assert_eq!(empty_turn.assistant_text, "");
    assert_eq!(empty_turn.steps_executed, 1);
    assert!(empty_turn.reverted_to_baseline);
    assert_eq!(empty_turn.post_turn_target.model_id, "4h");
    assert!(!empty_turn.squash_triggered);
    assert!(empty_turn.hot_cache_preserved);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_turns_are_strictly_serialized() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    let turn1_started = Arc::new(Notify::new());
    let turn1_release = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("first done")
            .with_barriers(Arc::clone(&turn1_started), Arc::clone(&turn1_release)),
        FakeStepScript::text("second done"),
    ]);

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let a1 = actor.clone();
    let h1 = tokio::spawn(async move { a1.submit_turn(TurnRequest::new("message-1")).await });

    // 等第 1 条消息进入模型推理后，再并发提交第 2 条消息。
    turn1_started.notified().await;

    let a2 = actor.clone();
    let h2 = tokio::spawn(async move { a2.submit_turn(TurnRequest::new("message-2")).await });

    // 给事件循环让出调度片，确认第 2 条消息被排队串行化而不会并发打到后端。
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(backend.recorded_requests().len(), 1);
    let snap = actor.snapshot().await.expect("snapshot");
    assert_eq!(snap.state, SessionActorState::Running);
    assert_eq!(snap.pending_turns, 1);

    turn1_release.notify_waiters();

    let (r1, r2) = tokio::join!(h1, h2);
    let out1 = r1.expect("join 1").expect("turn 1");
    let out2 = r2.expect("join 2").expect("turn 2");
    assert_eq!(out1.assistant_text, "first done");
    assert_eq!(out2.assistant_text, "second done");

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let text0 = format!("{:?}", reqs[0].messages[0].blocks);
    let text1 = format!("{:?}", reqs[1].messages[0].blocks);
    assert!(text0.contains("message-1"));
    assert!(text1.contains("message-2"));

    let end_snap = actor.snapshot().await.expect("end snapshot");
    assert_eq!(end_snap.state, SessionActorState::Idle);
    assert_eq!(end_snap.pending_turns, 0);
    assert_eq!(end_snap.completed_turns, 2);

    actor.shutdown().await.expect("shutdown");
}

#[test]
fn routing_mode_respects_shadow_consult_and_pinned_handoff_thresholds() {
    let mut router = TierRouter::new(test_router_config(Tier::Med)).expect("init router");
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
async fn slump_guard_preserves_baseline_reverts_on_idle_and_retriggers_next_turn() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    // Turn 1: Low -> 2 次连续失败 -> 提档 Med 执行第 3 步 -> Idle 归还 Low。
    // Turn 2: 再次从 Low 起步 -> 2 次连续失败 -> 再次触发提档 Med -> Idle 归还 Low。
    tools.push_results([
        ToolExecResult {
            output: "stale 1".to_string(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult {
            output: "anchor 2".to_string(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
        },
        ToolExecResult {
            output: "bash fail 1".to_string(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
        },
        ToolExecResult {
            output: "bash fail 2".to_string(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 2 }),
        },
    ]);

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("t1e1".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("t1e2".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::text("turn 1 done on med"),
        FakeStepScript::tool_calls(vec![(CallId("t2b1".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("t2b2".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::text("turn 2 done on med"),
    ]);

    let actor = spawn_actor(
        Tier::Low,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let out1 = actor
        .submit_turn(TurnRequest::new("turn 1"))
        .await
        .expect("turn 1");
    assert_eq!(out1.slump_escalations.len(), 1);
    assert_eq!(out1.effective_target.tier, Tier::Med);
    assert!(out1.reverted_to_baseline);
    assert_eq!(out1.baseline_target.tier, Tier::Low);
    assert_eq!(out1.post_turn_target.tier, Tier::Low);
    assert!(out1.events.iter().any(|ev| matches!(
        ev,
        PersistentEvent::RunFinished {
            reverted_to_baseline_tier: Some(t),
            ..
        } if t == "low"
    )));

    let mid_snap = actor.snapshot().await.expect("snap after turn 1");
    assert_eq!(mid_snap.baseline.tier, Tier::Low);
    assert_eq!(mid_snap.active.tier, Tier::Low);

    let out2 = actor
        .submit_turn(TurnRequest::new("turn 2"))
        .await
        .expect("turn 2");
    assert_eq!(out2.slump_escalations.len(), 1);
    assert_eq!(out2.effective_target.tier, Tier::Med);
    assert!(out2.reverted_to_baseline);
    assert_eq!(out2.baseline_target.tier, Tier::Low);
    assert_eq!(out2.post_turn_target.tier, Tier::Low);

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[0].tier, Tier::Low);
    assert_eq!(reqs[2].tier, Tier::Med);
    assert_eq!(reqs[3].tier, Tier::Low);
    assert_eq!(reqs[5].tier, Tier::Med);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn slump_guard_resets_only_on_tracked_ops_not_readonly_tools() {
    // 场景 A：失败 edit -> 成功 read -> 失败 edit => 必须触发熔断提档。
    let backend_a = Arc::new(FakeBackend::default());
    let tools_a = Arc::new(FakeToolRunner::new());
    tools_a.push_results([
        ToolExecResult {
            output: "stale".into(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult::ok_readonly("file contents"),
        ToolExecResult {
            output: "anchor mismatch".into(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
        },
    ]);
    backend_a.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("a1".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("a2".into()), "h.read".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("a3".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::text("escalated after read"),
    ]);

    let actor_a = spawn_actor(
        Tier::Low,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend_a),
        tools_a,
    );
    let out_a = actor_a
        .submit_turn(TurnRequest::new("edit read edit"))
        .await
        .expect("turn a");
    assert_eq!(out_a.slump_escalations.len(), 1);
    assert!(out_a.tool_outputs[2].output.starts_with(SLUMP_HEADER));
    assert_eq!(backend_a.recorded_requests()[3].tier, Tier::Med);
    actor_a.shutdown().await.expect("shutdown a");

    // 场景 B：失败 edit -> 成功 edit -> 失败 edit => 不触发熔断提档。
    let backend_b = Arc::new(FakeBackend::default());
    let tools_b = Arc::new(FakeToolRunner::new());
    tools_b.push_results([
        ToolExecResult {
            output: "stale".into(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult {
            output: "edit applied".into(),
            is_error: false,
            applied_file_changes: 1,
            squash_requested: false,
            preflight_status: None,
            slump_signal: None,
        },
        ToolExecResult {
            output: "anchor mismatch".into(),
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
        },
    ]);
    backend_b.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("b1".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("b2".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("b3".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::text("stayed low"),
    ]);

    let actor_b = spawn_actor(
        Tier::Low,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend_b),
        tools_b,
    );
    let out_b = actor_b
        .submit_turn(TurnRequest::new("edit ok edit"))
        .await
        .expect("turn b");
    assert!(out_b.slump_escalations.is_empty());
    assert_eq!(backend_b.recorded_requests()[3].tier, Tier::Low);
    actor_b.shutdown().await.expect("shutdown b");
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

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let outcome = actor
        .submit_turn(TurnRequest::new("test strict schema"))
        .await
        .expect("turn");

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
async fn empty_model_response_has_distinct_run_finished_reason_from_readonly_turn() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::empty(),
        FakeStepScript::tool_calls(vec![(
            CallId("r1".into()),
            "h.read".into(),
            json!({"path": "Cargo.toml"}),
        )]),
        FakeStepScript::text("inspected Cargo.toml"),
    ]);

    let actor = spawn_actor(
        Tier::Med,
        HarnessFeatures::ultra_saver(),
        Arc::clone(&backend),
        tools,
    );

    let empty_out = actor
        .submit_turn(TurnRequest::new("empty response turn"))
        .await
        .expect("empty response turn");
    let readonly_out = actor
        .submit_turn(TurnRequest::new("normal readonly turn"))
        .await
        .expect("normal readonly turn");

    let extract_reason = |events: &[PersistentEvent]| -> String {
        events
            .iter()
            .find_map(|e| match e {
                PersistentEvent::RunFinished { reason, .. } => Some(reason.clone()),
                _ => None,
            })
            .expect("RunFinished event")
    };

    let empty_reason = extract_reason(&empty_out.events);
    let readonly_reason = extract_reason(&readonly_out.events);

    assert_eq!(empty_reason, RUN_FINISHED_REASON_EMPTY_RESPONSE);
    assert_eq!(readonly_reason, RUN_FINISHED_REASON_SUCCEEDED);
    assert_ne!(empty_reason, readonly_reason);
    assert!(!empty_out.squash_triggered);
    assert!(empty_out.hot_cache_preserved);
    assert!(!readonly_out.squash_triggered);
    assert!(readonly_out.hot_cache_preserved);

    actor.shutdown().await.expect("shutdown");
}

fn lossless_backend_with_opus_baseline() -> (Arc<FakeBackend>, SessionActorConfig) {
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = true;
    let backend = Arc::new(FakeBackend::new(caps));

    let mut router_cfg = test_router_config(Tier::High);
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

    let cfg = SessionActorConfig::new(
        SessionId("sess-cache-guard".to_string()),
        HarnessFeatures::ultra_saver(),
        router_cfg,
    )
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

    // Turn 1：建立基线 cache_read = 10_000。
    let t1 = actor
        .submit_turn(TurnRequest::new("turn 1"))
        .await
        .expect("t1");
    assert!(t1.cache_downgrades.is_empty());
    assert!(t1.warnings.is_empty());

    // Turn 2：同模型仅切思考（High -> XHigh），首次走路径 A (InPlace)，但实测暴跌 60% -> 降级并告警。
    let switch_sel = ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    let t2 = actor
        .submit_turn(TurnRequest::new("turn 2").with_override(switch_sel.clone()))
        .await
        .expect("t2");
    assert_eq!(t2.override_outcomes.len(), 1);
    assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert_eq!(t2.cache_downgrades.len(), 1);
    assert_eq!(
        t2.cache_downgrades[0].key,
        ModelChannelKey::new(ProviderId("claude".into()), "opus")
    );
    assert_eq!(t2.cache_downgrades[0].drop_percent, 60);
    assert_eq!(t2.warnings.len(), 1);
    assert!(matches!(
        &t2.warnings[0],
        EphemeralNotification::ServerWarning { code, .. }
            if code == CACHE_INVALIDATION_WARNING_CODE
    ));

    // Turn 3：同一模型+通道再次切思考，必须读到降级后的 false 而走路径 B (ShadowConsultAndInject)。
    let t3 = actor
        .submit_turn(TurnRequest::new("turn 3").with_override(switch_sel))
        .await
        .expect("t3");
    assert_eq!(t3.override_outcomes.len(), 1);
    assert_eq!(
        t3.override_outcomes[0].routing_mode,
        RoutingMode::ShadowConsultAndInject
    );
    assert!(t3.cache_downgrades.is_empty());

    actor.shutdown().await.expect("shutdown");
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
    let t2 = actor
        .submit_turn(TurnRequest::new("t2").with_override(switch_sel.clone()))
        .await
        .expect("t2");
    assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert!(t2.cache_downgrades.is_empty());
    assert!(t2.warnings.is_empty());

    // 下一次切换仍应保持路径 A (InPlace)。
    let t3 = actor
        .submit_turn(TurnRequest::new("t3").with_override(switch_sel))
        .await
        .expect("t3");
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

    // 预热 claude/opus 后切思考并发生 60% 暴跌，仅降级 ("claude", "opus")。
    assert!(router.observe_usage(&claude, "opus", 10_000).is_none());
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
    let alert = router.observe_usage(&claude, "opus", 4_000);
    assert!(alert.is_some());
    let _ = router.on_turn_finished();

    assert!(!router.effective_lossless_thinking_switch(&claude, "opus", &caps));
    assert!(router.effective_lossless_thinking_switch(&claude, "haiku", &caps));
    assert!(router.effective_lossless_thinking_switch(&bedrock, "opus", &caps));

    // claude/opus 再次切思考走路径 B。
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

    // 切到 claude/haiku（Pinned）后同模型切思考仍走路径 A。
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

    // 切到另一后端同名模型 bedrock/opus（Pinned）后同模型切思考也仍走路径 A。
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
    // Turn 2：无切换，即使 cache_read 跌 90% 也不降级。
    let t2 = actor.submit_turn(TurnRequest::new("t2")).await.expect("t2");
    assert!(t2.cache_downgrades.is_empty());
    assert!(t2.warnings.is_empty());

    // Turn 3：跨模型借调 claude/fable（走路径 B），也不降级。
    let cross_sel = ModelSelector {
        tier: None,
        explicit_model: Some("claude/fable".into()),
        thinking: Some(ThinkingLevel::Medium),
        duration: OverrideDuration::Turn,
    };
    let t3 = actor
        .submit_turn(TurnRequest::new("t3").with_override(cross_sel))
        .await
        .expect("t3");
    assert_eq!(
        t3.override_outcomes[0].routing_mode,
        RoutingMode::ShadowConsultAndInject
    );
    assert!(t3.cache_downgrades.is_empty());

    // Turn 4：之后对 claude/opus 做同模型切思考仍走路径 A (InPlace)。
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

    // 冷启动前 cache_read = 0，切思考后仍为 0，不得误判降级。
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
    let t1 = actor
        .submit_turn(TurnRequest::new("t1").with_override(switch_sel.clone()))
        .await
        .expect("t1");
    assert_eq!(t1.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert!(t1.cache_downgrades.is_empty());
    assert!(t1.warnings.is_empty());

    let t2 = actor
        .submit_turn(TurnRequest::new("t2").with_override(switch_sel))
        .await
        .expect("t2");
    assert_eq!(t2.override_outcomes[0].routing_mode, RoutingMode::InPlace);

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cache_guard_backend_declared_false_is_not_monitored() {
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = false;
    let backend = Arc::new(FakeBackend::new(caps));
    let tools = Arc::new(FakeToolRunner::new());

    // 小窗口（< 4k）下即使原位切换，由于后端已声明 lossless_thinking_switch = false，也不参与监控与告警。
    let cfg = SessionActorConfig::new(
        SessionId("sess-declared-false".into()),
        HarnessFeatures::ultra_saver(),
        test_router_config(Tier::High),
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

    // 同时发出持久事件 backend.capability_downgraded 与瞬时 server.warning。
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
async fn cache_guard_persists_across_sessions_and_routes_new_session_to_path_b() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    let store = Arc::new(FileCapabilityDowngradeStore::new(&store_path));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    // 会话 1：触发 claude/opus 降级并落盘到临时目录状态文件。
    let (backend1, mut cfg1) = lossless_backend_with_opus_baseline();
    cfg1 = cfg1.with_downgrade_store(
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    backend1.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("dropped", 4_000),
    ]);
    let actor1 = SessionActorHandle::spawn(cfg1, backend1, Arc::new(FakeToolRunner::new()))
        .expect("spawn 1");
    let _ = actor1.submit_turn(TurnRequest::new("t1")).await.expect("t1");
    let t2 = actor1
        .submit_turn(TurnRequest::new("t2").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("t2");
    assert_eq!(t2.cache_downgrades.len(), 1);
    assert!(store_path.exists());
    actor1.shutdown().await.expect("shutdown 1");

    // 会话 2：全新 Actor 从同一文件加载，claude/opus 同模型切思考直接走路径 B！
    let (backend2, mut cfg2) = lossless_backend_with_opus_baseline();
    cfg2 = cfg2.with_downgrade_store(
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    backend2.push_script(FakeStepScript::text_with_cache_read("path b", 4_000));
    let actor2 = SessionActorHandle::spawn(cfg2, backend2, Arc::new(FakeToolRunner::new()))
        .expect("spawn 2");
    let s2_turn = actor2
        .submit_turn(TurnRequest::new("new session").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("s2 turn");
    assert_eq!(
        s2_turn.override_outcomes[0].routing_mode,
        RoutingMode::ShadowConsultAndInject
    );
    actor2.shutdown().await.expect("shutdown 2");
}

#[test]
fn cache_guard_invalidates_and_prunes_on_capability_table_version_change() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    let store = Arc::new(FileCapabilityDowngradeStore::new(&store_path));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let claude = ProviderId("claude".into());

    // 在能力表版本 v1 下写入降级。
    let mut g_v1 = CacheInvalidationGuard::with_store(
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    g_v1.observe_usage(&claude, "opus", 10_000);
    g_v1.arm_in_place_thinking_switch(&claude, "opus", true);
    assert!(g_v1.observe_usage(&claude, "opus", 3_000).is_some());

    // 能力表升级至 v2 后重新加载：v1 降级自动失效（视为不存在）。
    let mut g_v2 = CacheInvalidationGuard::with_store(
        "v2",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    assert!(g_v2.effective_lossless_thinking_switch(&claude, "opus", true));

    // v2 下触发一次新的写入（例如 haiku 降级），应顺带从磁盘清除旧的 v1 条目。
    g_v2.observe_usage(&claude, "haiku", 8_000);
    g_v2.arm_in_place_thinking_switch(&claude, "haiku", true);
    assert!(g_v2.observe_usage(&claude, "haiku", 2_000).is_some());

    let raw = store.read_raw_entries().expect("read raw");
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].model_id, "haiku");
    assert_eq!(raw[0].capability_table_version, "v2");
}

#[test]
fn cache_guard_expires_after_7_days_and_prunes_on_next_write() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    let store = Arc::new(FileCapabilityDowngradeStore::new(&store_path));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let claude = ProviderId("claude".into());

    let mut g1 = CacheInvalidationGuard::with_store(
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    g1.observe_usage(&claude, "opus", 10_000);
    g1.arm_in_place_thinking_switch(&claude, "opus", true);
    assert!(g1.observe_usage(&claude, "opus", 4_000).is_some());

    // 第 6 天仍有效。
    clock.advance_days(6);
    let g_day6 = CacheInvalidationGuard::with_store(
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    assert!(!g_day6.effective_lossless_thinking_switch(&claude, "opus", true));

    // 超过 7 天（第 7 天 + 1 秒）后失效，加载视为无降级。
    clock.advance_days(1);
    clock.advance_ms(1_000);
    let mut g_day7 = CacheInvalidationGuard::with_store(
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    assert!(g_day7.effective_lossless_thinking_switch(&claude, "opus", true));

    // 下次写入 haiku 时，已过期的 opus 条目应从磁盘文件中清除。
    g_day7.observe_usage(&claude, "haiku", 10_000);
    g_day7.arm_in_place_thinking_switch(&claude, "haiku", true);
    assert!(g_day7.observe_usage(&claude, "haiku", 2_000).is_some());

    let raw = store.read_raw_entries().expect("read raw");
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].model_id, "haiku");
}

#[tokio::test]
async fn cache_guard_manual_clear_channel_and_clear_all_restore_path_a() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    let store = Arc::new(FileCapabilityDowngradeStore::new(&store_path));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let claude = ProviderId("claude".into());

    // 先写入 opus 与 haiku 两条降级记录。
    store
        .upsert(
            DowngradeRecord {
                provider_id: claude.clone(),
                model_id: "opus".into(),
                capability_table_version: "v1".into(),
                capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
                downgraded_at_ms: clock.now_ms(),
                expected_cache_read: 10_000,
                actual_cache_read: 3_000,
            },
            "v1",
            clock.now_ms(),
        )
        .expect("seed opus");
    store
        .upsert(
            DowngradeRecord {
                provider_id: claude.clone(),
                model_id: "haiku".into(),
                capability_table_version: "v1".into(),
                capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
                downgraded_at_ms: clock.now_ms(),
                expected_cache_read: 10_000,
                actual_cache_read: 3_000,
            },
            "v1",
            clock.now_ms(),
        )
        .expect("seed haiku");

    let (backend, mut cfg) = lossless_backend_with_opus_baseline();
    cfg = cfg.with_downgrade_store(
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    backend.push_script(FakeStepScript::text_with_cache_read("after clear", 10_000));
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new()))
        .expect("spawn");

    // 仅清除 claude/opus：opus 恢复路径 A，haiku 仍保持降级。
    actor
        .clear_capability_downgrade(claude.clone(), "opus")
        .await
        .expect("clear opus");

    let t = actor
        .submit_turn(TurnRequest::new("opus restored").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("turn");
    assert_eq!(t.override_outcomes[0].routing_mode, RoutingMode::InPlace);

    let reloaded_mid = CacheInvalidationGuard::with_store(
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    assert!(reloaded_mid.effective_lossless_thinking_switch(&claude, "opus", true));
    assert!(!reloaded_mid.effective_lossless_thinking_switch(&claude, "haiku", true));

    // 清空全部降级：haiku 也恢复。
    actor
        .clear_all_capability_downgrades()
        .await
        .expect("clear all");
    let reloaded_end = CacheInvalidationGuard::with_store(
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&store) as Arc<dyn CapabilityDowngradeStore>,
    );
    assert!(reloaded_end.effective_lossless_thinking_switch(&claude, "haiku", true));
    assert!(store.read_raw_entries().expect("raw").is_empty());

    actor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cache_guard_corrupted_store_file_falls_back_gracefully_with_warning() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    std::fs::create_dir_all(store_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&store_path, b"{broken json not valid!!!").expect("write corrupt");

    let store = Arc::new(FileCapabilityDowngradeStore::new(&store_path));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (backend, mut cfg) = lossless_backend_with_opus_baseline();
    cfg = cfg.with_downgrade_store(
        store as Arc<dyn CapabilityDowngradeStore>,
        "v1",
        clock as Arc<dyn Clock>,
    );

    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new()))
        .expect("spawn must not crash on corrupted file");
    let snap = actor.snapshot().await.expect("snapshot");
    assert!(snap.startup_warnings.iter().any(|w| matches!(
        w,
        EphemeralNotification::ServerWarning { code, .. }
            if code == CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE
    )));

    // 损坏时按无降级处理：同模型切思考走路径 A。
    let t = actor
        .submit_turn(TurnRequest::new("run").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("turn");
    assert_eq!(t.override_outcomes[0].routing_mode, RoutingMode::InPlace);

    actor.shutdown().await.expect("shutdown");
}

#[test]
fn cache_guard_atomic_write_failure_preserves_previous_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    let store = FileCapabilityDowngradeStore::new(&store_path);
    let claude = ProviderId("claude".into());

    store
        .upsert(
            DowngradeRecord {
                provider_id: claude.clone(),
                model_id: "opus".into(),
                capability_table_version: "v1".into(),
                capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
                downgraded_at_ms: 1_700_000_000_000,
                expected_cache_read: 10_000,
                actual_cache_read: 4_000,
            },
            "v1",
            1_700_000_000_000,
        )
        .expect("initial write");
    let original_bytes = std::fs::read(&store_path).expect("read initial bytes");

    // 模拟写入临时文件后、rename 之前发生故障（例如半途写入/断电/IO 错误）。
    let failing_store = FileCapabilityDowngradeStore::new(&store_path).with_before_rename_hook(
        Arc::new(|tmp_file| {
            // 故意破坏临时文件内容并报错，验证不会覆盖目标旧文件，且临时文件被清理。
            std::fs::write(tmp_file, b"{half-written")?;
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "simulated mid-write crash before rename",
            ))
        }),
    );

    let err = failing_store
        .upsert(
            DowngradeRecord {
                provider_id: claude,
                model_id: "haiku".into(),
                capability_table_version: "v1".into(),
                capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
                downgraded_at_ms: 1_700_000_001_000,
                expected_cache_read: 8_000,
                actual_cache_read: 2_000,
            },
            "v1",
            1_700_000_001_000,
        )
        .expect_err("simulated failure must fail upsert");
    assert_eq!(err.kind(), std::io::ErrorKind::Other);

    // 旧文件字节 100% 完好，且无残留临时文件。
    let after_bytes = std::fs::read(&store_path).expect("read after failed upsert");
    assert_eq!(after_bytes, original_bytes);
    let raw = store.read_raw_entries().expect("raw still valid");
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].model_id, "opus");

    let entries_in_dir: Vec<_> = std::fs::read_dir(store_path.parent().expect("parent"))
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries_in_dir, vec!["capability_downgrades.json".to_string()]);
}
