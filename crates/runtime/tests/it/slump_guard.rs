//! A small model that fails repeatedly gets help.

use std::sync::{Arc, Mutex};

use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    evaluate_idle_squash_policy, FakeBackend, FakeStepScript, FakeToolRunner, IdleSquashContext, RoutingMode,
    RuntimeBackend, SessionActorConfig, SessionActorHandle, SlumpGuard, SlumpSignal, SquashDecision, SquashSkipReason,
    TierRouterConfig, ToolExecResult, TurnRequest, SLUMP_HEADER,
};
use harness_types::events::{PersistentEvent, RunStatus};
use harness_types::features::AntiSlumpMode;
use harness_types::{
    CallId, HarnessFeatures, PreparedRequest, ProviderError, ProviderId, RejectionCode, RequestCapabilities, SessionId,
    ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget, *,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::support::config::{agy_claude_router, shared_opus_router};
use crate::support::scripted::{spawn_actor, ConsultBackend};
use crate::support::stored_config;

struct Backend {
    fake: FakeBackend,
    results: Mutex<Vec<(CallId, String, ToolExecResult)>>,
}
impl RuntimeBackend for Backend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::default()
    }
    fn take_completed_tools(&self, _: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        std::mem::take(&mut *self.results.lock().unwrap())
    }
    fn run_step(&self, r: PreparedRequest, c: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
}
pub(crate) fn cfg() -> SessionActorConfig {
    let mut f = HarnessFeatures::ultra_saver();
    f.anti_slump_mode = AntiSlumpMode::Borrow;
    stored_config(
        SessionId::new("r3"),
        f,
        TierRouterConfig {
            session_id: SessionId::new("r3"),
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
    )
}
#[tokio::test]
async fn native_escalation_waits_for_next_turn_and_failed_borrow_falls_back_once() {
    let b = Arc::new(Backend { fake: FakeBackend::default(), results: Mutex::new(vec![]) });
    for n in 0..2 {
        b.results.lock().unwrap().push((
            CallId::new(n.to_string()),
            "bash".into(),
            ToolExecResult {
                images: Vec::new(),
                is_error: true,
                slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 3 }),
                ..ToolExecResult::ok_readonly("exit 3")
            },
        ));
    }
    b.fake.push_scripts([
        FakeStepScript::text("two failures"),
        FakeStepScript::error(ProviderError::Protocol { message: "simulated med failure reasoning_extraction".into() }),
        FakeStepScript::text("low fallback succeeded"),
        FakeStepScript::text("normal low"),
    ]);
    let actor = SessionActorHandle::spawn(cfg(), b.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let first = actor.submit_turn(TurnRequest::new("fail twice")).await.unwrap();
    assert_eq!(first.effective_target.tier, Tier::Low);
    assert_eq!(b.fake.recorded_requests().len(), 1);
    let second = actor.submit_turn(TurnRequest::new("next complete turn")).await.unwrap();
    assert_eq!(second.status, RunStatus::Succeeded);
    assert!(second
        .events
        .iter()
        .any(|e| matches!(e,PersistentEvent::ProviderWarning{code,..} if code=="SLUMP_GUARD_FALLBACK")));
    let third = actor.submit_turn(TurnRequest::new("third")).await.unwrap();
    assert_eq!(third.effective_target.tier, Tier::Low);
    assert_eq!(
        b.fake.recorded_requests().iter().map(|r| r.tier).collect::<Vec<_>>(),
        vec![Tier::Low, Tier::Med, Tier::Low, Tier::Low]
    );
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn slump_guard_escalates_on_two_consecutive_failures_and_injects_header() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    // 连续两次失败：第 1 次 STALE_REVISION，第 2 次 ANCHOR_MISMATCH（或 h.bash 非零退出）
    tools.push_results([
        ToolExecResult {
            images: Vec::new(),
            output: "stale rev a1b2c3d4".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult {
            images: Vec::new(),
            output: "exit code 1: cargo test failed".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
    ]);

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("e1".to_string()), "h.edit".to_string(), json!({}))]),
        FakeStepScript::tool_calls(vec![(
            CallId("b1".to_string()),
            "h.bash".to_string(),
            json!({"cmd": "cargo test"}),
        )]),
        FakeStepScript::text("fixed on med"),
    ]);

    let actor = spawn_actor(
        Tier::Low,
        HarnessFeatures { anti_slump_mode: AntiSlumpMode::Borrow, ..HarnessFeatures::ultra_saver() },
        Arc::clone(&backend),
        tools,
    );

    let outcome = actor.submit_turn(TurnRequest::new("fix compile")).await.expect("turn");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.slump_escalations.len(), 1);
    assert_eq!(outcome.slump_escalations[0].rejection.code, RejectionCode::SlumpGuardEscalated);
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
    assert_eq!(reqs[2].tier, Tier::Low);
    assert_eq!(reqs[2].model_id, "gemini-flash");
    assert!(!outcome.reverted_to_baseline);
    assert_eq!(outcome.baseline_target.tier, Tier::Low);
    assert_eq!(outcome.post_turn_target.tier, Tier::Low);
    assert!(!outcome.events.iter().any(|ev| matches!(
        ev,
        PersistentEvent::RunFinished {
            reverted_to_baseline_tier: Some(t),
            ..
        } if t == "low"
    )));

    backend.push_scripts([FakeStepScript::text("next complete med turn")]);
    let next = actor.submit_turn(TurnRequest::new("review failure")).await.unwrap();
    assert_eq!(next.effective_target.tier, Tier::Med);
    assert!(next.reverted_to_baseline);
    let reqs = backend.recorded_requests();
    assert_eq!(reqs[3].tier, Tier::Med);
    assert!(matches!(
        next.events.iter().find(|e| matches!(e, PersistentEvent::RunStarted { .. })).unwrap(),
        PersistentEvent::RunStarted { tier: Tier::Med, .. }
    ));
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
    assert!(SlumpGuard::is_tracked_tool("h.edit"));
    guard.record_tracked_success();
    assert_eq!(guard.consecutive_failures(), 0);

    // 再来 1 次报错仍不提档 / Another single failure does not escalate.
    let second = guard.observe_failure(&features, Tier::Low, SlumpSignal::BashNonZeroExit { exit_code: 2 });
    assert!(second.is_none());
    assert_eq!(guard.consecutive_failures(), 1);
}

