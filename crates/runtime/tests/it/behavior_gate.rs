//! The gate that first hints and then once rejects a call that gets nowhere.

use std::sync::{Arc, Mutex};

use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::behavior_gate::{
    apply_hint_to_output, ActionSignature, BehaviorGate, GatePhase, PreExecDecision, PrecheckContext, RuleId,
    RuleState, BEHAVIOR_SOFT_REJECT_CODE, DEFAULT_GRACE_DURATION_MS, MICRO_HINT_MAX_PER_SESSION,
};
use harness_runtime::{
    BehaviorSoftReject, RuntimeBackend, SessionActorConfig, SessionActorHandle, SlumpSignal, SoftGateHint,
    TierRouterConfig, ToolExecResult, TurnRequest,
};
use harness_types::features::AntiSlumpMode;
use harness_types::tool_schema::tool_surface_for_features;
use harness_types::{
    CallId, FeaturePreset, HarnessFeatures, HarnessFeaturesPatch, PreparedRequest, ProviderError, ProviderId,
    RequestCapabilities, SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::stored_config;

const SESSION: &str = "session";
const PLAIN: PreExecDecision = PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None };
const RETRY: PreExecDecision = PreExecDecision::Allow { consumed_retry_grant: true, pending_hint: None };

fn soft_gate_on() -> HarnessFeatures {
    let mut features = HarnessFeatures::ultra_saver();
    features.soft_gate = true;
    features
}

/// A gate that is switched on, with one rule under test.
struct Subject {
    features: HarnessFeatures,
    gate: BehaviorGate,
    rule: RuleId,
}

impl Subject {
    fn new(rule: RuleId) -> Self {
        Self { features: soft_gate_on(), gate: BehaviorGate::new(), rule }
    }

    /// The rule hinted at `at_ms` and rejected one second later: one retry is free now.
    fn after_reject(rule: RuleId, action: &ActionSignature, at_ms: u64) -> Self {
        let mut subject = Self::new(rule);
        assert_eq!(hint_of(subject.hit(action, at_ms)).phase, GatePhase::Warned);
        let second = subject.hit(action, at_ms + 1_000);
        assert!(matches!(second, PreExecDecision::BehaviorSoftReject(_)), "{second:?}");
        subject
    }

    /// A call the rule applies to.
    fn hit(&mut self, action: &ActionSignature, at_ms: u64) -> PreExecDecision {
        self.check(action, true, PrecheckContext::ok(at_ms))
    }

    fn check(&mut self, action: &ActionSignature, applies: bool, context: PrecheckContext) -> PreExecDecision {
        self.gate.evaluate_pre_exec(
            &self.features,
            SESSION,
            self.rule.clone(),
            action.clone(),
            applies,
            "do it another way",
            Some("h.grep({ context_lines: 4 })".to_owned()),
            context,
        )
    }

    fn state(&self) -> &RuleState {
        self.gate.state(SESSION, &self.rule).expect("the rule was hit")
    }
}

fn hint_of(decision: PreExecDecision) -> SoftGateHint {
    match decision {
        PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: Some(hint) } => hint,
        other => panic!("expected a hint, got {other:?}"),
    }
}

