//! harness-runtime 契约测试（W05）。
//! Contract test suite for harness-runtime (W05).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_runtime::{
    default_capability_downgrades_path, evaluate_idle_squash_policy, CacheInvalidationGuard,
    CapabilityDowngradeStore, Clock, DowngradeRecord, FakeBackend, FakeStepScript, FakeToolRunner,
    FileCapabilityDowngradeStore, IdleSquashContext, ManualClock, ModelChannelKey, RoutingMode,
    RuntimeError, SessionActorConfig, SessionActorHandle, SessionActorState, SlumpGuard,
    SlumpSignal, SquashDecision, SquashSkipReason, TierRouter, TierRouterConfig, ToolExecResult,
    TurnRequest, CACHE_INVALIDATION_WARNING_CODE, CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE,
    CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE, CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH,
    RUN_FINISHED_REASON_EMPTY_RESPONSE, RUN_FINISHED_REASON_SUCCEEDED, SLUMP_HEADER,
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

fn spawn_actor<T: harness_runtime::ToolRunner>(
    baseline_tier: Tier,
    features: HarnessFeatures,
    backend: Arc<FakeBackend>,
    tools: Arc<T>,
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
    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), backend, tools);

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
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult {
            output: "exit code 1: cargo test failed".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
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
        .submit_turn(TurnRequest::new(
            "   
	 ",
        ))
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
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult {
            output: "anchor 2".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
        },
        ToolExecResult {
            output: "bash fail 1".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
        },
        ToolExecResult {
            output: "bash fail 2".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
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
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult::ok_readonly("file contents"),
        ToolExecResult {
            output: "anchor mismatch".into(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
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
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
        },
        ToolExecResult {
            output: "edit applied".into(),
            is_error: false,
            applied_file_changes: 1,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: None,
        },
        ToolExecResult {
            output: "anchor mismatch".into(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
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
    let _ = actor1
        .submit_turn(TurnRequest::new("t1"))
        .await
        .expect("t1");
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
        .submit_turn(
            TurnRequest::new("new session").with_override(ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::XHigh),
                duration: OverrideDuration::Turn,
            }),
        )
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
    let actor =
        SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).expect("spawn");

    // 仅清除 claude/opus：opus 恢复路径 A，haiku 仍保持降级。
    actor
        .clear_capability_downgrade(claude.clone(), "opus")
        .await
        .expect("clear opus");

    let t = actor
        .submit_turn(
            TurnRequest::new("opus restored").with_override(ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::XHigh),
                duration: OverrideDuration::Turn,
            }),
        )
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
    assert!(
        entries_in_dir
            .iter()
            .any(|f| f == "capability_downgrades.json"),
        "expected target file in {:?}",
        entries_in_dir
    );
    assert!(
        entries_in_dir
            .iter()
            .all(|f| f == "capability_downgrades.json" || f.ends_with(".lock")),
        "unexpected temp files remaining: {:?}",
        entries_in_dir
    );
}

struct BarrierToolRunner {
    started: Arc<Notify>,
    release: Arc<Notify>,
    result: Mutex<Option<ToolExecResult>>,
}

impl BarrierToolRunner {
    fn new(started: Arc<Notify>, release: Arc<Notify>, result: ToolExecResult) -> Self {
        Self {
            started,
            release,
            result: Mutex::new(Some(result)),
        }
    }
}

impl harness_runtime::ToolRunner for BarrierToolRunner {
    fn execute(
        &self,
        _call_id: CallId,
        name: String,
        _input: serde_json::Value,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecResult> + Send + 'static>> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let scripted = self.result.lock().expect("result lock").take();
        Box::pin(async move {
            started.notify_waiters();
            tokio::select! {
                _ = cancel.cancelled() => ToolExecResult::ok_readonly(format!("cancelled:{name}")),
                _ = release.notified() => scripted.unwrap_or_else(|| ToolExecResult::ok_readonly(format!("ok:{name}"))),
            }
        })
    }
}

struct DoneStream(bool);

impl futures_core::Stream for DoneStream {
    type Item = Result<harness_types::ModelEvent, ProviderError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.0 {
            std::task::Poll::Ready(None)
        } else {
            self.0 = true;
            std::task::Poll::Ready(Some(Ok(harness_types::ModelEvent::Finished {
                finish_reason: "stop".to_string(),
                native_finish_reason: None,
            })))
        }
    }
}

struct DropProbeBackend {
    started: Arc<Notify>,
    release: Arc<Notify>,
    dropped_count: Arc<std::sync::atomic::AtomicUsize>,
}

struct DropGuard(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl harness_runtime::RuntimeBackend for DropProbeBackend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities {
            lossless_thinking_switch: true,
            ..Default::default()
        }
    }

    fn run_step(
        &self,
        _request: harness_types::PreparedRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        std::pin::Pin<
                            Box<
                                dyn futures_core::Stream<
                                        Item = Result<harness_types::ModelEvent, ProviderError>,
                                    > + Send
                                    + 'static,
                            >,
                        >,
                        ProviderError,
                    >,
                > + Send
                + 'static,
        >,
    > {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let dropped = Arc::clone(&self.dropped_count);
        Box::pin(async move {
            let _guard = DropGuard(dropped);
            started.notify_waiters();
            release.notified().await;
            Ok(Box::pin(DoneStream(false))
                as std::pin::Pin<
                    Box<
                        dyn futures_core::Stream<
                                Item = Result<harness_types::ModelEvent, ProviderError>,
                            > + Send
                            + 'static,
                    >,
                >)
        })
    }
}

