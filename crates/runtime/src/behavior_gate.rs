//! Soft gate: reminds the model of an unproductive habit, and rejects a call at most once.
//!
//! - No permanent penalty: every state expires.
//! - It never cuts a stream and never interrupts a running `run_code` program.
//! - Order before a tool runs: permission and path checks, arguments, this gate, the tool.
//! - A soft reject is not a tool error: it does not count for `observe_tool_slump`, and a subagent
//!   started through `execute_observed` never sees it.

use std::collections::{HashMap, HashSet, VecDeque};

use harness_types::HarnessFeatures;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Default 30-minute grace period in milliseconds.
pub const DEFAULT_GRACE_DURATION_MS: u64 = 30 * 60 * 1000;
/// Default 60-minute rolling hit window in milliseconds.
pub const DEFAULT_ROLLING_WINDOW_MS: u64 = 60 * 60 * 1000;
/// Default 5-minute retry grant TTL in milliseconds.
pub const DEFAULT_RETRY_GRANT_TTL_MS: u64 = 5 * 60 * 1000;
/// Canonical soft-reject code.
pub const BEHAVIOR_SOFT_REJECT_CODE: &str = "BEHAVIOR_SOFT_REJECT";
/// Hits in a row, inside the rolling window, that turn a warning into a soft reject.
const SOFT_REJECT_HITS: u32 = 2;
/// Max bounded plain-text hint length in chars.
pub const MAX_TEXT_HINT_CHARS: usize = 240;
/// Max MicroHintOnly hints injected per session.
pub const MICRO_HINT_MAX_PER_SESSION: u32 = 3;

/// Behavior gate rule identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleId {
    /// High-context long-session stall.
    HighContextStall,
    /// Reproducible no-state-change repeat.
    NoStateChangeRepeat,
    /// Subagent delegation stall.
    SubagentDelegation,
    /// Hint-only micro-behavior.
    MicroHintOnly,
}

impl RuleId {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HighContextStall => "high_context_stall",
            Self::NoStateChangeRepeat => "no_state_change_repeat",
            Self::SubagentDelegation => "subagent_delegation",
            Self::MicroHintOnly => "micro_hint_only",
        }
    }

    /// Micro habits only ever get a hint.
    fn allows_soft_reject(&self) -> bool {
        !matches!(self, Self::MicroHintOnly)
    }
}

/// Gate phase per session_id × RuleId.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePhase {
    #[default]
    Normal,
    Warned,
    PendingRetry,
    Grace,
}

/// Logical action signature.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActionSignature {
    pub logical_category: String,
    pub controlled_params_key: String,
}

impl ActionSignature {
    pub fn new(logical_category: impl Into<String>, controlled_params_key: impl Into<String>) -> Self {
        Self { logical_category: logical_category.into(), controlled_params_key: controlled_params_key.into() }
    }

    /// The same kind of action on the same target, or on one inside it at a path or word boundary.
    /// The model may add or correct arguments, but `src/app` never matches `src/app_v2.rs` and an
    /// empty key matches nothing else.
    pub fn matches(&self, other: &Self) -> bool {
        if self.logical_category != other.logical_category {
            return false;
        }
        Self::params_key_compatible(&self.controlled_params_key, &other.controlled_params_key)
    }

    fn params_key_compatible(a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        if a.is_empty() || b.is_empty() {
            return false;
        }
        let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
        let Some(rest) = long.strip_prefix(short) else {
            return false;
        };
        const SEPS: [char; 6] = ['/', '\\', ' ', ':', '#', '?'];
        short.ends_with(SEPS) || rest.starts_with(SEPS)
    }
}

/// One-time bounded retry grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRetryGrant {
    pub grant_id: u64,
    pub rule_id: RuleId,
    pub signature: ActionSignature,
    pub expires_at_ms: u64,
}

/// Per (session_id, RuleId) state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleState {
    pub phase: GatePhase,
    pub recent_hits: VecDeque<u64>,
    pub streak: u32,
    pub pending_retry: Option<PendingRetryGrant>,
    pub grace_until_ms: Option<u64>,
    pub last_warned_ms: Option<u64>,
    #[serde(default)]
    pub hint_emit_count: u32,
}

