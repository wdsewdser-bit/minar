//! D4 动态软闸门离线验收矩阵（路线图 §23.11、§24.3、§25.3）。
//! Offline acceptance matrix for D4 Dynamic Soft Gate (no real model calls).

use std::sync::Arc;

use harness_runtime::behavior_gate::{
    apply_hint_to_output, normalize_backend_event, verify_history_stability, ActionSignature,
    BehaviorGate, GateBackendKind, GatePhase, MessageBlockKind, NormalizedHistoryBlock,
    PreExecDecision, PrecheckContext, RuleId, ToolEventKind, BEHAVIOR_SOFT_REJECT_CODE,
    DEFAULT_GRACE_DURATION_MS, MICRO_HINT_MAX_PER_SESSION,
};
use std::sync::Mutex;
use harness_runtime::actor::{BoxFuture, ModelStream, RuntimeBackend};
use harness_runtime::{
    FakeBackend, FakeStepScript, FakeToolRunner, SessionActorConfig, SessionActorHandle,
    SlumpSignal, TierRouterConfig, ToolExecResult, TurnRequest,
};
use harness_types::{
    features::tool_surface_for_features, CallId, FeaturePreset, HarnessFeatures, HarnessFeaturesPatch,
    ProviderError, ProviderId, RequestCapabilities, PreparedRequest, SessionId, ThinkingLevel,
    Tier, TierBindingInfo, TierBindingTarget,
};
use tokio_util::sync::CancellationToken;
use serde_json::{json, Value};

fn soft_gate_on() -> HarnessFeatures {
    let mut f = HarnessFeatures::ultra_saver();
    f.soft_gate = true;
    f
}

/// 1. 首次命中、再次命中：首次工具正常执行并提示；再次软拒绝前无工具副作用。
#[test]
fn matrix_01_first_hit_warns_second_hit_soft_rejects_no_side_effect() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("read_file", "src/lib.rs");
    let mut tool_side_effects = 0usize;

    // 首次命中：Normal -> Warned，工具正常执行并附带简短提示
    let d1 = gate.evaluate_pre_exec(
        &features,
        "s1",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "请使用 h.grep(context_lines=4) 替代重复整段读取",
        Some("h.grep({ path, pattern, context_lines: 4 })".to_owned()),
        PrecheckContext::ok(1_000),
    );
    let hint = match d1 {
        PreExecDecision::Allow {
            consumed_retry_grant,
            pending_hint,
        } => {
            assert!(!consumed_retry_grant);
            tool_side_effects += 1;
            pending_hint.expect("first hit should emit hint")
        }
        other => panic!("unexpected decision: {other:?}"),
    };
    assert_eq!(hint.phase, GatePhase::Warned);
    let out1 = apply_hint_to_output(&features, r#"{"ok":true}"#, Some(&hint), false);
    let v1: Value = serde_json::from_str(&out1).expect("valid json");
    assert_eq!(v1["ok"], true);
    assert_eq!(v1["_harness_hint"]["rule"], "no_state_change_repeat");
    assert_eq!(tool_side_effects, 1);

    // 再次命中：Warned -> PendingRetry，顶层执行前返回 BehaviorSoftReject，无工具副作用
    let d2 = gate.evaluate_pre_exec(
        &features,
        "s1",
        RuleId::NoStateChangeRepeat,
        sig,
        true,
        "持续无状态变化重复调用，建议改用更高效组合",
        None,
        PrecheckContext::ok(2_000),
    );
    match d2 {
        PreExecDecision::BehaviorSoftReject(rej) => {
            assert_eq!(rej.code, BEHAVIOR_SOFT_REJECT_CODE);
            assert_eq!(rej.rule_id, RuleId::NoStateChangeRepeat);
            // 软拒绝前工具未执行，副作用计数不变
        }
        other => panic!("expected BehaviorSoftReject, got {other:?}"),
    }
    assert_eq!(tool_side_effects, 1);
    assert_eq!(
        gate.state("s1", &RuleId::NoStateChangeRepeat).unwrap().phase,
        GatePhase::PendingRetry
    );
}