#[tokio::test]
async fn once_single_step_turn_emits_effort_changed_and_sets_run_finished_reverted_tier() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_script(FakeStepScript::text("single step on high"));
    let tools = Arc::new(FakeToolRunner::new());
    let handle = spawn_actor(Tier::Low, HarnessFeatures::default(), backend, tools);

    let outcome = handle
        .submit_turn(
            TurnRequest::new("once single step").with_override(ModelSelector {
                tier: Some(Tier::High),
                explicit_model: None,
                thinking: None,
                duration: OverrideDuration::Once,
            }),
        )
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
async fn tool_panic_fails_turn_reverts_tier_and_returns_actor_to_idle() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("c1".into()),
            "h.bash".into(),
            json!({"cmd": "panic"}),
        )]),
        FakeStepScript::text("recovered next turn"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_panic("simulated host tool panic");

    let handle = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        Arc::clone(&backend),
        tools,
    );

    let panicked = handle
        .submit_turn(TurnRequest::new("panic turn").with_override(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("actor stays alive after tool panic");

    assert_eq!(panicked.status, RunStatus::Failed);
    assert!(panicked.error.as_deref().unwrap_or("").contains("panicked"));
    assert!(panicked.reverted_to_baseline);
    assert_eq!(panicked.post_turn_target.tier, Tier::Low);

    let snap = handle.snapshot().await.expect("snapshot");
    assert_eq!(snap.state, SessionActorState::Idle);
    assert_eq!(snap.active.tier, Tier::Low);

    let next = handle
        .submit_turn(TurnRequest::new("after panic"))
        .await
        .expect("subsequent turn ok");
    assert_eq!(next.status, RunStatus::Succeeded);
    assert_eq!(next.assistant_text, "recovered next turn");
}

#[tokio::test]
async fn set_effort_once_during_waiting_gate_applies_to_next_step_and_is_not_eaten() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId("c1".into()),
            "h.read".into(),
            json!({"path": "a.rs"}),
        )]),
        FakeStepScript::text("step 2 on high"),
    ]);

    let gate_started = Arc::new(Notify::new());
    let gate_release = Arc::new(Notify::new());
    let tools = Arc::new(BarrierToolRunner::new(
        Arc::clone(&gate_started),
        Arc::clone(&gate_release),
        ToolExecResult::ok_readonly("read ok"),
    ));

    let handle = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        Arc::clone(&backend),
        tools,
    );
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
        FakeStepScript::text("turn1")
            .with_barriers(Arc::clone(&turn1_started), Arc::clone(&turn1_release)),
        FakeStepScript::text("turn2"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    let handle = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        Arc::clone(&backend),
        tools,
    );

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
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecResult> + Send + 'static>>
            {
                let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if idx < 2 {
                        ToolExecResult {
                            output: "bash fail".into(),
                            is_error: true,
                            applied_file_changes: 0,
                            tracked_op_succeeded: false,
                            squash_requested: false,
                            preflight_status: None,
                            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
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
        let features = HarnessFeatures {
            enable_anti_slump: true,
            ..Default::default()
        };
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
        assert_eq!(
            mid.active.tier,
            Tier::Med,
            "active slump override must remain Med until Idle"
        );

        gate_release.notify_one();
        let outcome = t.await.expect("join").expect("turn ok");
        assert_eq!(outcome.baseline_target.tier, Tier::High);
        assert_eq!(outcome.post_turn_target.tier, Tier::High);
        assert!(outcome.reverted_to_baseline);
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
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecResult> + Send + 'static>>
            {
                let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    if idx < 2 {
                        ToolExecResult {
                            output: "bash fail".into(),
                            is_error: true,
                            applied_file_changes: 0,
                            tracked_op_succeeded: false,
                            squash_requested: false,
                            preflight_status: None,
                            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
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
        let features = HarnessFeatures {
            enable_anti_slump: true,
            ..Default::default()
        };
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
        assert!(
            !outcome.reverted_to_baseline,
            "active == baseline must not report revert"
        );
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
async fn cache_guard_multi_frame_usage_pinned_cross_turn_and_shadow_compaction_protection() {
    let caps = RequestCapabilities {
        lossless_thinking_switch: true,
        ..Default::default()
    };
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
            Ok(harness_types::ModelEvent::TextDelta {
                text: "warmed".into(),
            }),
            Ok(harness_types::ModelEvent::Finished {
                finish_reason: "stop".into(),
                native_finish_reason: None,
            }),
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
            Ok(harness_types::ModelEvent::TextDelta {
                text: "still cached".into(),
            }),
            Ok(harness_types::ModelEvent::Finished {
                finish_reason: "stop".into(),
                native_finish_reason: None,
            }),
        ]),
        FakeStepScript::text_with_cache_read("pinned dropped", 2_000),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    let handle = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        Arc::clone(&backend),
        tools,
    );

    let o1 = handle
        .submit_turn(TurnRequest::new("t1"))
        .await
        .expect("o1");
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

    // 回合外应用 Pinned 切思考，下一回合 cache_read 暴跌应能跨越 Turn 边界捕获降级
    handle
        .set_effort(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::High),
            duration: OverrideDuration::Pinned,
        })
        .await
        .expect("set pinned");
    let o3 = handle
        .submit_turn(TurnRequest::new("t3"))
        .await
        .expect("o3");
    assert_eq!(o3.cache_downgrades.len(), 1);

    // ShadowConsultAndInject 与 notify_context_compacted 不误降级
    let backend2 = Arc::new(FakeBackend::new(RequestCapabilities {
        lossless_thinking_switch: true,
        ..Default::default()
    }));
    backend2.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("post-compact", 500),
        FakeStepScript::text_with_cache_read("re-warmed", 10_000),
        FakeStepScript::text_with_cache_read("shadow low", 100),
    ]);
    let tools2 = Arc::new(FakeToolRunner::new());
    let cfg = SessionActorConfig::new(
        SessionId("sess-shadow-compact".into()),
        HarnessFeatures::default(),
        test_router_config(Tier::Low),
    )
    .with_estimated_window_tokens(50_000);
    let handle2 = SessionActorHandle::spawn(cfg, backend2, tools2).expect("spawn2");

    assert!(handle2
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("warm")
        .cache_downgrades
        .is_empty());
    handle2
        .set_effort(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::Medium),
            duration: OverrideDuration::Pinned,
        })
        .await
        .expect("pinned switch");
    handle2
        .notify_context_compacted()
        .await
        .expect("notify compacted");
    assert!(handle2
        .submit_turn(TurnRequest::new("after compact"))
        .await
        .expect("after compact")
        .cache_downgrades
        .is_empty());

    assert!(handle2
        .submit_turn(TurnRequest::new("rewarm"))
        .await
        .expect("rewarm")
        .cache_downgrades
        .is_empty());
    let shadow_turn = handle2
        .submit_turn(TurnRequest::new("shadow").with_override(ModelSelector {
            tier: Some(Tier::High),
            explicit_model: None,
            thinking: Some(ThinkingLevel::High),
            duration: OverrideDuration::Once,
        }))
        .await
        .expect("shadow");
    assert_eq!(
        shadow_turn.override_outcomes[0].routing_mode,
        RoutingMode::ShadowConsultAndInject
    );
    assert!(shadow_turn.cache_downgrades.is_empty());
}