/// Brief actionable hint attached to tool result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftGateHint {
    pub rule_id: RuleId,
    pub phase: GatePhase,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_api: Option<String>,
}

/// Independent soft-reject outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BehaviorSoftReject {
    pub code: String,
    pub rule_id: RuleId,
    pub message: String,
    pub retry_hint: String,
    pub signature: ActionSignature,
    pub grant_id: u64,
}

/// Pre-execution check context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrecheckContext {
    pub permission_ok: bool,
    pub params_and_rationale_ok: bool,
    /// Inside PTC `run_code` batch.
    pub in_ptc_inner: bool,
    /// User explicitly forbids delegation.
    pub user_forbids_delegation: bool,
    /// User explicitly asked for a read-only session.
    pub user_readonly_intent: bool,
    pub now_ms: u64,
}

impl PrecheckContext {
    pub fn ok(now_ms: u64) -> Self {
        Self {
            permission_ok: true,
            params_and_rationale_ok: true,
            in_ptc_inner: false,
            user_forbids_delegation: false,
            user_readonly_intent: false,
            now_ms,
        }
    }
}

/// Pre-execution evaluation decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreExecDecision {
    /// `features.soft_gate` is off: no state and no output changes.
    Disabled,
    /// Permission or path check failed. Never spends a retry grant, never becomes a soft reject.
    BlockedBySafetyOrPermission,
    /// Invalid arguments. Never spends a retry grant.
    BlockedByParamsOrRationale,
    /// Run the tool. May have spent the one-time retry grant, or carry a hint for the result.
    Allow { consumed_retry_grant: bool, pending_hint: Option<SoftGateHint> },
    /// Rejected once before it ran, without side effects.
    BehaviorSoftReject(BehaviorSoftReject),
}

/// One model decision can fan out into many concurrent tool calls. Capture the
/// preceding streak at admission so completion order cannot trigger a mid-batch hint.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ResponseProgress {
    context_window: Option<u64>,
    sdk_batch: Option<(String, String)>,
    preceding_steps: u32,
    counted: bool,
    advised: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct WindowProgress {
    epoch: u64,
    sdk_native: Option<String>,
    stall_advised: bool,
}

/// D4 Dynamic Soft Gate state machine.
#[derive(Clone, Debug, Default)]
pub struct BehaviorGate {
    states: HashMap<(String, RuleId), RuleState>,
    next_grant_id: u64,
    no_write_streak: HashMap<String, u32>,
    seen_since_write: HashMap<String, HashSet<String>>,
    responses: HashMap<String, ResponseProgress>,
    windows: HashMap<String, WindowProgress>,
}

// JSON keys cannot represent (session, rule) tuples or custom-rule variants.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct HotGateState {
    states: Vec<((String, RuleId), RuleState)>,
    /// Always empty; builds before 1.0 refuse a manifest without the field.
    #[serde(default)]
    policies: Vec<Value>,
    next_grant_id: u64,
    no_write_streak: HashMap<String, u32>,
    seen_since_write: HashMap<String, HashSet<String>>,
    #[serde(default)]
    responses: HashMap<String, ResponseProgress>,
    #[serde(default)]
    windows: HashMap<String, WindowProgress>,
}

/// The key of a tool call holds its whole arguments. A read-only session never clears the set, so a
/// long key is kept as its hash.
fn bounded_key(key: String) -> String {
    const LONGEST: usize = 96;
    if key.len() <= LONGEST {
        key
    } else {
        blake3::hash(key.as_bytes()).to_hex().to_string()
    }
}