/// 2. 同类调用合理重试：正常安全/参数校验后一次性消费许可，执行并进入 30 分钟宽限。
#[test]
fn matrix_02_retry_consumes_grant_atomically_and_enters_grace() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("bash_exec", "cargo test");

    // 1st -> Warned, 2nd -> PendingRetry
    let _ = gate.evaluate_pre_exec(
        &features,
        "s2",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(10_000),
    );
    let d2 = gate.evaluate_pre_exec(
        &features,
        "s2",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(11_000),
    );
    assert!(matches!(d2, PreExecDecision::BehaviorSoftReject(_)));

    // 模型按提示修正参数后重试同类逻辑操作（签名兼容匹配，不要求字节级一致）
    let refined_sig = ActionSignature::new("bash_exec", "cargo test --lib");
    let d3 = gate.evaluate_pre_exec(
        &features,
        "s2",
        RuleId::HighContextStall,
        refined_sig,
        true,
        "hint",
        None,
        PrecheckContext::ok(12_000),
    );
    assert_eq!(
        d3,
        PreExecDecision::Allow {
            consumed_retry_grant: true,
            pending_hint: None,
        }
    );
    let st = gate.state("s2", &RuleId::HighContextStall).unwrap();
    assert_eq!(st.phase, GatePhase::Grace);
    assert!(st.pending_retry.is_none());
    assert_eq!(st.grace_until_ms, Some(12_000 + DEFAULT_GRACE_DURATION_MS));
}

/// 3. 缺 rationale 后补参：缺参拒绝不提前消费许可，补齐后再评价 BehaviorGate。
#[test]
fn matrix_03_missing_rationale_does_not_consume_grant() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("edit_file", "src/main.rs");

    let _ = gate.evaluate_pre_exec(
        &features,
        "s3",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s3",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(2_000),
    );

    // 缺 rationale 的重试：被参数校验拦截，绝不提前消费许可
    let mut missing_rat = PrecheckContext::ok(3_000);
    missing_rat.params_and_rationale_ok = false;
    let d_missing = gate.evaluate_pre_exec(
        &features,
        "s3",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        missing_rat,
    );
    assert_eq!(d_missing, PreExecDecision::BlockedByParamsOrRationale);
    assert!(gate
        .state("s3", &RuleId::NoStateChangeRepeat)
        .unwrap()
        .pending_retry
        .is_some());

    // 补齐 rationale 后重试：一次性消费许可并进入 Grace
    let d_ok = gate.evaluate_pre_exec(
        &features,
        "s3",
        RuleId::NoStateChangeRepeat,
        sig,
        true,
        "hint",
        None,
        PrecheckContext::ok(4_000),
    );
    assert_eq!(
        d_ok,
        PreExecDecision::Allow {
            consumed_retry_grant: true,
            pending_hint: None,
        }
    );
    assert_eq!(
        gate.state("s3", &RuleId::NoStateChangeRepeat).unwrap().phase,
        GatePhase::Grace
    );
}

/// 4. PermissionDenied / CAS 冲突：无任何重试放行旁路，错误分类不被 BehaviorGate 替换。
#[test]
fn matrix_04_permission_denied_and_cas_conflict_never_bypassed() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("edit_file", "protected/secret.key");

    // 即使已经处于 PendingRetry，权限拒绝仍必须在前置第一关拦截，绝不放行、绝不消耗凭证
    let _ = gate.evaluate_pre_exec(
        &features,
        "s4",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s4",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(2_000),
    );

    let mut perm_denied = PrecheckContext::ok(3_000);
    perm_denied.permission_ok = false;
    let d_perm = gate.evaluate_pre_exec(
        &features,
        "s4",
        RuleId::NoStateChangeRepeat,
        sig,
        true,
        "hint",
        None,
        perm_denied,
    );
    assert_eq!(d_perm, PreExecDecision::BlockedBySafetyOrPermission);
    // 凭证未被旁路消耗，仍处于 PendingRetry
    assert_eq!(
        gate.state("s4", &RuleId::NoStateChangeRepeat).unwrap().phase,
        GatePhase::PendingRetry
    );
}