#[test]
fn cache_guard_concurrent_store_writes_preserve_all_entries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());

    std::thread::scope(|s| {
        for idx in 0..8 {
            let path = store_path.clone();
            s.spawn(move || {
                let st = FileCapabilityDowngradeStore::new(&path);
                st.upsert(
                    DowngradeRecord {
                        provider_id: ProviderId(format!("prov-{}", idx % 2)),
                        model_id: format!("model-{idx}"),
                        capability_table_version: "v1".into(),
                        capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
                        downgraded_at_ms: 1_700_000_000_000 + idx as i64,
                        expected_cache_read: 10_000,
                        actual_cache_read: 2_000,
                    },
                    "v1",
                    1_700_000_000_100,
                )
                .expect("concurrent upsert must succeed");
            });
        }
    });

    let store = FileCapabilityDowngradeStore::new(&store_path);
    let loaded = store.load("v1", 1_700_000_000_200);
    assert!(loaded.warnings.is_empty());
    assert_eq!(
        loaded.entries.len(),
        8,
        "all 8 concurrent entries must survive"
    );
}

#[tokio::test]
async fn slump_guard_compact2_run_code_resets_only_when_tracked_op_succeeded() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("t1-1".into()), "run_code".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("t1-2".into()), "run_code".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("t1-3".into()), "run_code".into(), json!({}))]),
        FakeStepScript::text("t1 done"),
        FakeStepScript::tool_calls(vec![(CallId("t2-1".into()), "run_code".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("t2-2".into()), "run_code".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("t2-3".into()), "run_code".into(), json!({}))]),
        FakeStepScript::text("t2 done"),
    ]);

    let fail_sig = || ToolExecResult {
        output: "run_code bash failed".into(),
        is_error: true,
        applied_file_changes: 0,
        tracked_op_succeeded: false,
        squash_requested: false,
        preflight_status: None,
        slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
    };
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_results([
        fail_sig(),
        ToolExecResult::ok_readonly("run_code readonly ok"),
        fail_sig(),
        fail_sig(),
        ToolExecResult::ok_readonly("run_code edited ok").with_tracked_op_succeeded(true),
        fail_sig(),
    ]);

    let features = HarnessFeatures {
        enable_anti_slump: true,
        tool_surface_mode: harness_types::ToolSurfaceMode::Compact2,
        ..Default::default()
    };
    let handle = spawn_actor(Tier::Low, features, backend, tools);

    let o1 = handle
        .submit_turn(TurnRequest::new("t1"))
        .await
        .expect("o1");
    assert_eq!(o1.slump_escalations.len(), 1);
    assert_eq!(o1.post_turn_target.tier, Tier::Low);

    let o2 = handle
        .submit_turn(TurnRequest::new("t2"))
        .await
        .expect("o2");
    assert!(
        o2.slump_escalations.is_empty(),
        "tracked run_code success should reset slump counter"
    );
}