impl BehaviorGate {
    pub(crate) fn hot_state(&self) -> HotGateState {
        HotGateState {
            states: self.states.clone().into_iter().collect(),
            policies: Vec::new(),
            next_grant_id: self.next_grant_id,
            no_write_streak: self.no_write_streak.clone(),
            seen_since_write: self.seen_since_write.clone(),
            responses: self.responses.clone(),
            windows: self.windows.clone(),
        }
    }
    pub(crate) fn restore_hot(&mut self, s: HotGateState) {
        self.states = s.states.into_iter().collect();
        self.next_grant_id = s.next_grant_id;
        self.no_write_streak = s.no_write_streak;
        self.seen_since_write = s
            .seen_since_write
            .into_iter()
            .map(|(session, keys)| (session, keys.into_iter().map(bounded_key).collect()))
            .collect();
        self.responses = s.responses;
        self.windows = s.windows;
    }
}
impl BehaviorGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self, session_id: &str, rule_id: &RuleId) -> Option<&RuleState> {
        self.states.get(&(session_id.to_owned(), rule_id.clone()))
    }

    /// Decides about one call before it runs. The checks below keep their order.
    pub fn evaluate_pre_exec(
        &mut self,
        features: &HarnessFeatures,
        session_id: &str,
        rule_id: RuleId,
        signature: ActionSignature,
        hit_detected: bool,
        hint_message: impl Into<String>,
        suggested_api: Option<String>,
        ctx: PrecheckContext,
    ) -> PreExecDecision {
        if !features.soft_gate {
            return PreExecDecision::Disabled;
        }
        // Permission and path checks, then arguments, then this gate.
        if !ctx.permission_ok {
            return PreExecDecision::BlockedBySafetyOrPermission;
        }
        if !ctx.params_and_rationale_ok {
            return PreExecDecision::BlockedByParamsOrRationale;
        }
        // An `h.*` call inside a running `run_code` program is never rejected half way.
        if ctx.in_ptc_inner {
            return PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None };
        }

        let key = (session_id.to_owned(), rule_id.clone());
        let state = self.states.entry(key).or_default();

        if let Some(grant) = &state.pending_retry {
            if ctx.now_ms >= grant.expires_at_ms {
                state.pending_retry = None;
                if state.phase == GatePhase::PendingRetry {
                    state.phase = GatePhase::Warned;
                }
            }
        }

        // After the grace period old hits no longer count, so the next one only warns again.
        if state.phase == GatePhase::Grace {
            if let Some(until) = state.grace_until_ms {
                if ctx.now_ms >= until {
                    state.phase = GatePhase::Normal;
                    state.grace_until_ms = None;
                    state.streak = 0;
                    state.recent_hits.clear();
                }
            }
        }

        // Only a matching call spends the grant; an unrelated parallel call leaves it in place.
        if state.phase == GatePhase::PendingRetry {
            if let Some(grant) = state.pending_retry.as_ref() {
                if grant.signature.matches(&signature) {
                    let _consumed = state.pending_retry.take();
                    state.phase = GatePhase::Grace;
                    state.grace_until_ms = Some(ctx.now_ms.saturating_add(DEFAULT_GRACE_DURATION_MS));
                    state.streak = 0;
                    state.recent_hits.clear();
                    return PreExecDecision::Allow { consumed_retry_grant: true, pending_hint: None };
                } else {
                    return PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None };
                }
            } else {
                state.phase = GatePhase::Warned;
            }
        }

        if ctx.user_forbids_delegation && rule_id == RuleId::SubagentDelegation {
            return PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None };
        }

        // A read-only task has nothing to write, so steps without a write are not a stall.
        if ctx.user_readonly_intent && rule_id == RuleId::HighContextStall {
            return PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None };
        }

        if !hit_detected {
            return PreExecDecision::Allow { consumed_retry_grant: false, pending_hint: None };
        }

        let window_start = ctx.now_ms.saturating_sub(DEFAULT_ROLLING_WINDOW_MS);
        while let Some(&front) = state.recent_hits.front() {
            if front < window_start {
                state.recent_hits.pop_front();
            } else {
                break;
            }
        }
        // No hit left in the window (a new task the next day): start again with a warning.
        if state.recent_hits.is_empty() && state.phase == GatePhase::Warned {
            state.phase = GatePhase::Normal;
            state.streak = 0;
        }
        state.recent_hits.push_back(ctx.now_ms);
        state.streak = state.streak.saturating_add(1);

        let hint_msg = hint_message.into();
        let make_hint = |phase: GatePhase| SoftGateHint {
            rule_id: rule_id.clone(),
            phase,
            message: hint_msg.clone(),
            suggested_api: suggested_api.clone(),
        };

        let take_hint_slot = |rule: &RuleId, st: &mut RuleState| -> bool {
            if *rule == RuleId::MicroHintOnly && st.hint_emit_count >= MICRO_HINT_MAX_PER_SESSION {
                return false;
            }
            st.hint_emit_count = st.hint_emit_count.saturating_add(1);
            true
        };

        match state.phase {
            GatePhase::Grace => {
                // Hints stay possible during the grace period, a second reject does not.
                let pending_hint = take_hint_slot(&rule_id, state).then(|| make_hint(GatePhase::Grace));
                PreExecDecision::Allow { consumed_retry_grant: false, pending_hint }
            }
            GatePhase::Normal => {
                state.phase = GatePhase::Warned;
                state.last_warned_ms = Some(ctx.now_ms);
                let pending_hint = take_hint_slot(&rule_id, state).then(|| make_hint(GatePhase::Warned));
                PreExecDecision::Allow { consumed_retry_grant: false, pending_hint }
            }
            GatePhase::Warned => {
                if rule_id.allows_soft_reject()
                    && state.streak >= SOFT_REJECT_HITS
                    && state.recent_hits.len() as u32 >= SOFT_REJECT_HITS
                {
                    self.next_grant_id = self.next_grant_id.saturating_add(1);
                    let grant_id = self.next_grant_id;
                    state.phase = GatePhase::PendingRetry;
                    state.pending_retry = Some(PendingRetryGrant {
                        grant_id,
                        rule_id: rule_id.clone(),
                        signature: signature.clone(),
                        expires_at_ms: ctx.now_ms.saturating_add(DEFAULT_RETRY_GRANT_TTL_MS),
                    });
                    PreExecDecision::BehaviorSoftReject(BehaviorSoftReject {
                        code: BEHAVIOR_SOFT_REJECT_CODE.to_owned(),
                        rule_id,
                        message: hint_msg,
                        retry_hint: "如需继续原操作，请直接重试同类调用即可放行并进入 30 分钟宽限期。".to_owned(),
                        signature,
                        grant_id,
                    })
                } else {
                    let pending_hint = take_hint_slot(&rule_id, state).then(|| make_hint(GatePhase::Warned));
                    PreExecDecision::Allow { consumed_retry_grant: false, pending_hint }
                }
            }
            GatePhase::PendingRetry => unreachable!("handled above"),
        }
    }

    /// The model switched to the better way: its streak for this rule starts over.
    pub fn record_positive_adoption(&mut self, session_id: &str, rule_id: &RuleId) {
        if let Some(state) = self.states.get_mut(&(session_id.to_owned(), rule_id.clone())) {
            state.streak = 0;
        }
    }

    pub fn begin_model_response(&mut self, session: &str, context_window: Option<u64>, epoch: u64) {
        if context_window.is_some_and(|w| w > 0) {
            let window = self.windows.entry(session.to_owned()).or_default();
            if window.epoch != epoch {
                *window = WindowProgress { epoch, ..Default::default() };
            }
        } else {
            self.windows.remove(session);
        }
        self.open_response(session, context_window);
    }

    fn open_response(&mut self, session: &str, context_window: Option<u64>) {
        self.responses.insert(
            session.to_owned(),
            ResponseProgress {
                context_window: context_window.filter(|w| *w > 0),
                preceding_steps: self.no_write_streak(session),
                ..Default::default()
            },
        );
    }

    /// A single SDK step may contain multiple model messages. Use the identity
    /// observed by the bridge, not tool call IDs or changes in token counts.
    pub fn observe_sdk_batch(&mut self, session: &str, batch: &(String, String)) {
        let Some(progress) = self.responses.get(session) else { return };
        if progress.sdk_batch.as_ref() == Some(batch) {
            return;
        }
        let window = progress.context_window;
        let state = self.windows.entry(session.to_owned()).or_default();
        if state.sdk_native.as_ref() != Some(&batch.0) {
            state.sdk_native = Some(batch.0.clone());
            state.stall_advised = false;
        }
        self.open_response(session, window);
        self.responses.get_mut(session).unwrap().sdk_batch = Some(batch.clone());
    }

    pub fn finish_model_turn(&mut self, session: &str) {
        self.responses.remove(session);
    }

    /// Known windows scale with their actual capacity. Keep the legacy absolute
    /// thresholds only for adapters that cannot report a window.
    pub fn stalled(&self, session: &str, context: u64, rule: &RuleId) -> bool {
        let (steps, percent, fallback) = match rule {
            RuleId::HighContextStall => (6, 70u128, 90_000),
            RuleId::SubagentDelegation => (8, 50, 60_000),
            _ => return false,
        };
        let response = self.responses.get(session);
        let previous = response.map_or_else(|| self.no_write_streak(session), |r| r.preceding_steps);
        previous >= steps
            && response
                .and_then(|r| r.context_window)
                .map_or(context >= fallback, |limit| u128::from(context) * 100 >= u128::from(limit) * percent)
    }

    /// Permit at most one macro reminder per decision, not one per parallel
    /// tool. A consumed grant already delivered its grace hint.
    pub fn claim_advisory(&mut self, session: &str, rule: &RuleId, now_ms: u64) -> bool {
        if self.state(session, rule).is_some_and(|state| {
            state.phase == GatePhase::Grace && state.grace_until_ms.is_some_and(|until| now_ms < until)
        }) {
            return false;
        }
        let Some(response) = self.responses.get_mut(session) else { return true };
        if response.advised {
            return false;
        }
        if *rule == RuleId::HighContextStall
            && self.windows.get_mut(session).is_some_and(|w| std::mem::replace(&mut w.stall_advised, true))
        {
            return false;
        }
        response.advised = true;
        true
    }

    /// A newly observed file revision/range or search result is progress.
    /// Use a separate key namespace so observation cannot grant tool retries.
    pub fn record_read_progress(&mut self, session: &str, fingerprint: &str) {
        let Some(response) = self.responses.get_mut(session) else { return };
        if self.seen_since_write.entry(session.to_owned()).or_default().insert(format!("observed:{fingerprint}")) {
            response.preceding_steps = 0;
            let streak = self.no_write_streak.entry(session.to_owned()).or_default();
            *streak = (*streak).min(u32::from(response.counted));
            self.record_positive_adoption(session, &RuleId::HighContextStall);
            self.record_positive_adoption(session, &RuleId::SubagentDelegation);
        }
    }

    /// One increment per response; legacy callers without a boundary continue
    /// to count single calls. Never undo a sibling write in the same response.
    pub fn record_no_write_step(&mut self, session_id: &str) -> u32 {
        let entry = self.no_write_streak.entry(session_id.to_owned()).or_insert(0);
        if self.responses.get_mut(session_id).is_some_and(|r| std::mem::replace(&mut r.counted, true)) {
            return *entry;
        }
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Steps in a row without an effective file change.
    pub fn no_write_streak(&self, session_id: &str) -> u32 {
        self.no_write_streak.get(session_id).copied().unwrap_or(0)
    }

    /// An effective file change ends a stall and makes every earlier call worth repeating.
    pub fn record_effective_write(&mut self, session_id: &str) {
        if let Some(response) = self.responses.get_mut(session_id) {
            response.counted = true;
            response.preceding_steps = 0;
        }
        self.no_write_streak.insert(session_id.to_owned(), 0);
        self.seen_since_write.remove(session_id);
        self.record_positive_adoption(session_id, &RuleId::HighContextStall);
        self.record_positive_adoption(session_id, &RuleId::NoStateChangeRepeat);
    }

    /// Whether the same call already ran since the last effective file change.
    pub fn check_repeat_since_write(&self, session_id: &str, key: &str) -> bool {
        self.seen_since_write.get(session_id).is_some_and(|set| set.contains(&bounded_key(key.to_owned())))
    }

    /// Call this once the call may run, not after a soft reject: a rejected call did not run.
    pub fn record_executed_key(&mut self, session_id: &str, key: String) {
        self.seen_since_write.entry(session_id.to_owned()).or_default().insert(bounded_key(key));
    }

    /// The rule whose unexpired retry grant fits this call.
    pub fn has_matching_pending_retry(
        &self,
        session_id: &str,
        signature: &ActionSignature,
        now_ms: u64,
    ) -> Option<RuleId> {
        self.states.iter().find_map(|((sid, rule_id), state)| {
            if sid != session_id || state.phase != GatePhase::PendingRetry {
                return None;
            }
            let grant = state.pending_retry.as_ref()?;
            if now_ms >= grant.expires_at_ms {
                return None;
            }
            grant.signature.matches(signature).then(|| rule_id.clone())
        })
    }

    /// Judges a finished call. For hint-only rules, so it never rejects.
    pub fn evaluate_post_result(
        &mut self,
        features: &HarnessFeatures,
        session_id: &str,
        rule_id: RuleId,
        signature: ActionSignature,
        hit_detected: bool,
        hint_message: impl Into<String>,
        suggested_api: Option<String>,
        ctx: PrecheckContext,
    ) -> Option<SoftGateHint> {
        if !features.soft_gate {
            return None;
        }
        if !hit_detected {
            self.record_positive_adoption(session_id, &rule_id);
            return None;
        }
        match self.evaluate_pre_exec(features, session_id, rule_id, signature, true, hint_message, suggested_api, ctx) {
            PreExecDecision::Allow { pending_hint, .. } => pending_hint,
            _ => None,
        }
    }
}