/// 5. 同一轮多工具并发：放行凭证原子消费，无关调用不误过期，无重放或重复消费。
#[test]
fn matrix_05_concurrent_multi_tool_calls_atomic_grant_no_replay() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let target_sig = ActionSignature::new("bash_exec", "pytest");
    let unrelated_sig = ActionSignature::new("read_file", "README.md");

    let _ = gate.evaluate_pre_exec(
        &features,
        "s5",
        RuleId::HighContextStall,
        target_sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s5",
        RuleId::HighContextStall,
        target_sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(2_000),
    );

    // 同一轮并发：模型先做了一次无关读取 README.md -> 凭证不得误过期
    let d_unrelated = gate.evaluate_pre_exec(
        &features,
        "s5",
        RuleId::HighContextStall,
        unrelated_sig,
        false,
        "hint",
        None,
        PrecheckContext::ok(2_500),
    );
    assert_eq!(
        d_unrelated,
        PreExecDecision::Allow {
            consumed_retry_grant: false,
            pending_hint: None,
        }
    );
    assert!(gate
        .state("s5", &RuleId::HighContextStall)
        .unwrap()
        .pending_retry
        .is_some());

    // 并发中的首次重试消费凭证
    let d_retry1 = gate.evaluate_pre_exec(
        &features,
        "s5",
        RuleId::HighContextStall,
        target_sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(3_000),
    );
    assert_eq!(
        d_retry1,
        PreExecDecision::Allow {
            consumed_retry_grant: true,
            pending_hint: None,
        }
    );

    // 同一轮并发的第二个相同调用不能重放消费凭证
    let d_retry2 = gate.evaluate_pre_exec(
        &features,
        "s5",
        RuleId::HighContextStall,
        target_sig,
        true,
        "hint",
        None,
        PrecheckContext::ok(3_001),
    );
    match d_retry2 {
        PreExecDecision::Allow {
            consumed_retry_grant,
            ..
        } => assert!(!consumed_retry_grant, "grant must be consumed at most once"),
        other => panic!("unexpected decision: {other:?}"),
    }
}

/// 6. PTC 部分写入场景：run_code 内部 h.* 不突然发生行为软拒绝；已有写入保留语义不改变。
#[test]
fn matrix_06_ptc_partial_writes_never_soft_rejected_mid_batch() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("edit_file", "src/a.rs");

    // 即使外层已经 Warned，进入 PTC run_code 内部 h.* 时绝不中途软拒绝
    let _ = gate.evaluate_pre_exec(
        &features,
        "s6",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    let mut ptc_inner = PrecheckContext::ok(2_000);
    ptc_inner.in_ptc_inner = true;

    let d_inner = gate.evaluate_pre_exec(
        &features,
        "s6",
        RuleId::NoStateChangeRepeat,
        sig,
        true,
        "hint",
        None,
        ptc_inner,
    );
    assert_eq!(
        d_inner,
        PreExecDecision::Allow {
            consumed_retry_grant: false,
            pending_hint: None,
        }
    );
}

/// 7. 后续 30 分钟：允许提示、绝不触发同规则再次软拒绝。
#[test]
fn matrix_07_grace_30_min_allows_hints_never_soft_rejects() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("bash_exec", "npm test");

    // Normal -> Warned -> PendingRetry -> Grace (at t = 10_000)
    let _ = gate.evaluate_pre_exec(
        &features,
        "s7",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(8_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s7",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(9_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s7",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(10_000),
    );

    // 在 30 分钟宽限期内多次命中：允许提示，绝不再次软拒绝
    for dt in [60_000, 600_000, 1_799_000] {
        let d = gate.evaluate_pre_exec(
            &features,
            "s7",
            RuleId::HighContextStall,
            sig.clone(),
            true,
            "grace hint",
            None,
            PrecheckContext::ok(10_000 + dt),
        );
        match d {
            PreExecDecision::Allow {
                consumed_retry_grant,
                pending_hint,
            } => {
                assert!(!consumed_retry_grant);
                assert_eq!(pending_hint.unwrap().phase, GatePhase::Grace);
            }
            PreExecDecision::BehaviorSoftReject(_) => {
                panic!("must never soft-reject during 30-min grace")
            }
            other => panic!("unexpected decision: {other:?}"),
        }
    }
}