#[tokio::test]
async fn queue_capacity_limit_and_shutdown_or_drop_reject_pending_and_abort_inflight() {
    {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(DropProbeBackend {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            dropped_count: Arc::clone(&dropped),
        });
        let tools = Arc::new(FakeToolRunner::new());
        let cfg = SessionActorConfig::new(
            SessionId("sess-qfull".into()),
            HarnessFeatures::default(),
            test_router_config(Tier::Low),
        )
        .with_max_pending_turns(2);
        let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

        let h1 = handle.clone();
        let t1 = tokio::spawn(async move { h1.submit_turn(TurnRequest::new("active")).await });
        started.notified().await;

        let h2 = handle.clone();
        let t2 = tokio::spawn(async move { h2.submit_turn(TurnRequest::new("q1")).await });
        let h3 = handle.clone();
        let t3 = tokio::spawn(async move { h3.submit_turn(TurnRequest::new("q2")).await });
        while handle.snapshot().await.expect("snap").pending_turns < 2 {
            tokio::task::yield_now().await;
        }

        let overflow = handle.submit_turn(TurnRequest::new("q3")).await;
        assert_eq!(overflow, Err(RuntimeError::QueueFull { capacity: 2 }));

        handle.shutdown().await.expect("shutdown");
        assert_eq!(t1.await.expect("j1"), Err(RuntimeError::ActorClosed));
        assert_eq!(t2.await.expect("j2"), Err(RuntimeError::ActorClosed));
        assert_eq!(t3.await.expect("j3"), Err(RuntimeError::ActorClosed));
        tokio::task::yield_now().await;
        assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(DropProbeBackend {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            dropped_count: Arc::clone(&dropped),
        });
        let tools = Arc::new(FakeToolRunner::new());
        let cfg = SessionActorConfig::new(
            SessionId("sess-drop".into()),
            HarnessFeatures::default(),
            test_router_config(Tier::Low),
        );
        let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

        let rx1 = handle
            .submit_turn_channel(TurnRequest::new("active"))
            .await
            .expect("submit1");
        started.notified().await;

        let rx2 = handle
            .submit_turn_channel(TurnRequest::new("queued"))
            .await
            .expect("submit2");
        while handle.snapshot().await.expect("snap").pending_turns < 1 {
            tokio::task::yield_now().await;
        }

        // 释放唯一的句柄，使 Actor 通道关闭，验证其立即中止在飞任务并拒绝全部排队回合。
        drop(handle);
        assert_eq!(rx1.await.expect("r1"), Err(RuntimeError::ActorClosed));
        assert_eq!(rx2.await.expect("r2"), Err(RuntimeError::ActorClosed));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn consecutive_queued_empty_inputs_do_not_recurse_and_run_finished_tracks_pending_ids() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    let s1 = Arc::new(Notify::new());
    let r1 = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("t1").with_barriers(Arc::clone(&s1), Arc::clone(&r1)),
        FakeStepScript::text("valid-final"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    let cfg = SessionActorConfig::new(
        SessionId("sess-empty-drain".into()),
        HarnessFeatures::default(),
        test_router_config(Tier::Low),
    )
    .with_max_pending_turns(300);
    let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    let h1 = handle.clone();
    let t1 = tokio::spawn(async move { h1.submit_turn(TurnRequest::new("first")).await });
    s1.notified().await;

    let mut empty_futs = Vec::new();
    for _ in 0..200 {
        let he = handle.clone();
        empty_futs.push(tokio::spawn(async move {
            he.submit_turn(TurnRequest::new("   ")).await
        }));
    }
    while handle.snapshot().await.expect("snap").pending_turns < 200 {
        tokio::task::yield_now().await;
    }

    let hv = handle.clone();
    let tv = tokio::spawn(async move { hv.submit_turn(TurnRequest::new("valid")).await });
    while handle.snapshot().await.expect("snap").pending_turns < 201 {
        tokio::task::yield_now().await;
    }

    r1.notify_one();
    let o1 = t1.await.expect("j1").expect("o1 ok");
    let finished_pending = o1
        .events
        .iter()
        .find_map(|ev| match ev {
            PersistentEvent::RunFinished {
                pending_input_ids, ..
            } => Some(pending_input_ids.clone()),
            _ => None,
        })
        .expect("RunFinished event");
    assert_eq!(finished_pending.len(), 201);

    for f in empty_futs {
        assert_eq!(f.await.expect("je"), Err(RuntimeError::EmptyTurnInput));
    }
    let ov = tv.await.expect("jv").expect("valid turn ok");
    assert_eq!(ov.assistant_text, "valid-final");
}

#[tokio::test]
async fn corrupted_store_startup_warning_surfaces_on_first_turn_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    std::fs::create_dir_all(store_path.parent().expect("parent")).expect("mkdir");
    std::fs::write(&store_path, b"{corrupted json!!!").expect("write corrupt");

    let store: Arc<dyn CapabilityDowngradeStore> =
        Arc::new(FileCapabilityDowngradeStore::new(&store_path));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(1_700_000_000_000));
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([FakeStepScript::text("t1"), FakeStepScript::text("t2")]);
    let tools = Arc::new(FakeToolRunner::new());

    let cfg = SessionActorConfig::new(
        SessionId("sess-warn".into()),
        HarnessFeatures::default(),
        test_router_config(Tier::Low),
    )
    .with_downgrade_store(store, "v1", clock);
    let handle = SessionActorHandle::spawn(cfg, backend, tools).expect("spawn");

    let o1 = handle
        .submit_turn(TurnRequest::new("t1"))
        .await
        .expect("o1");
    assert!(o1.warnings.iter().any(|w| matches!(
        w,
        EphemeralNotification::ServerWarning { code, .. }
            if code == CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE
    )));

    let o2 = handle
        .submit_turn(TurnRequest::new("t2"))
        .await
        .expect("o2");
    assert!(!o2.warnings.iter().any(|w| matches!(
        w,
        EphemeralNotification::ServerWarning { code, .. }
            if code == CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE
    )));
}