/// Adds the hint to a tool result: as the field `_harness_hint` of a JSON object, else as a bounded
/// text line. With the gate off, or on replay, the result stays byte-identical.
pub fn apply_hint_to_output(
    features: &HarnessFeatures,
    output: &str,
    hint: Option<&SoftGateHint>,
    is_replay: bool,
) -> String {
    if !features.soft_gate || is_replay {
        return output.to_owned();
    }
    let Some(hint) = hint else {
        return output.to_owned();
    };

    if let Ok(mut val) = serde_json::from_str::<Value>(output) {
        if let Some(obj) = val.as_object_mut() {
            if obj.contains_key("_harness_hint") {
                return output.to_owned();
            }
            obj.insert(
                "_harness_hint".to_owned(),
                json!({
                    "rule": hint.rule_id.as_str(),
                    "phase": hint.phase,
                    "message": hint.message,
                    "suggested_api": hint.suggested_api,
                }),
            );
            return serde_json::to_string(&val).unwrap_or_else(|_| output.to_owned());
        }
    }

    if output.contains("[harness_hint:") {
        return output.to_owned();
    }
    let bounded_msg: String = hint.message.chars().take(MAX_TEXT_HINT_CHARS).collect();
    if output.is_empty() {
        format!("[harness_hint: {bounded_msg}]")
    } else {
        format!("{output}\n[harness_hint: {bounded_msg}]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_call_key_is_kept_at_a_fixed_size_and_still_matches() {
        let key = format!("bash:{{\"cmd\":\"{}\"}}", "x".repeat(4000));
        let mut gate = BehaviorGate::new();
        gate.record_executed_key("s", key.clone());
        assert!(gate.check_repeat_since_write("s", &key));
        assert!(!gate.check_repeat_since_write("s", &format!("{key} ")));
        assert!(serde_json::to_string(&gate.hot_state()).unwrap().len() < 400);
    }

    /// A build before 1.0 writes these fields and refuses a manifest without `policies`.
    #[test]
    fn gate_state_moves_between_this_build_and_an_older_one() {
        let long = "y".repeat(500);
        let old = json!({
            "states": [[["s", "high_context_stall"], {
                "phase": "pending_retry", "recent_hits": [5], "streak": 2,
                "pending_retry": {"grant_id": 7, "rule_id": "high_context_stall",
                    "signature": {"logical_category": "read", "controlled_params_key": "src/a.rs"}, "expires_at_ms": 100},
                "grace_until_ms": null, "last_warned_ms": 5, "short_backoff_until_ms": null, "hint_emit_count": 1
            }]],
            "policies": [["micro_hint_only", {"allow_soft_reject": false, "hit_threshold": 2, "rolling_window_ms": 1,
                "grace_duration_ms": 1, "retry_grant_ttl_ms": 1, "short_backoff_ms": null}]],
            "next_grant_id": 7,
            "no_write_streak": {"s": 6},
            "seen_since_write": {"s": [long, "observed:short"]}
        });
        let mut gate = BehaviorGate::new();
        gate.restore_hot(serde_json::from_value(old).unwrap());
        let signature = ActionSignature::new("read", "src/a.rs");
        assert_eq!(gate.has_matching_pending_retry("s", &signature, 50), Some(RuleId::HighContextStall));
        assert_eq!(gate.no_write_streak("s"), 6);
        assert!(gate.check_repeat_since_write("s", &long));
        assert!(gate.check_repeat_since_write("s", "observed:short"));
        assert_eq!(serde_json::to_value(gate.hot_state()).unwrap()["policies"], json!([]));
    }
}