#[test]
fn the_first_hit_hints_and_the_second_is_rejected_before_it_runs() {
    let action = ActionSignature::new("read_file", "src/lib.rs");
    let mut subject = Subject::new(RuleId::NoStateChangeRepeat);
    let hint = hint_of(subject.hit(&action, 1_000));
    assert_eq!(hint.phase, GatePhase::Warned);
    let output = apply_hint_to_output(&subject.features, r#"{"ok":true}"#, Some(&hint), false);
    let output: Value = serde_json::from_str(&output).expect("valid json");
    assert_eq!(output["ok"], true);
    assert_eq!(output["_harness_hint"]["rule"], "no_state_change_repeat");

    match subject.hit(&action, 2_000) {
        PreExecDecision::BehaviorSoftReject(reject) => {
            assert_eq!(reject.code, BEHAVIOR_SOFT_REJECT_CODE);
            assert_eq!(reject.rule_id, RuleId::NoStateChangeRepeat);
            // The model reads this text: it has to say that the same call works now, and for how long.
            assert!(reject.retry_hint.contains("send it again"), "{}", reject.retry_hint);
            assert!(reject.retry_hint.contains(" 30 minutes"), "{}", reject.retry_hint);
        }
        other => panic!("expected a soft reject, got {other:?}"),
    }
    assert_eq!(subject.state().phase, GatePhase::PendingRetry);
}

/// The model may correct the arguments: the retry has to be the same kind of call, not the same bytes.
#[test]
fn a_retry_uses_the_grant_and_starts_the_grace_period() {
    let mut subject =
        Subject::after_reject(RuleId::HighContextStall, &ActionSignature::new("bash_exec", "cargo test"), 10_000);
    assert_eq!(subject.hit(&ActionSignature::new("bash_exec", "cargo test --lib"), 12_000), RETRY);
    let state = subject.state();
    assert_eq!(state.phase, GatePhase::Grace);
    assert!(state.pending_retry.is_none());
    assert_eq!(state.grace_until_ms, Some(12_000 + DEFAULT_GRACE_DURATION_MS));
}

#[test]
fn a_retry_without_a_rationale_keeps_the_grant() {
    let action = ActionSignature::new("edit_file", "src/main.rs");
    let mut subject = Subject::after_reject(RuleId::NoStateChangeRepeat, &action, 1_000);
    let incomplete = PrecheckContext { params_and_rationale_ok: false, ..PrecheckContext::ok(3_000) };
    assert_eq!(subject.check(&action, true, incomplete), PreExecDecision::BlockedByParamsOrRationale);
    assert!(subject.state().pending_retry.is_some());

    assert_eq!(subject.hit(&action, 4_000), RETRY);
    assert_eq!(subject.state().phase, GatePhase::Grace);
}

#[test]
fn a_grant_does_not_open_a_call_the_permissions_forbid() {
    let action = ActionSignature::new("edit_file", "protected/secret.key");
    let mut subject = Subject::after_reject(RuleId::NoStateChangeRepeat, &action, 1_000);
    let forbidden = PrecheckContext { permission_ok: false, ..PrecheckContext::ok(3_000) };
    assert_eq!(subject.check(&action, true, forbidden), PreExecDecision::BlockedBySafetyOrPermission);
    assert_eq!(subject.state().phase, GatePhase::PendingRetry);
}

#[test]
fn parallel_calls_use_a_grant_once_and_others_leave_it_alone() {
    let action = ActionSignature::new("bash_exec", "pytest");
    let mut subject = Subject::after_reject(RuleId::HighContextStall, &action, 1_000);
    let other = ActionSignature::new("read_file", "README.md");
    assert_eq!(subject.check(&other, false, PrecheckContext::ok(2_500)), PLAIN);
    assert!(subject.state().pending_retry.is_some());

    assert_eq!(subject.hit(&action, 3_000), RETRY);
    let second = subject.hit(&action, 3_001);
    assert!(matches!(second, PreExecDecision::Allow { consumed_retry_grant: false, .. }), "{second:?}");
}

/// A script has done part of its work by then: a reject in the middle would leave it half done.
#[test]
fn a_call_inside_a_script_is_never_rejected() {
    let action = ActionSignature::new("edit_file", "src/a.rs");
    let mut subject = Subject::new(RuleId::NoStateChangeRepeat);
    hint_of(subject.hit(&action, 1_000));
    let inner = PrecheckContext { in_ptc_inner: true, ..PrecheckContext::ok(2_000) };
    assert_eq!(subject.check(&action, true, inner), PLAIN);
}

#[test]
fn the_grace_period_hints_but_does_not_reject() {
    let action = ActionSignature::new("bash_exec", "npm test");
    let mut subject = Subject::after_reject(RuleId::HighContextStall, &action, 8_000);
    assert_eq!(subject.hit(&action, 10_000), RETRY);
    for later in [60_000, 600_000, 1_799_000] {
        assert_eq!(hint_of(subject.hit(&action, 10_000 + later)).phase, GatePhase::Grace);
    }
}

#[test]
fn after_the_grace_period_the_rule_hints_before_it_rejects_again() {
    let action = ActionSignature::new("bash_exec", "cargo check");
    let mut subject = Subject::after_reject(RuleId::HighContextStall, &action, 1_000);
    assert_eq!(subject.hit(&action, 3_000), RETRY);

    let expired = 3_000 + DEFAULT_GRACE_DURATION_MS + 1;
    assert_eq!(hint_of(subject.hit(&action, expired)).phase, GatePhase::Warned);
    let again = subject.hit(&action, expired + 1_000);
    assert!(matches!(again, PreExecDecision::BehaviorSoftReject(_)), "{again:?}");
}

#[test]
fn a_grant_nobody_used_expires_and_the_rule_starts_over() {
    const WEEK_MS: u64 = 7 * 24 * 60 * 60 * 1000;
    let mut subject =
        Subject::after_reject(RuleId::NoStateChangeRepeat, &ActionSignature::new("read_file", "old.rs"), 1_000);
    let new_task = ActionSignature::new("read_file", "new_task.rs");
    assert_eq!(hint_of(subject.hit(&new_task, WEEK_MS)).phase, GatePhase::Warned);
    let again = subject.hit(&new_task, WEEK_MS + 5_000);
    assert!(matches!(again, PreExecDecision::BehaviorSoftReject(_)), "{again:?}");
}

#[test]
fn a_user_who_forbids_delegation_hears_nothing_about_it() {
    let action = ActionSignature::new("subagent", "explore");
    let mut subject = Subject::new(RuleId::SubagentDelegation);
    for second in 1..=5 {
        let context = PrecheckContext { user_forbids_delegation: true, ..PrecheckContext::ok(second * 1_000) };
        assert_eq!(subject.check(&action, true, context), PLAIN);
    }
}

#[test]
fn a_read_only_request_switches_off_the_stall_rule_alone() {
    let action = ActionSignature::new("run_code", "read");
    let mut subject = Subject::new(RuleId::HighContextStall);
    let context = |second: u64| PrecheckContext { user_readonly_intent: true, ..PrecheckContext::ok(second * 1_000) };
    for second in 1..=5 {
        assert_eq!(subject.check(&action, true, context(second)), PLAIN);
    }
    subject.rule = RuleId::NoStateChangeRepeat;
    hint_of(subject.check(&action, true, context(5)));
}

/// A backend that runs its tools itself and reports `results` with the first step.
struct NativeToolBackend {
    fake: FakeBackend,
    results: Mutex<Vec<(CallId, String, ToolExecResult)>>,
}

impl NativeToolBackend {
    fn new(result: &ToolExecResult) -> Arc<Self> {
        let results = ["c1", "c2"].map(|id| (CallId::new(id), "bash".to_owned(), result.clone()));
        let backend = Self { fake: FakeBackend::default(), results: Mutex::new(results.into()) };
        backend.fake.push_scripts([FakeStepScript::text("two bad calls"), FakeStepScript::text("next turn")]);
        Arc::new(backend)
    }
}

impl RuntimeBackend for NativeToolBackend {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::default()
    }

    fn take_completed_tools(&self, _: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        std::mem::take(&mut *self.results.lock().unwrap())
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(request, cancel)
    }
}