/// 8. 30 分钟届满：按提醒优先的节律重新允许纠偏，不突袭、不永久封禁。
#[test]
fn matrix_08_grace_expiry_resets_to_warn_first_no_ambush() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("bash_exec", "cargo check");

    let _ = gate.evaluate_pre_exec(
        &features,
        "s8",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s8",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(2_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s8",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(3_000),
    );

    // 30 分钟届满后首次命中：先提醒 (Normal -> Warned)，绝不突袭软拒绝
    let after_grace = 3_000 + DEFAULT_GRACE_DURATION_MS + 1;
    let d1 = gate.evaluate_pre_exec(
        &features,
        "s8",
        RuleId::HighContextStall,
        sig.clone(),
        true,
        "re-warn after grace",
        None,
        PrecheckContext::ok(after_grace),
    );
    match d1 {
        PreExecDecision::Allow { pending_hint, .. } => {
            assert_eq!(pending_hint.unwrap().phase, GatePhase::Warned);
        }
        other => panic!("expected warn-first after grace expiry, got {other:?}"),
    }

    // 再次持续命中才允许重新软拒绝（证明未永久封禁）
    let d2 = gate.evaluate_pre_exec(
        &features,
        "s8",
        RuleId::HighContextStall,
        sig,
        true,
        "re-reject after re-warn",
        None,
        PrecheckContext::ok(after_grace + 1_000),
    );
    assert!(matches!(d2, PreExecDecision::BehaviorSoftReject(_)));
}

/// 9. 一周后新任务：旧 Override 不积累永久惩罚，规则可重新激活。
#[test]
fn matrix_09_one_week_later_new_task_no_permanent_penalty() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("read_file", "old.rs");

    let _ = gate.evaluate_pre_exec(
        &features,
        "s9",
        RuleId::NoStateChangeRepeat,
        sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    let _ = gate.evaluate_pre_exec(
        &features,
        "s9",
        RuleId::NoStateChangeRepeat,
        sig,
        true,
        "hint",
        None,
        PrecheckContext::ok(2_000),
    );

    // 7 天后新任务（即使之前处于 PendingRetry 且未消费，窗口已自然过期）
    let one_week_ms: u64 = 7 * 24 * 60 * 60 * 1000;
    let new_sig = ActionSignature::new("read_file", "new_task.rs");
    let d_week_1 = gate.evaluate_pre_exec(
        &features,
        "s9",
        RuleId::NoStateChangeRepeat,
        new_sig.clone(),
        true,
        "new task warn",
        None,
        PrecheckContext::ok(one_week_ms),
    );
    match d_week_1 {
        PreExecDecision::Allow { pending_hint, .. } => {
            assert_eq!(pending_hint.unwrap().phase, GatePhase::Warned);
        }
        other => panic!("expected fresh Warned one week later, got {other:?}"),
    }

    let d_week_2 = gate.evaluate_pre_exec(
        &features,
        "s9",
        RuleId::NoStateChangeRepeat,
        new_sig,
        true,
        "new task reject",
        None,
        PrecheckContext::ok(one_week_ms + 5_000),
    );
    assert!(matches!(d_week_2, PreExecDecision::BehaviorSoftReject(_)));
}

/// 10. 用户明确不委派：规则尊重明确用户要求，不反复强制卸载。
#[test]
fn matrix_10_user_forbids_delegation_respected() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("subagent", "explore");

    let mut ctx = PrecheckContext::ok(1_000);
    ctx.user_forbids_delegation = true;

    for i in 0..5 {
        ctx.now_ms = 1_000 + i * 1_000;
        let d = gate.evaluate_pre_exec(
            &features,
            "s10",
            RuleId::SubagentDelegation,
            sig.clone(),
            true,
            "consider delegating",
            None,
            ctx,
        );
        assert_eq!(
            d,
            PreExecDecision::Allow {
                consumed_retry_grant: false,
                pending_hint: None,
            }
        );
    }
}