#[tokio::test]
async fn squash_policy_and_slump_shadow_consult_contract() {
    let squash_caps = harness_runtime::RuntimeBackend::capabilities(&FakeBackend::default());
    let dec = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::default(),
        capabilities: squash_caps,
        has_tx_start_checkpoint: false,
        applied_file_changes: 0,
        explicit_squash_requested: true,
        preflight_status: None,
    });
    assert!(matches!(
        dec,
        SquashDecision::Skip {
            reason: SquashSkipReason::NoTxStartCheckpoint,
            ..
        }
    ));

    let backend_fail = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend_fail.push_script(FakeStepScript::error(ProviderError::Transport {
        message: "net down".into(),
        retryable: true,
    }));
    let tools_fail = Arc::new(FakeToolRunner::new());
    let handle_fail = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        backend_fail,
        tools_fail,
    );
    let failed_outcome = handle_fail
        .submit_turn(TurnRequest::new("err"))
        .await
        .expect("failed turn outcome");
    assert_eq!(failed_outcome.status, RunStatus::Failed);
    assert!(matches!(
        failed_outcome.squash_decision,
        SquashDecision::Skip {
            reason: SquashSkipReason::TurnNotSucceeded,
            rejection: None,
            ..
        }
    ));
    assert!(!failed_outcome
        .rejections
        .iter()
        .any(|r| r.code == RejectionCode::ReadonlyTxNoAutoSquash));

    let backend_shadow = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend_shadow.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("s1".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("s2".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::text("resolved after shadow slump"),
    ]);
    let tools_shadow = Arc::new(FakeToolRunner::new());
    let fail = || ToolExecResult {
        output: "fail".into(),
        is_error: true,
        applied_file_changes: 0,
        tracked_op_succeeded: false,
        squash_requested: false,
        preflight_status: None,
        slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
    };
    tools_shadow.push_results([fail(), fail()]);

    let cfg = SessionActorConfig::new(
        SessionId("sess-slump-shadow".into()),
        HarnessFeatures {
            enable_anti_slump: true,
            ..Default::default()
        },
        test_router_config(Tier::Low),
    )
    .with_estimated_window_tokens(50_000);
    let handle_shadow =
        SessionActorHandle::spawn(cfg, backend_shadow, tools_shadow).expect("spawn");
    let outcome_shadow = handle_shadow
        .submit_turn(TurnRequest::new("slump shadow"))
        .await
        .expect("ok");
    assert_eq!(outcome_shadow.slump_escalations.len(), 1);
    assert_eq!(outcome_shadow.override_outcomes.len(), 1);
    assert_eq!(
        outcome_shadow.override_outcomes[0].routing_mode,
        RoutingMode::ShadowConsultAndInject
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cache_guard_held_lock_times_out_with_persist_warning_and_actor_handles_cancel() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store_path = default_capability_downgrades_path(tmp.path());
    let file_store = Arc::new(
        FileCapabilityDowngradeStore::new(&store_path)
            .with_lock_timeout(Duration::from_millis(250)),
    );
    let lock_path = file_store.lock_path();
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    let mut caps = RequestCapabilities::default();
    caps.lossless_thinking_switch = true;
    let backend = Arc::new(FakeBackend::new(caps.clone()));
    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("drop1", 2_000),
    ]);

    let mut cfg = SessionActorConfig::new(
        SessionId("sess-lock-timeout".into()),
        HarnessFeatures::default(),
        test_router_config(Tier::Low),
    )
    .with_downgrade_store(
        Arc::clone(&file_store) as Arc<dyn CapabilityDowngradeStore>,
        "v1",
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    cfg.router_config.baseline_tier = Tier::High;
    let handle =
        SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).expect("spawn");

    // Turn 1 建立 10_000 基线（未持锁）。
    assert!(handle
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("warm ok")
        .cache_downgrades
        .is_empty());

    // 长期持有旁路文件锁，模拟另一进程持锁未放。
    let held_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock");
    held_lock.lock().expect("hold OS lock");

    let rx2 = handle
        .submit_turn_channel(TurnRequest::new("drop").with_override(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::XHigh),
            duration: OverrideDuration::Turn,
        }))
        .await
        .expect("submit2");

    // 等到进入 PersistingDowngrade（spawn_blocking 正在轮询 250ms 锁超时），验证单线程 Tokio 下 cancel 仍立即响应。
    tokio::time::sleep(Duration::from_millis(30)).await;
    let t0 = std::time::Instant::now();
    let cancelled = handle.cancel_active_turn().await.expect("cancel returns");
    let cancel_elapsed = t0.elapsed();
    assert!(
        cancelled,
        "active turn should accept cancel during PersistingDowngrade"
    );
    assert!(
        cancel_elapsed < Duration::from_millis(120),
        "cancel_active_turn must not be blocked by file lock wait: {:?}",
        cancel_elapsed
    );

    let o2 = rx2.await.expect("recv2").expect("outcome2");
    assert_eq!(o2.status, RunStatus::Cancelled);
    assert!(
        o2.warnings.iter().any(|w| matches!(
            w,
            EphemeralNotification::ServerWarning { code, .. }
                if code == CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE
        )),
        "expected persist timeout warning on cancelled turn: {:?}",
        o2.warnings
    );

    drop(held_lock);
    handle.shutdown().await.expect("shutdown");

    // 同步/非取消场景超时同样返回持久化失败告警且不阻塞回合完成。
    let backend2 = Arc::new(FakeBackend::new(caps));
    backend2.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("drop2", 2_000),
    ]);
    let mut cfg2 = SessionActorConfig::new(
        SessionId("sess-lock-timeout-2".into()),
        HarnessFeatures::default(),
        test_router_config(Tier::Low),
    )
    .with_downgrade_store(
        Arc::clone(&file_store) as Arc<dyn CapabilityDowngradeStore>,
        "v1",
        clock as Arc<dyn Clock>,
    );
    cfg2.router_config.baseline_tier = Tier::High;
    let handle2 =
        SessionActorHandle::spawn(cfg2, backend2, Arc::new(FakeToolRunner::new())).expect("spawn2");
    assert!(handle2
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("warm2")
        .cache_downgrades
        .is_empty());

    let held_lock2 = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lock2");
    held_lock2.lock().expect("hold lock2");

    let o3 = handle2
        .submit_turn(
            TurnRequest::new("drop-succeed").with_override(ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::XHigh),
                duration: OverrideDuration::Turn,
            }),
        )
        .await
        .expect("turn succeeds despite persist timeout");
    assert_eq!(o3.status, RunStatus::Succeeded);
    assert!(o3.warnings.iter().any(|w| matches!(
        w,
        EphemeralNotification::ServerWarning { code, .. }
            if code == CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE
    )));
    assert_eq!(o3.cache_downgrades.len(), 1);
    drop(held_lock2);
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
        let handle = spawn_actor(
            Tier::Low,
            HarnessFeatures::default(),
            Arc::clone(&backend),
            Arc::new(FakeToolRunner::new()),
        );

        let rx1 = handle
            .submit_turn_channel(TurnRequest::new("t1"))
            .await
            .expect("s1");
        s1.notified().await;

        let rx2 = handle
            .submit_turn_channel(TurnRequest::new("t2"))
            .await
            .expect("s2");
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
        let handle = spawn_actor(
            Tier::Low,
            HarnessFeatures::default(),
            Arc::clone(&backend),
            Arc::new(FakeToolRunner::new()),
        );

        let rx1 = handle
            .submit_turn_channel(TurnRequest::new("t1"))
            .await
            .expect("s1");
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
        let rx3 = handle
            .submit_turn_channel(TurnRequest::new("t3"))
            .await
            .expect("s3");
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
        assert!(
            matches!(err, RuntimeError::EffortOverrideConflict { .. }),
            "got {:?}",
            err
        );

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
    let handle = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        Arc::clone(&backend),
        Arc::new(FakeToolRunner::new()),
    );

    let outcome = handle
        .submit_turn(
            TurnRequest::new("once then pinned").with_override(ModelSelector {
                tier: Some(Tier::High),
                explicit_model: None,
                thinking: None,
                duration: OverrideDuration::Once,
            }),
        )
        .await
        .expect("turn ok");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(
        outcome.reverted_to_baseline,
        "step 1 Once revert occurred mid-turn"
    );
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
async fn set_effort_once_during_ending_step_does_not_pollute_current_turn_and_applies_next_request()
{
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    let s1 = Arc::new(Notify::new());
    let r1 = Arc::new(Notify::new());
    backend.push_scripts([
        FakeStepScript::text("t1 ends directly").with_barriers(Arc::clone(&s1), Arc::clone(&r1)),
        FakeStepScript::text("t2 uses Once"),
        FakeStepScript::text("t3 back on low"),
    ]);
    let handle = spawn_actor(
        Tier::Low,
        HarnessFeatures::default(),
        Arc::clone(&backend),
        Arc::new(FakeToolRunner::new()),
    );

    let rx1 = handle
        .submit_turn_channel(TurnRequest::new("t1"))
        .await
        .expect("s1");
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
        !o1.events
            .iter()
            .any(|ev| matches!(ev, PersistentEvent::EffortChanged { .. })),
        "unexecuted Once must not pollute ending turn: {:?}",
        o1.events
    );

    // 下一次实际发出的模型请求（T2）消费该 Once 并正确归还。
    let o2 = handle
        .submit_turn(TurnRequest::new("t2"))
        .await
        .expect("o2");
    assert_eq!(o2.effective_target.tier, Tier::High);
    assert!(o2.reverted_to_baseline);
    assert_eq!(o2.post_turn_target.tier, Tier::Low);

    let o3 = handle
        .submit_turn(TurnRequest::new("t3"))
        .await
        .expect("o3");
    assert_eq!(o3.effective_target.tier, Tier::Low);
    let reqs = backend.recorded_requests();
    assert_eq!(
        reqs.iter().map(|r| r.tier).collect::<Vec<_>>(),
        vec![Tier::Low, Tier::High, Tier::Low]
    );
}