/// A session on the low tier that moves up to med when tools keep failing.
fn low_tier_with_slump_guard() -> SessionActorConfig {
    let mut features = soft_gate_on();
    features.enable_anti_slump = true;
    features.anti_slump_mode = AntiSlumpMode::Borrow;
    let session = SessionId::new(SESSION);
    let binding = |(tier, model): (Tier, &str)| TierBindingInfo {
        tier,
        primary: TierBindingTarget {
            provider_id: ProviderId::new("test"),
            model_id: model.to_owned(),
            default_thinking: ThinkingLevel::Off,
        },
        fallback: None,
    };
    let router = TierRouterConfig {
        session_id: session.clone(),
        baseline_tier: Tier::Low,
        tier_bindings: [(Tier::Low, "low"), (Tier::Med, "med")].map(binding).into(),
        enabled_pool: vec![],
    };
    stored_config(session, features, router)
}

#[tokio::test]
async fn a_soft_reject_does_not_count_as_a_failed_tool() {
    let reject = BehaviorSoftReject {
        code: BEHAVIOR_SOFT_REJECT_CODE.to_owned(),
        rule_id: RuleId::HighContextStall,
        message: "soft reject".to_owned(),
        retry_hint: "retry".to_owned(),
        signature: ActionSignature::new("bash_exec", "test"),
        grant_id: 1,
    };
    let failure = ToolExecResult {
        is_error: true,
        slump_signal: Some(SlumpSignal::BashNonZeroExit { exit_code: 2 }),
        ..ToolExecResult::ok_readonly("exit 2")
    };
    for (result, escalations, next_tier) in
        [(ToolExecResult::behavior_soft_reject(&reject), 0, Tier::Low), (failure, 1, Tier::Med)]
    {
        let backend = NativeToolBackend::new(&result);
        let actor =
            SessionActorHandle::spawn(low_tier_with_slump_guard(), backend, Arc::new(FakeToolRunner::new())).unwrap();
        let first = actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
        assert_eq!(first.slump_escalations.len(), escalations, "{}", result.output);
        let second = actor.submit_turn(TurnRequest::new("turn 2")).await.unwrap();
        assert_eq!(second.effective_target.tier, next_tier, "{}", result.output);
        actor.shutdown().await.unwrap();
    }
}