/// 10b. 用户明确要求只读时，HighContextStall 既不提示也不软拒绝；其他规则不受影响。
#[test]
fn matrix_10b_readonly_intent_exempts_high_context_stall() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("run_code", "read");
    let mut ctx = PrecheckContext::ok(1_000);
    ctx.user_readonly_intent = true;
    for i in 0..5 {
        ctx.now_ms = 1_000 + i * 1_000;
        let d = gate.evaluate_pre_exec(&features, "s10b", RuleId::HighContextStall, sig.clone(), true, "stall", None, ctx);
        assert_eq!(d, PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None });
    }
    let d = gate.evaluate_pre_exec(&features, "s10b", RuleId::NoStateChangeRepeat, sig.clone(), true, "repeat", None, ctx);
    assert!(matches!(d, PreExecDecision::Allow { pending_hint: Some(_), .. }), "{d:?}");
}

struct MatrixBackend {
    fake: FakeBackend,
    results: Mutex<Vec<(CallId, String, ToolExecResult)>>,
}

impl RuntimeBackend for MatrixBackend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::default()
    }
    fn take_completed_tools(&self, _: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        std::mem::take(&mut *self.results.lock().unwrap())
    }
    fn run_step(
        &self,
        r: PreparedRequest,
        c: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
}

/// 11. 正常工具失败 vs 行为软拒绝：observe_tool_slump 仅记录真正失败，完全隔离 BehaviorSoftReject。
#[tokio::test]
async fn matrix_11_normal_tool_failure_vs_behavior_soft_reject_isolation() {
    let mut features = soft_gate_on();
    features.enable_anti_slump = true;
    features.anti_slump_mode = harness_types::features::AntiSlumpMode::Borrow;

    let reject = harness_runtime::BehaviorSoftReject {
        code: BEHAVIOR_SOFT_REJECT_CODE.to_owned(),
        rule_id: RuleId::HighContextStall,
        message: "soft reject".to_owned(),
        retry_hint: "retry".to_owned(),
        signature: ActionSignature::new("bash_exec", "test"),
        grant_id: 1,
    };

    let cfg = SessionActorConfig::new(
        SessionId::new("s11"),
        features,
        TierRouterConfig {
            session_id: SessionId::new("s11"),
            baseline_tier: Tier::Low,
            tier_bindings: [(Tier::Low, "low"), (Tier::Med, "med")]
                .into_iter()
                .map(|(tier, model)| TierBindingInfo {
                    tier,
                    primary: TierBindingTarget {
                        provider_id: ProviderId::new("test"),
                        model_id: model.into(),
                        default_thinking: ThinkingLevel::Off,
                    },
                    fallback: None,
                })
                .collect(),
            enabled_pool: vec![],
        },
    );

    let backend = Arc::new(MatrixBackend {
        fake: FakeBackend::default(),
        results: Mutex::new(vec![
            (CallId::new("c1"), "bash".into(), ToolExecResult::behavior_soft_reject(&reject)),
            (CallId::new("c2"), "bash".into(), ToolExecResult::behavior_soft_reject(&reject)),
        ]),
    });
    backend.fake.push_scripts([
        FakeStepScript::text("soft rejected twice"),
        FakeStepScript::text("still low"),
    ]);

    let actor = SessionActorHandle::spawn(cfg.clone(), backend.clone(), Arc::new(FakeToolRunner::new()))
        .expect("spawn actor");
    let t1 = actor.submit_turn(TurnRequest::new("turn 1")).await.expect("t1");
    assert!(t1.slump_escalations.is_empty(), "BehaviorSoftReject must never escalate");
    let t2 = actor.submit_turn(TurnRequest::new("turn 2")).await.expect("t2");
    assert_eq!(t2.effective_target.tier, Tier::Low, "must stay on Low after BehaviorSoftReject");
    actor.shutdown().await.unwrap();

    // 对照：真正工具失败（BashNonZeroExit x 2）仍正常触发 observe_tool_slump 提档
    let backend_real = Arc::new(MatrixBackend {
        fake: FakeBackend::default(),
        results: Mutex::new(vec![
            (
                CallId::new("r1"),
                "bash".into(),
                ToolExecResult {
                    is_error: true,
                    slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 2 }),
                    ..ToolExecResult::ok_readonly("exit 2")
                },
            ),
            (
                CallId::new("r2"),
                "bash".into(),
                ToolExecResult {
                    is_error: true,
                    slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 2 }),
                    ..ToolExecResult::ok_readonly("exit 2")
                },
            ),
        ]),
    });
    backend_real.fake.push_scripts([
        FakeStepScript::text("real fail twice"),
        FakeStepScript::text("escalated to med"),
    ]);
    let actor_real = SessionActorHandle::spawn(cfg, backend_real, Arc::new(FakeToolRunner::new()))
        .expect("spawn actor real");
    let r1 = actor_real.submit_turn(TurnRequest::new("real fail")).await.expect("r1");
    assert_eq!(r1.slump_escalations.len(), 1, "real failures must still trigger slump escalation");
    let r2 = actor_real.submit_turn(TurnRequest::new("next turn")).await.expect("r2");
    assert_eq!(r2.effective_target.tier, Tier::Med);
    actor_real.shutdown().await.unwrap();
}