#[test]
fn cache_guard_read_failure_on_upsert_aborts_write_and_preserves_old_file() {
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

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 独占打开（share_mode=0）使后续读取旧文件稳定报 PermissionDenied/共享冲突。
        let exclusive_guard = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&store_path)
            .expect("open exclusive handle");

        let err = store
            .upsert(
                DowngradeRecord {
                    provider_id: claude.clone(),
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
            .expect_err("read failure must abort upsert instead of wiping file");
        assert!(
            err.raw_os_error() == Some(32) || err.kind() == std::io::ErrorKind::PermissionDenied,
            "unexpected err: {:?}",
            err
        );
        drop(exclusive_guard);
    }

    let after_bytes = std::fs::read(&store_path).expect("read after aborted upsert");
    assert_eq!(
        after_bytes, original_bytes,
        "existing file bytes must be preserved intact"
    );
    let loaded = store.load("v1", 1_700_000_001_500);
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(loaded.entries[0].model_id, "opus");
}

#[tokio::test]
async fn shutdown_awaits_aborted_tasks_closes_queue_and_rejects_remaining_commands() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = Arc::new(DropProbeBackend {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        dropped_count: Arc::clone(&dropped),
    });
    let cfg = SessionActorConfig::new(
        SessionId("sess-shutdown-drain".into()),
        HarnessFeatures::default(),
        test_router_config(Tier::Low),
    );
    let handle =
        SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).expect("spawn");

    let rx1 = handle
        .submit_turn_channel(TurnRequest::new("active"))
        .await
        .expect("s1");
    started.notified().await;

    let rx2 = handle
        .submit_turn_channel(TurnRequest::new("queued"))
        .await
        .expect("s2");
    while handle.snapshot().await.expect("snap").pending_turns < 1 {
        tokio::task::yield_now().await;
    }

    // 关闭立即返回前必须已完成：abort 并等待在飞任务停止 + 关闭排空接收队列。
    handle.shutdown().await.expect("shutdown ok");
    assert_eq!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "in-flight background task must already be terminated before shutdown returns"
    );
    assert_eq!(rx1.await.expect("r1"), Err(RuntimeError::ActorClosed));
    assert_eq!(rx2.await.expect("r2"), Err(RuntimeError::ActorClosed));
    assert_eq!(
        handle.submit_turn(TurnRequest::new("after shutdown")).await,
        Err(RuntimeError::ActorClosed)
    );
}

// A deterministic slow disk: gates are outside the file lock, so independent
// spawn_blocking operations would overtake one another in the old implementation.
#[derive(Default)]
struct DiskGate {
    entered: Notify,
    released: Mutex<bool>,
    wake: std::sync::Condvar,
}
impl DiskGate {
    fn block(&self) {
        self.entered.notify_one();
        let guard = self.released.lock().expect("gate");
        let (guard, _) = self
            .wake
            .wait_timeout_while(guard, Duration::from_secs(20), |v| !*v)
            .expect("gate wait");
        assert!(*guard, "test did not release slow storage");
    }
    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("storage entered");
    }
    fn release(&self) {
        *self.released.lock().expect("gate") = true;
        self.wake.notify_all();
    }
}
struct SlowDisk {
    file: FileCapabilityDowngradeStore,
    load: Option<Arc<DiskGate>>,
    write: Option<Arc<DiskGate>>,
    clear: Option<Arc<DiskGate>>,
    operations: Mutex<Vec<&'static str>>,
}
impl SlowDisk {
    fn new(path: &std::path::Path) -> Self {
        Self {
            file: FileCapabilityDowngradeStore::new(path),
            load: None,
            write: None,
            clear: None,
            operations: Mutex::new(Vec::new()),
        }
    }
}
impl CapabilityDowngradeStore for SlowDisk {
    fn persistence_identity(&self) -> Option<String> {
        self.file.persistence_identity()
    }
    fn load(&self, version: &str, now: i64) -> harness_runtime::CapabilityDowngradeLoadResult {
        if let Some(gate) = &self.load {
            gate.block();
        }
        self.operations.lock().expect("operations").push("load");
        self.file.load(version, now)
    }
    fn upsert(&self, record: DowngradeRecord, version: &str, now: i64) -> std::io::Result<()> {
        if let Some(gate) = &self.write {
            gate.block();
        }
        self.operations.lock().expect("operations").push("write");
        self.file.upsert(record, version, now)
    }
    fn clear_channel(
        &self,
        provider: &ProviderId,
        model: &str,
        version: &str,
        now: i64,
    ) -> std::io::Result<()> {
        if let Some(gate) = &self.clear {
            gate.block();
        }
        self.operations
            .lock()
            .expect("operations")
            .push("clear_channel");
        self.file.clear_channel(provider, model, version, now)
    }
    fn clear_all(&self) -> std::io::Result<()> {
        if let Some(gate) = &self.clear {
            gate.block();
        }
        self.operations
            .lock()
            .expect("operations")
            .push("clear_all");
        self.file.clear_all()
    }
}
fn disk_actor(store: Arc<dyn CapabilityDowngradeStore>) -> SessionActorHandle {
    let (backend, cfg) = lossless_backend_with_opus_baseline();
    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("drop", 4_000),
    ]);
    SessionActorHandle::spawn(
        cfg.with_downgrade_store(store, "v1", Arc::new(ManualClock::new(1_700_000_000_000))),
        backend,
        Arc::new(FakeToolRunner::new()),
    )
    .expect("spawn disk actor")
}
fn disk_switch() -> TurnRequest {
    TurnRequest::new("switch").with_override(ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    })
}
async fn assert_restart_routing(path: &std::path::Path, expected: RoutingMode) {
    let actor = disk_actor(Arc::new(FileCapabilityDowngradeStore::new(path)));
    let result = actor
        .submit_turn(disk_switch())
        .await
        .expect("restart turn");
    assert_eq!(result.override_outcomes[0].routing_mode, expected);
    actor.shutdown().await.expect("restart shutdown");
}