#[test]
fn a_hint_keeps_the_output_valid_json_and_is_added_once() {
    let mut subject = Subject::new(RuleId::MicroHintOnly);
    let hint = hint_of(subject.hit(&ActionSignature::new("grep_search", "src/"), 1_000));
    let raw = r#"{"matches":3,"file":"a.rs"}"#;
    let first = apply_hint_to_output(&subject.features, raw, Some(&hint), false);
    let parsed: Value = serde_json::from_str(&first).expect("valid json");
    assert_eq!(parsed["matches"], 3);
    assert_eq!(parsed["_harness_hint"]["rule"], "micro_hint_only");
    for is_replay in [true, false] {
        assert_eq!(apply_hint_to_output(&subject.features, &first, Some(&hint), is_replay), first);
    }
}

#[test]
fn a_gate_that_is_switched_off_changes_neither_output_nor_tools() {
    assert!(HarnessFeatures::default().soft_gate);
    assert!(HarnessFeatures::ultra_saver().soft_gate);
    assert!(!HarnessFeatures::balanced().soft_gate);
    assert!(!HarnessFeatures::vanilla_classic().soft_gate);
    assert!(!HarnessFeatures::from_preset(FeaturePreset::Balanced).soft_gate);

    let on = HarnessFeatures::default();
    let mut off = on.clone();
    off.apply_patch(&HarnessFeaturesPatch { soft_gate: Some(false), ..Default::default() });
    assert!(!off.soft_gate);
    // The tools are part of the cached prefix.
    assert_eq!(tool_surface_for_features(&off), tool_surface_for_features(&on));

    let mut subject = Subject::new(RuleId::HighContextStall);
    subject.features = off;
    assert_eq!(subject.hit(&ActionSignature::new("bash_exec", "ls"), 1_000), PreExecDecision::Disabled);
    let raw = r#"{"a":1,"b":"raw"}"#;
    let hint = SoftGateHint {
        rule_id: RuleId::HighContextStall,
        phase: GatePhase::Warned,
        message: "should not appear".to_owned(),
        suggested_api: None,
    };
    assert_eq!(apply_hint_to_output(&subject.features, raw, Some(&hint), false), raw);
}

#[test]
fn small_habits_get_a_few_hints_and_no_reject() {
    let action = ActionSignature::new("grep_search", "src/");
    let mut subject = Subject::new(RuleId::MicroHintOnly);
    for hit in 0..5 {
        let decision = subject.hit(&action, 1_000 + u64::from(hit) * 1_000);
        if hit < MICRO_HINT_MAX_PER_SESSION {
            hint_of(decision);
        } else {
            assert_eq!(decision, PLAIN, "hit {hit}");
        }
    }
    assert_eq!(subject.state().streak, 5);
    assert_eq!(subject.state().hint_emit_count, MICRO_HINT_MAX_PER_SESSION);
}

#[test]
fn a_better_call_ends_the_streak() {
    let mut subject = Subject::new(RuleId::NoStateChangeRepeat);
    subject.hit(&ActionSignature::new("read_file", "big.rs"), 10_000);
    assert_eq!(subject.state().streak, 1);
    subject.gate.record_positive_adoption(SESSION, &RuleId::NoStateChangeRepeat);
    assert_eq!(subject.state().streak, 0);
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

#[test]
fn behavior_gate_matches_an_action_key_only_at_a_separator() {
    assert!(
        ActionSignature::new("bash_exec", "cargo test").matches(&ActionSignature::new("bash_exec", "cargo test --lib"))
    );
    assert!(ActionSignature::new("grep_search", "src/").matches(&ActionSignature::new("grep_search", "src/lib.rs")));
    assert!(
        ActionSignature::new("read_file", "src/lib.rs").matches(&ActionSignature::new("read_file", "src/lib.rs:10-20"))
    );
    assert!(
        !ActionSignature::new("read_file", "src/app").matches(&ActionSignature::new("read_file", "src/app_v2.rs")),
        "prefix without separator must NOT match sibling path"
    );
    assert!(
        !ActionSignature::new("read_file", "").matches(&ActionSignature::new("read_file", "src/a.rs")),
        "empty key must NOT wildcard-match non-empty path"
    );
}