#[test]
fn slump_guard_disabled_by_feature_flag_does_not_escalate() {
    let mut features = HarnessFeatures::ultra_saver();
    features.enable_anti_slump = false;
    let mut guard = SlumpGuard::new();

    for _ in 0..4 {
        assert!(guard.observe_failure(&features, Tier::Low, SlumpSignal::StaleRevision).is_none());
    }
    assert_eq!(guard.consecutive_failures(), 0);
}

#[test]
fn slump_guard_non_low_tier_does_not_escalate() {
    let features = HarnessFeatures::ultra_saver();
    let mut guard = SlumpGuard::new();

    for tier in [Tier::Med, Tier::High, Tier::XHigh] {
        for _ in 0..3 {
            assert!(guard.observe_failure(&features, tier, SlumpSignal::BashNonZeroExit { exit_code: 1 }).is_none());
        }
    }
    assert_eq!(guard.consecutive_failures(), 0);
}

#[tokio::test]
async fn slump_guard_preserves_baseline_reverts_on_idle_and_retriggers_next_turn() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    // Turn 1: Low -> 2 次连续失败 -> 提档 Med 执行第 3 步 -> Idle 归还 Low。
    // Turn 2: 再次从 Low 起步 -> 2 次连续失败 -> 再次触发提档 Med -> Idle 归还 Low。
    tools.push_results([
        ToolExecResult {
            images: Vec::new(),
            output: "stale 1".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult {
            images: Vec::new(),
            output: "anchor 2".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult {
            images: Vec::new(),
            output: "bash fail 1".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult {
            images: Vec::new(),
            output: "bash fail 2".to_string(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 2 }),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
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
        HarnessFeatures { anti_slump_mode: AntiSlumpMode::Borrow, ..HarnessFeatures::ultra_saver() },
        Arc::clone(&backend),
        tools,
    );

    let out1 = actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    assert_eq!(out1.slump_escalations.len(), 1);
    assert_eq!(out1.effective_target.tier, Tier::Low);
    assert!(!out1.reverted_to_baseline);
    let mid = actor.snapshot().await.unwrap();
    assert_eq!(mid.active.tier, Tier::Low);
    let out2 = actor.submit_turn(TurnRequest::new("turn 2")).await.unwrap();
    assert!(out2.slump_escalations.is_empty());
    assert_eq!(out2.effective_target.tier, Tier::Med);
    assert!(out2.reverted_to_baseline);
    let reqs = backend.recorded_requests();
    assert!(reqs[..3].iter().all(|r| r.tier == Tier::Low));
    assert!(reqs[3..].iter().all(|r| r.tier == Tier::Med));
    backend.push_scripts([FakeStepScript::text("back to low")]);
    let out3 = actor.submit_turn(TurnRequest::new("turn 3")).await.unwrap();
    assert_eq!(out3.effective_target.tier, Tier::Low);
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn slump_guard_resets_only_on_tracked_ops_not_readonly_tools() {
    // 场景 A：失败 edit -> 成功 read -> 失败 edit => 必须触发熔断提档。
    let backend_a = Arc::new(FakeBackend::default());
    let tools_a = Arc::new(FakeToolRunner::new());
    tools_a.push_results([
        ToolExecResult {
            images: Vec::new(),
            output: "stale".into(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult::ok_readonly("file contents"),
        ToolExecResult {
            images: Vec::new(),
            output: "anchor mismatch".into(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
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
        HarnessFeatures { anti_slump_mode: AntiSlumpMode::Borrow, ..HarnessFeatures::ultra_saver() },
        Arc::clone(&backend_a),
        tools_a,
    );
    let out_a = actor_a.submit_turn(TurnRequest::new("edit read edit")).await.expect("turn a");
    assert_eq!(out_a.slump_escalations.len(), 1);
    assert!(out_a.tool_outputs[2].output.starts_with(SLUMP_HEADER));
    assert_eq!(backend_a.recorded_requests()[3].tier, Tier::Low);
    let borrowed = actor_a.submit_turn(TurnRequest::new("review next turn")).await.unwrap();
    assert_eq!(borrowed.effective_target.tier, Tier::Med);
    actor_a.shutdown().await.expect("shutdown a");

    // 场景 B：失败 edit -> 成功 edit -> 失败 edit => 不触发熔断提档。
    let backend_b = Arc::new(FakeBackend::default());
    let tools_b = Arc::new(FakeToolRunner::new());
    tools_b.push_results([
        ToolExecResult {
            images: Vec::new(),
            output: "stale".into(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::StaleRevision),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult {
            images: Vec::new(),
            output: "edit applied".into(),
            is_error: false,
            applied_file_changes: 1,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
        ToolExecResult {
            images: Vec::new(),
            output: "anchor mismatch".into(),
            is_error: true,
            applied_file_changes: 0,
            tracked_op_succeeded: false,
            squash_requested: false,
            preflight_status: None,
            slump_signal: Some(SlumpSignal::AnchorMismatch),
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
    ]);
    backend_b.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("b1".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("b2".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("b3".into()), "h.edit".into(), json!({}))]),
        FakeStepScript::text("stayed low"),
    ]);

    let actor_b = spawn_actor(Tier::Low, HarnessFeatures::ultra_saver(), Arc::clone(&backend_b), tools_b);
    let out_b = actor_b.submit_turn(TurnRequest::new("edit ok edit")).await.expect("turn b");
    assert!(out_b.slump_escalations.is_empty());
    assert_eq!(backend_b.recorded_requests()[3].tier, Tier::Low);
    actor_b.shutdown().await.expect("shutdown b");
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
        images: Vec::new(),
        output: "run_code bash failed".into(),
        is_error: true,
        applied_file_changes: 0,
        tracked_op_succeeded: false,
        squash_requested: false,
        preflight_status: None,
        slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
        slump_outcomes: Vec::new(),
        harness_notes: Vec::new(),
        hot_files: Vec::new(),
    };
    let tools = Arc::new(FakeToolRunner::new());
    tools.push_results([
        fail_sig(),
        ToolExecResult::ok_readonly("run_code readonly ok"),
        fail_sig(),
        fail_sig(),
        ToolExecResult { tracked_op_succeeded: true, ..ToolExecResult::ok_readonly("run_code edited ok") },
        fail_sig(),
    ]);

    let features = HarnessFeatures {
        enable_anti_slump: true,
        anti_slump_mode: AntiSlumpMode::Borrow,
        tool_surface_mode: ToolSurfaceMode::Compact2,
        ..Default::default()
    };
    let handle = spawn_actor(Tier::Low, features, backend, tools);

    let o1 = handle.submit_turn(TurnRequest::new("t1")).await.expect("o1");
    assert_eq!(o1.slump_escalations.len(), 1);
    assert_eq!(o1.post_turn_target.tier, Tier::Low);

    let o2 = handle.submit_turn(TurnRequest::new("t2")).await.expect("o2");
    assert!(o2.slump_escalations.is_empty(), "tracked run_code success should reset slump counter");
}

#[tokio::test]
async fn squash_policy_and_slump_shadow_consult_contract() {
    let squash_caps = RuntimeBackend::capabilities(&FakeBackend::default());
    let dec = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::default(),
        capabilities: squash_caps,
        has_tx_start_checkpoint: false,
        applied_file_changes: 0,
        explicit_squash_requested: true,
        preflight_status: None,
    });
    assert!(matches!(dec, SquashDecision::Skip { reason: SquashSkipReason::NoTxStartCheckpoint, .. }));

    let backend_fail = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend_fail
        .push_script(FakeStepScript::error(ProviderError::Transport { message: "net down".into(), retryable: true }));
    let tools_fail = Arc::new(FakeToolRunner::new());
    let handle_fail = spawn_actor(Tier::Low, HarnessFeatures::default(), backend_fail, tools_fail);
    let failed_outcome = handle_fail.submit_turn(TurnRequest::new("err")).await.expect("failed turn outcome");
    assert_eq!(failed_outcome.status, RunStatus::Failed);
    assert!(matches!(
        failed_outcome.squash_decision,
        SquashDecision::Skip { reason: SquashSkipReason::TurnNotSucceeded, rejection: None, .. }
    ));
    assert!(!failed_outcome.rejections.iter().any(|r| r.code == RejectionCode::ReadonlyTxNoAutoSquash));

    let backend_shadow = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend_shadow.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId("s1".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId("s2".into()), "h.bash".into(), json!({}))]),
        FakeStepScript::text("resolved after shadow slump"),
    ]);
    let tools_shadow = Arc::new(FakeToolRunner::new());
    let fail = || ToolExecResult {
        images: Vec::new(),
        output: "fail".into(),
        is_error: true,
        applied_file_changes: 0,
        tracked_op_succeeded: false,
        squash_requested: false,
        preflight_status: None,
        slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 1 }),
        slump_outcomes: Vec::new(),
        harness_notes: Vec::new(),
        hot_files: Vec::new(),
    };
    tools_shadow.push_results([fail(), fail()]);

    let cfg = stored_config(
        SessionId("sess-slump-shadow".into()),
        HarnessFeatures { enable_anti_slump: true, anti_slump_mode: AntiSlumpMode::Borrow, ..Default::default() },
        agy_claude_router(Tier::Low),
    )
    .with_estimated_window_tokens(50_000);
    let handle_shadow = SessionActorHandle::spawn(cfg, backend_shadow, tools_shadow).expect("spawn");
    let outcome_shadow = handle_shadow.submit_turn(TurnRequest::new("slump shadow")).await.expect("ok");
    assert_eq!(outcome_shadow.slump_escalations.len(), 1);
    assert!(outcome_shadow.override_outcomes.is_empty());
    let borrowed = handle_shadow.submit_turn(TurnRequest::new("next complete turn")).await.unwrap();
    assert_eq!(borrowed.effective_target.tier, Tier::Med);
    assert_eq!(borrowed.override_outcomes[0].routing_mode, RoutingMode::ShadowConsultAndInject);
}