#[tokio::test]
async fn slow_write_then_channel_or_global_clear_stays_cleared_after_restart() {
    for all in [false, true] {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("state.json");
        let gate = Arc::new(DiskGate::default());
        let mut disk = SlowDisk::new(&path);
        disk.write = Some(Arc::clone(&gate));
        let disk = Arc::new(disk);
        let actor = disk_actor(Arc::clone(&disk) as Arc<dyn CapabilityDowngradeStore>);
        actor
            .submit_turn(TurnRequest::new("warm"))
            .await
            .expect("warm");
        let turn = actor
            .submit_turn_channel(disk_switch())
            .await
            .expect("switch");
        gate.entered().await;
        let clear_actor = actor.clone();
        let clear = tokio::spawn(async move {
            if all {
                clear_actor.clear_all_capability_downgrades().await
            } else {
                clear_actor
                    .clear_capability_downgrade(ProviderId("claude".into()), "opus")
                    .await
            }
        });
        // Barrier: clear was processed while the old write was in-flight.
        tokio::task::yield_now().await;
        actor.snapshot().await.expect("barrier");
        assert!(!clear.is_finished(), "clear must not overtake a slow write");
        gate.release();
        clear.await.expect("clear task").expect("clear");
        turn.await.expect("turn reply").expect("turn");
        actor.shutdown().await.expect("shutdown");
        assert!(disk.file.read_raw_entries().expect("read").is_empty());
        assert_restart_routing(&path, RoutingMode::InPlace).await;
    }
}

#[tokio::test]
async fn slow_clear_then_new_downgrade_survives_restart() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("state.json");
    let gate = Arc::new(DiskGate::default());
    let mut disk = SlowDisk::new(&path);
    disk.clear = Some(Arc::clone(&gate));
    let disk = Arc::new(disk);
    let actor = disk_actor(Arc::clone(&disk) as Arc<dyn CapabilityDowngradeStore>);
    actor
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("warm");
    let h = actor.clone();
    let clear = tokio::spawn(async move { h.clear_all_capability_downgrades().await });
    gate.entered().await;
    let turn = actor
        .submit_turn_channel(disk_switch())
        .await
        .expect("switch");
    // Waiting for a storage reply must not block control commands.
    actor.snapshot().await.expect("responsive during clear");
    gate.release();
    clear.await.expect("clear task").expect("clear");
    assert_eq!(
        turn.await
            .expect("turn reply")
            .expect("turn")
            .cache_downgrades
            .len(),
        1
    );
    actor.shutdown().await.expect("shutdown");
    assert_eq!(disk.file.read_raw_entries().expect("read").len(), 1);
    assert_restart_routing(&path, RoutingMode::ShadowConsultAndInject).await;
}

#[tokio::test]
async fn successful_shutdown_joins_slow_clear_before_new_actor_writes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("state.json");
    let gate = Arc::new(DiskGate::default());
    let mut disk = SlowDisk::new(&path);
    disk.clear = Some(Arc::clone(&gate));
    let disk = Arc::new(disk);
    let actor = disk_actor(Arc::clone(&disk) as Arc<dyn CapabilityDowngradeStore>);
    actor
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("warm");
    actor.submit_turn(disk_switch()).await.expect("downgrade");
    let h = actor.clone();
    let clear = tokio::spawn(async move { h.clear_all_capability_downgrades().await });
    gate.entered().await;
    let h = actor.clone();
    let mut shutdown = tokio::spawn(async move { h.shutdown().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut shutdown)
            .await
            .is_err()
    );
    assert_eq!(actor.snapshot().await, Err(RuntimeError::ActorClosed));
    gate.release();
    clear
        .await
        .expect("clear task")
        .expect("in-flight clear completed");
    shutdown
        .await
        .expect("shutdown task")
        .expect("joined successfully");
    actor.shutdown().await.expect("idempotent success");
    let successor = disk_actor(Arc::new(FileCapabilityDowngradeStore::new(&path)));
    successor
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("new warm");
    successor
        .submit_turn(disk_switch())
        .await
        .expect("new write");
    successor.shutdown().await.expect("new shutdown");
    assert_eq!(
        *disk.operations.lock().expect("operations"),
        vec!["load", "write", "clear_all"]
    );
    assert_eq!(
        disk.file
            .read_raw_entries()
            .expect("new record survives old clear")
            .len(),
        1
    );
    assert_restart_routing(&path, RoutingMode::ShadowConsultAndInject).await;
}