/// 12. JSON 合法性 + 历史恢复不双重注入 + Claude/AGY/GPT 跨后端事件规范化与块序稳定。
#[test]
fn matrix_12_json_validity_history_replay_and_cross_backend_normalization() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let sig = ActionSignature::new("grep_search", "src/");

    let d = gate.evaluate_pre_exec(
        &features,
        "s12",
        RuleId::MicroHintOnly,
        sig,
        true,
        "请加 context_lines: 4",
        Some("h.grep({ context_lines: 4 })".to_owned()),
        PrecheckContext::ok(1_000),
    );
    let hint = match d {
        PreExecDecision::Allow { pending_hint, .. } => pending_hint.unwrap(),
        other => panic!("unexpected: {other:?}"),
    };

    // 首次发出：注入 _harness_hint，JSON 合法
    let raw_json = r#"{"matches":3,"file":"a.rs"}"#;
    let first_emit = apply_hint_to_output(&features, raw_json, Some(&hint), false);
    let parsed: Value = serde_json::from_str(&first_emit).expect("must remain valid JSON");
    assert_eq!(parsed["matches"], 3);
    assert_eq!(parsed["_harness_hint"]["rule"], "micro_hint_only");

    // 历史恢复/重放：is_replay=true 不双重注入，逐字节不变
    let replayed = apply_hint_to_output(&features, &first_emit, Some(&hint), true);
    assert_eq!(replayed, first_emit);
    // 即使误传 is_replay=false 对已含 _harness_hint 的结果也不重复注入
    let no_double = apply_hint_to_output(&features, &first_emit, Some(&hint), false);
    assert_eq!(no_double, first_emit);

    // 跨后端（Claude、AGY、GPT）事件规范化
    let claude_call = normalize_backend_event(
        GateBackendKind::Claude,
        &json!({"type": "tool_use", "id": "tu_1", "name": "read", "input": {"path": "a.rs"}}),
    )
    .expect("claude tool_use");
    let agy_call = normalize_backend_event(
        GateBackendKind::Agy,
        &json!({"functionCall": {"id": "agy_1", "name": "read", "args": {"path": "a.rs"}}}),
    )
    .expect("agy functionCall");
    let gpt_call = normalize_backend_event(
        GateBackendKind::Gpt,
        &json!({"type": "function_call", "call_id": "gpt_1", "name": "read", "arguments": r#"{"path":"a.rs"}"#}),
    )
    .expect("gpt function_call");

    assert_eq!(claude_call.tool_name, "read");
    assert_eq!(agy_call.tool_name, "read");
    assert_eq!(gpt_call.tool_name, "read");
    assert!(matches!(claude_call.event, ToolEventKind::Call { .. }));
    assert!(matches!(agy_call.event, ToolEventKind::Call { .. }));
    assert!(matches!(gpt_call.event, ToolEventKind::Call { .. }));

    let claude_res = normalize_backend_event(
        GateBackendKind::Claude,
        &json!({"type": "tool_result", "tool_use_id": "tu_1", "content": first_emit, "is_error": false}),
    )
    .expect("claude tool_result");
    let agy_res = normalize_backend_event(
        GateBackendKind::Agy,
        &json!({"functionResponse": {"id": "agy_1", "name": "read", "response": parsed.clone()}}),
    )
    .expect("agy functionResponse");
    let gpt_res = normalize_backend_event(
        GateBackendKind::Gpt,
        &json!({"type": "function_call_output", "call_id": "gpt_1", "output": first_emit, "is_error": false}),
    )
    .expect("gpt function_call_output");
    assert!(matches!(claude_res.event, ToolEventKind::Result { is_error: false, .. }));
    assert!(matches!(agy_res.event, ToolEventKind::Result { is_error: false, .. }));
    assert!(matches!(gpt_res.event, ToolEventKind::Result { is_error: false, .. }));

    // 块序与已定稿历史稳定性校验（Thinking -> Text -> ToolUse -> ToolResult）
    let history_before = vec![
        NormalizedHistoryBlock {
            block_kind: MessageBlockKind::Thinking,
            call_id: None,
            finalized: true,
            payload: json!({"thinking": "step 1"}),
        },
        NormalizedHistoryBlock {
            block_kind: MessageBlockKind::ToolUse,
            call_id: Some("tu_1".into()),
            finalized: true,
            payload: json!({"name": "read"}),
        },
        NormalizedHistoryBlock {
            block_kind: MessageBlockKind::ToolResult,
            call_id: Some("tu_1".into()),
            finalized: true,
            payload: parsed.clone(),
        },
    ];
    let mut history_after = history_before.clone();
    history_after.push(NormalizedHistoryBlock {
        block_kind: MessageBlockKind::Text,
        call_id: None,
        finalized: true,
        payload: json!({"text": "done"}),
    });
    assert!(verify_history_stability(&history_before, &history_after));

    // 若篡改已定稿历史块，校验必须失败
    let mut tampered = history_after.clone();
    tampered[2].payload = json!({"mutated": true});
    assert!(!verify_history_stability(&history_before, &tampered));
}

/// 13. 默认开启开关：default/ultra_saver 为 true，balanced/vanilla 为 false；显式关闭时输出逐字节不变，缓存前缀稳定。
#[test]
fn matrix_13_default_off_byte_for_byte_and_cache_prefix_stable() {
    assert!(HarnessFeatures::default().soft_gate);
    assert!(HarnessFeatures::ultra_saver().soft_gate);
    assert!(!HarnessFeatures::balanced().soft_gate);
    assert!(!HarnessFeatures::vanilla_classic().soft_gate);
    assert!(!HarnessFeatures::from_preset(FeaturePreset::Balanced).soft_gate);

    let on = HarnessFeatures::default();
    let mut off = on.clone();
    off.apply_patch(&HarnessFeaturesPatch {
        soft_gate: Some(false),
        ..Default::default()
    });
    assert!(!off.soft_gate);

    // 缓存前缀（工具面 Schema）完全一致
    assert_eq!(
        tool_surface_for_features(&off),
        tool_surface_for_features(&on)
    );

    // 默认关闭路径下，evaluate_pre_exec 返回 Disabled，apply_hint_to_output 逐字节不变
    let mut gate = BehaviorGate::new();
    let d = gate.evaluate_pre_exec(
        &off,
        "s13",
        RuleId::HighContextStall,
        ActionSignature::new("bash_exec", "ls"),
        true,
        "hint",
        None,
        PrecheckContext::ok(1_000),
    );
    assert_eq!(d, PreExecDecision::Disabled);

    let raw = r#"{"a":1,"b":"raw"}"#;
    let hint = harness_runtime::SoftGateHint {
        rule_id: RuleId::HighContextStall,
        phase: GatePhase::Warned,
        message: "should not appear".to_owned(),
        suggested_api: None,
    };
    assert_eq!(apply_hint_to_output(&off, raw, Some(&hint), false), raw);
}

/// 14. 微观行为仅提示（绝不软拒绝）& 正向替代清零 streak。
#[test]
fn matrix_14_micro_behavior_is_hint_only_and_positive_adoption_resets_streak() {
    let features = soft_gate_on();
    let mut gate = BehaviorGate::new();
    let micro_sig = ActionSignature::new("grep_search", "src/");

    for i in 0..5u64 {
        let d = gate.evaluate_pre_exec(
            &features,
            "s14",
            RuleId::MicroHintOnly,
            micro_sig.clone(),
            true,
            "micro hint",
            None,
            PrecheckContext::ok(1_000 + i * 1_000),
        );
        if i < MICRO_HINT_MAX_PER_SESSION as u64 {
            assert!(
                matches!(d, PreExecDecision::Allow { pending_hint: Some(_), .. }),
                "micro behavior must hint before cap on step {i}"
            );
        } else {
            assert!(
                matches!(d, PreExecDecision::Allow { pending_hint: None, .. }),
                "micro behavior must suppress hint after cap on step {i}, never soft-reject"
            );
        }
    }
    let micro_state = gate.state("s14", &RuleId::MicroHintOnly).unwrap();
    assert_eq!(micro_state.streak, 5);
    assert_eq!(micro_state.hint_emit_count, MICRO_HINT_MAX_PER_SESSION);

    // 正向替代清零 streak
    let macro_sig = ActionSignature::new("read_file", "big.rs");
    let _ = gate.evaluate_pre_exec(
        &features,
        "s14",
        RuleId::NoStateChangeRepeat,
        macro_sig.clone(),
        true,
        "hint",
        None,
        PrecheckContext::ok(10_000),
    );
    assert_eq!(
        gate.state("s14", &RuleId::NoStateChangeRepeat).unwrap().streak,
        1
    );
    gate.record_positive_adoption("s14", &RuleId::NoStateChangeRepeat);
    assert_eq!(
        gate.state("s14", &RuleId::NoStateChangeRepeat).unwrap().streak,
        0
    );
}

#[test]
fn response_guard_groups_calls_scales_to_capacity_and_recognizes_progress() {
    let mut gate = BehaviorGate::new();
    let sid = "response-group";
    let stall = RuleId::HighContextStall;
    for _ in 0..6 {
        gate.begin_model_response(sid, Some(1_000_000), 1);
        for _ in 0..12 {
            gate.record_read_progress(sid, "same-range");
            gate.record_no_write_step(sid);
            assert!(!gate.stalled(sid, 900_000, &stall), "no mid-batch escalation");
        }
    }
    assert_eq!(gate.no_write_streak(sid), 6);
    gate.begin_model_response(sid, Some(1_000_000), 1);
    assert!(!gate.stalled(sid, 90_000, &stall));
    assert!(gate.stalled(sid, 700_000, &stall));
    assert!(gate.claim_advisory(sid, &stall, 100));
    assert!(!gate.claim_advisory(sid, &stall, 100));
    gate.begin_model_response(sid, Some(1_000_000), 1);
    assert!(!gate.claim_advisory(sid, &stall, 101), "do not nag across the window");
    gate.begin_model_response(sid, Some(1_000_000), 2);
    assert!(gate.claim_advisory(sid, &stall, 102), "a new window may warn");
    for i in 0..24 {
        gate.begin_model_response(sid, Some(32_000), 1);
        gate.record_read_progress(sid, &format!("range-{i}"));
        gate.record_no_write_step(sid);
        assert_eq!(gate.no_write_streak(sid), 1);
        assert!(!gate.stalled(sid, 31_000, &stall));
    }
    gate.record_effective_write(sid);
    assert_eq!(gate.record_no_write_step(sid), 0, "sibling cannot undo write");
    gate.finish_model_turn(sid);
    assert_eq!(gate.record_no_write_step(sid), 1, "legacy ungrouped call");
}

#[test]
fn sdk_guard_uses_native_message_not_individual_tool_ids() {
    let mut gate = BehaviorGate::new();
    let sid = "sdk";
    gate.begin_model_response(sid, Some(32_000), 1);
    for i in 0..6 {
        let batch = ("window-a".into(), format!("message-{i}"));
        for _ in 0..9 {
            gate.observe_sdk_batch(sid, &batch);
            gate.record_no_write_step(sid);
        }
    }
    gate.observe_sdk_batch(sid, &("window-b".into(), "message-0".into()));
    assert_eq!(gate.no_write_streak(sid), 6);
    assert!(gate.stalled(sid, 23_000, &RuleId::HighContextStall));
    assert!(!gate.stalled(sid, 22_000, &RuleId::HighContextStall));
}