#[tokio::test]
async fn slump_guard_preserves_shadow_consult_on_large_window_and_surfaces_subagent_mode() {
    // 1. Subagent anti-slump mode surfaces escalation without mutating tool output or borrowing Med.
    let mut sub_features = HarnessFeatures::ultra_saver();
    sub_features.enable_anti_slump = true;
    sub_features.anti_slump_mode = AntiSlumpMode::Subagent;
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("f1"), "bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId::new("f2"), "bash".into(), json!({}))]),
        FakeStepScript::text("handled"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    for _ in 0..2 {
        let mut fail = ToolExecResult::ok_readonly("raw failure output");
        fail.is_error = true;
        fail.slump_signal = Some(SlumpSignal::BashNonZeroExit { exit_code: 1 });
        tools.push_result(fail);
    }
    let cfg =
        stored_config(SessionId::new("slump-subagent"), sub_features, shared_opus_router("slump-subagent", Tier::Low));
    let actor = SessionActorHandle::spawn(cfg, backend, tools).unwrap();
    let outcome = actor.submit_turn(TurnRequest::new("run tests")).await.unwrap();
    assert_eq!(outcome.slump_escalations.len(), 1);
    assert_eq!(
        outcome.tool_outputs[1].output, "raw failure output",
        "Subagent mode must not inject Borrow header into tool output"
    );
    assert!(outcome.events.iter().any(|ev| matches!(
        ev,
        PersistentEvent::ProviderWarning { code, .. } if code == "SLUMP_GUARD_SUBAGENT"
    )));
    actor.shutdown().await.unwrap();

    // 2. Borrow mode on large window (>30k tokens) preserves ShadowConsultAndInject instead of forcing InPlace!
    let mut borrow_features = HarnessFeatures::ultra_saver();
    borrow_features.enable_anti_slump = true;
    borrow_features.anti_slump_mode = AntiSlumpMode::Borrow;
    let backend2 = Arc::new(ConsultBackend(FakeBackend::new(RequestCapabilities::native_api(300))));
    backend2.0.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("b1"), "bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId::new("b2"), "bash".into(), json!({}))]),
        FakeStepScript::text("turn 1 done"),
        // Turn 2: shadow consult runs first on Med, then main step runs on Low with injected advice!
        FakeStepScript::text("second opinion from med"),
        FakeStepScript::text("turn 2 final"),
    ]);
    let tools2 = Arc::new(FakeToolRunner::new());
    for _ in 0..2 {
        let mut fail = ToolExecResult::ok_readonly("fail");
        fail.is_error = true;
        fail.slump_signal = Some(SlumpSignal::BashNonZeroExit { exit_code: 1 });
        tools2.push_result(fail);
    }
    let cfg2 =
        stored_config(SessionId::new("slump-shadow"), borrow_features, shared_opus_router("slump-shadow", Tier::Low))
            .with_estimated_window_tokens(50_000);
    let actor2 = SessionActorHandle::spawn(cfg2, backend2.clone(), tools2).unwrap();
    actor2.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    let t2 = actor2.submit_turn(TurnRequest::new("turn 2")).await.unwrap();
    assert!(
        t2.override_outcomes.iter().any(|o| o.routing_mode == RoutingMode::ShadowConsultAndInject),
        "slump borrow on large window must preserve ShadowConsultAndInject"
    );
    let reqs = backend2.0.recorded_requests();
    assert!(
        reqs.iter().any(|r| r.step_id.0.starts_with("shadow-consult:")),
        "shadow consult step must actually execute for large-window slump escalation"
    );
    actor2.shutdown().await.unwrap();
}