#[tokio::test]
async fn shutdown_timeout_discards_queued_storage_and_same_path_successor_waits() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("state.json");
    let gate = Arc::new(DiskGate::default());
    let mut disk = SlowDisk::new(&path);
    disk.write = Some(Arc::clone(&gate));
    let disk = Arc::new(disk);
    let actor = disk_actor(Arc::clone(&disk) as Arc<dyn CapabilityDowngradeStore>);
    actor
        .submit_turn(TurnRequest::new("warm"))
        .await
        .expect("warm");
    let turn = actor
        .submit_turn_channel(disk_switch())
        .await
        .expect("switch");
    gate.entered().await;
    let h = actor.clone();
    let queued_clear = tokio::spawn(async move { h.clear_all_capability_downgrades().await });
    tokio::task::yield_now().await;
    actor.snapshot().await.expect("clear admitted");
    assert_eq!(
        actor.shutdown().await,
        Err(RuntimeError::ShutdownNotConverged)
    );
    assert_eq!(
        actor.shutdown().await,
        Err(RuntimeError::ShutdownNotConverged)
    );
    assert_eq!(
        actor.submit_turn(TurnRequest::new("closed")).await,
        Err(RuntimeError::ActorClosed)
    );
    assert_eq!(
        turn.await.expect("turn reply"),
        Err(RuntimeError::ActorClosed)
    );
    assert!(!path.exists(), "in-flight write is still gated");

    // Different File store instance, same path. New initialization cannot race
    // the predecessor's late write even though the predecessor reported timeout.
    let successor = disk_actor(Arc::new(FileCapabilityDowngradeStore::new(&path)));
    let mut snapshot = Box::pin(successor.snapshot());
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut snapshot)
            .await
            .is_err()
    );
    gate.release();
    tokio::time::timeout(Duration::from_secs(5), snapshot)
        .await
        .expect("successor started")
        .expect("snapshot");
    assert_eq!(
        queued_clear.await.expect("clear task"),
        Err(RuntimeError::ActorClosed)
    );
    assert_eq!(
        *disk.operations.lock().expect("operations"),
        vec!["load", "write"]
    );
    assert_eq!(disk.file.read_raw_entries().expect("late write").len(), 1);
    // Successor clears AFTER old I/O has ended. No late old write can resurrect it.
    successor
        .clear_all_capability_downgrades()
        .await
        .expect("new clear");
    successor.shutdown().await.expect("successful shutdown");
    assert!(disk
        .file
        .read_raw_entries()
        .expect("read after success")
        .is_empty());
    assert_restart_routing(&path, RoutingMode::InPlace).await;
}

#[tokio::test]
async fn initializing_shutdown_closes_admission_before_waiting_for_slow_load() {
    let temp = tempfile::tempdir().expect("tempdir");
    let gate = Arc::new(DiskGate::default());
    let path = temp.path().join("state.json");
    let mut disk = SlowDisk::new(&path);
    disk.load = Some(Arc::clone(&gate));
    let actor = disk_actor(Arc::new(disk));
    gate.entered().await;
    let pending = actor
        .submit_turn_channel(TurnRequest::new("buffered"))
        .await
        .expect("submit");
    let h = actor.clone();
    let shutdown = tokio::spawn(async move { h.shutdown().await });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .expect("early rejection")
            .expect("reply"),
        Err(RuntimeError::ActorClosed)
    );
    assert_eq!(actor.snapshot().await, Err(RuntimeError::ActorClosed));
    assert_eq!(
        shutdown.await.expect("shutdown task"),
        Err(RuntimeError::ShutdownNotConverged)
    );
    gate.release();
    // A successor's initialization is also a deterministic join barrier: do not
    // tear down this test runtime while the slow loader is still touching files.
    let successor = disk_actor(Arc::new(FileCapabilityDowngradeStore::new(&path)));
    successor.snapshot().await.expect("old loader fully exited");
    successor.shutdown().await.expect("successor shutdown");
}

#[tokio::test]
async fn initialization_flood_obeys_count_byte_and_zero_capacity_limits() {
    for (limit, budget, accepted) in [(2, 4096, 2), (64, 1024, 1), (0, 4096, 0), (64, 0, 0)] {
        let temp = tempfile::tempdir().expect("tempdir");
        let gate = Arc::new(DiskGate::default());
        let mut disk = SlowDisk::new(&temp.path().join("state.json"));
        disk.load = Some(Arc::clone(&gate));
        let (backend, cfg) = lossless_backend_with_opus_baseline();
        backend.push_scripts((0..accepted).map(|_| FakeStepScript::text("ok")));
        let cfg = cfg
            .with_max_pending_turns(limit)
            .with_initialization_byte_budget(budget)
            .with_downgrade_store(
                Arc::new(disk),
                "v1",
                Arc::new(ManualClock::new(1_700_000_000_000)),
            );
        let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new()))
            .expect("spawn");
        gate.entered().await;
        let mut pending = Vec::new();
        for _ in 0..accepted {
            pending.push(
                actor
                    .submit_turn_channel(TurnRequest::new("small"))
                    .await
                    .expect("small"),
            );
        }
        for _ in 0..100 {
            let result = actor.submit_turn(TurnRequest::new("x".repeat(8192))).await;
            assert_eq!(result, Err(RuntimeError::QueueFull { capacity: limit }));
        }
        if budget == 1024 {
            let mut spare = String::with_capacity(8192);
            spare.push('x');
            assert_eq!(
                actor.submit_turn(TurnRequest::new(spare)).await,
                Err(RuntimeError::QueueFull { capacity: limit })
            );
            let mut request = TurnRequest::new("small but owns a large empty vector");
            request.system_layers = Vec::with_capacity(8192);
            assert_eq!(
                actor.submit_turn(request).await,
                Err(RuntimeError::QueueFull { capacity: limit })
            );
            let selector = ModelSelector {
                tier: None,
                explicit_model: Some("x".repeat(8192)),
                thinking: None,
                duration: OverrideDuration::Turn,
            };
            assert_eq!(
                actor.set_effort(selector).await,
                Err(RuntimeError::QueueFull { capacity: limit })
            );
        }
        if limit == 2 {
            assert_eq!(
                actor.submit_turn(TurnRequest::new("small overflow")).await,
                Err(RuntimeError::QueueFull { capacity: limit })
            );
            assert_eq!(
                actor.snapshot().await,
                Err(RuntimeError::QueueFull { capacity: limit })
            );
        }
        gate.release();
        for reply in pending {
            reply.await.expect("reply").expect("accepted turn");
        }
        actor.shutdown().await.expect("shutdown");
    }
}
