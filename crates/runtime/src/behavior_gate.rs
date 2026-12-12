//! D4 动态软闸门离线状态机与跨后端事件规范化（路线图 §23、§24.3、§25.3）。
//! D4 Dynamic Soft Gate offline state machine and cross-backend event normalization.
//!
//! 设计约束（已封板）：
//! - 禁止永久惩罚字段（无 `permanently_disabled` 或永久黑名单）。
//! - 禁止流式主动断流与 `run_code` 执行中 JS 中断器。
//! - 前置严格次序：权限/路径安全校验 -> 参数结构 -> BehaviorGate -> 实际工具执行。
//! - `BehaviorSoftReject` 与 `ToolsError/PreflightFailed`、`observe_tool_slump`、子代理 `execute_observed` 完全隔离。

use std::collections::{HashMap, HashSet, VecDeque};

use harness_types::HarnessFeatures;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 默认 30 分钟宽限期（毫秒）/ Default 30-minute grace period in milliseconds.
pub const DEFAULT_GRACE_DURATION_MS: u64 = 30 * 60 * 1000;
/// 默认 60 分钟滚动命中窗口（毫秒）/ Default 60-minute rolling hit window in milliseconds.
pub const DEFAULT_ROLLING_WINDOW_MS: u64 = 60 * 60 * 1000;
/// 默认 5 分钟一次性重试放行凭证有效期（毫秒）/ Default 5-minute retry grant TTL in milliseconds.
pub const DEFAULT_RETRY_GRANT_TTL_MS: u64 = 5 * 60 * 1000;
/// 软拒绝规范码 / Canonical soft-reject code.
pub const BEHAVIOR_SOFT_REJECT_CODE: &str = "BEHAVIOR_SOFT_REJECT";
/// 纯文本有界提示最大长度（字符）/ Max bounded plain-text hint length in chars.
pub const MAX_TEXT_HINT_CHARS: usize = 240;
/// 每会话 MicroHintOnly 最大提示注入次数 / Max MicroHintOnly hints injected per session.
pub const MICRO_HINT_MAX_PER_SESSION: u32 = 3;

/// 软闸门规则标识 / Behavior gate rule identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleId {
    /// 高上下文长程主会话持续滞留（软拒绝白名单）/ High-context long-session stall.
    HighContextStall,
    /// 可复现的无状态变化重复调用（软拒绝白名单）/ Reproducible no-state-change repeat.
    NoStateChangeRepeat,
    /// 可委派任务滞留（受用户明确不委派指令约束）/ Subagent delegation stall.
    SubagentDelegation,
    /// 微观行为仅提示规则（如 `h.grep` 无上下文、单工具 `run_code`、重复测试）/ Hint-only micro-behavior.
    MicroHintOnly,
    /// 可扩展规则 / Custom rule identifier.
    Custom(String),
}

impl RuleId {
    pub fn as_str(&self) -> &str {
        match self {
            Self::HighContextStall => "high_context_stall",
            Self::NoStateChangeRepeat => "no_state_change_repeat",
            Self::SubagentDelegation => "subagent_delegation",
            Self::MicroHintOnly => "micro_hint_only",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn default_policy(&self) -> RulePolicy {
        match self {
            Self::MicroHintOnly => RulePolicy {
                allow_soft_reject: false,
                ..RulePolicy::default()
            },
            _ => RulePolicy::default(),
        }
    }
}

/// 规则策略配置（不含任何永久禁用开关）/ Per-rule policy (no permanent disable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulePolicy {
    /// 是否允许升级为顶层软拒绝（微观规则必须为 false）/ Whether soft-reject is allowed.
    pub allow_soft_reject: bool,
    /// 从 Warned 进入 PendingRetry 所需的连续命中次数 / Consecutive hits before soft-reject.
    pub hit_threshold: u32,
    /// 短滚动窗口（毫秒）/ Rolling hit window in milliseconds.
    pub rolling_window_ms: u64,
    /// 重试放行后的宽限时长（默认 30 分钟）/ Grace duration after retry consumption.
    pub grace_duration_ms: u64,
    /// 一次性放行凭证短有效期（毫秒）/ Retry grant TTL in milliseconds.
    pub retry_grant_ttl_ms: u64,
    /// 可选有界短期退避（绝非永久）/ Optional bounded temporary suppression, never permanent.
    pub short_backoff_ms: Option<u64>,
}

impl Default for RulePolicy {
    fn default() -> Self {
        Self {
            allow_soft_reject: true,
            hit_threshold: 2,
            rolling_window_ms: DEFAULT_ROLLING_WINDOW_MS,
            grace_duration_ms: DEFAULT_GRACE_DURATION_MS,
            retry_grant_ttl_ms: DEFAULT_RETRY_GRANT_TTL_MS,
            short_backoff_ms: None,
        }
    }
}

/// 状态机阶段（§23.3）/ Gate phase per session_id × RuleId.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePhase {
    #[default]
    Normal,
    Warned,
    PendingRetry,
    Grace,
}

/// 逻辑操作签名（不要求原始 JSON 字节级相同，允许模型按提示修正参数）/ Logical action signature.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ActionSignature {
    pub logical_category: String,
    pub controlled_params_key: String,
}

impl ActionSignature {
    pub fn new(
        logical_category: impl Into<String>,
        controlled_params_key: impl Into<String>,
    ) -> Self {
        Self {
            logical_category: logical_category.into(),
            controlled_params_key: controlled_params_key.into(),
        }
    }

    /// 同类逻辑操作且受控目标兼容即可匹配，允许模型补充/修正参数。
    /// Matches same logical category and compatible target key, allowing parameter refinement.
    pub fn matches(&self, other: &Self) -> bool {
        if self.logical_category != other.logical_category {
            return false;
        }
        self.controlled_params_key == other.controlled_params_key
            || other
                .controlled_params_key
                .starts_with(&self.controlled_params_key)
            || self
                .controlled_params_key
                .starts_with(&other.controlled_params_key)
    }
}

/// 一次性有界重试放行凭证（§23.4）/ One-time bounded retry grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRetryGrant {
    pub grant_id: u64,
    pub rule_id: RuleId,
    pub signature: ActionSignature,
    pub expires_at_ms: u64,
}

/// 每会话 × 规则的状态（无永久惩罚字段）/ Per (session_id, RuleId) state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleState {
    pub phase: GatePhase,
    pub recent_hits: VecDeque<u64>,
    pub streak: u32,
    pub pending_retry: Option<PendingRetryGrant>,
    pub grace_until_ms: Option<u64>,
    pub last_warned_ms: Option<u64>,
    pub short_backoff_until_ms: Option<u64>,
    #[serde(default)]
    pub hint_emit_count: u32,
}

/// 附加给模型的简短可操作提示 / Brief actionable hint attached to tool result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftGateHint {
    pub rule_id: RuleId,
    pub phase: GatePhase,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_api: Option<String>,
}

/// 独立行为软拒绝分类（不与 ToolsError/PreflightFailed 混淆）/ Independent soft-reject outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BehaviorSoftReject {
    pub code: String,
    pub rule_id: RuleId,
    pub message: String,
    pub retry_hint: String,
    pub signature: ActionSignature,
    pub grant_id: u64,
}

/// 前置校验上下文（严格按 §23.5 次序传入）/ Pre-execution check context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrecheckContext {
    pub permission_ok: bool,
    pub params_and_rationale_ok: bool,
    /// 是否处于 `compact_2` `run_code` 批次内部 `h.*` 调用中 / Inside PTC `run_code` batch.
    pub in_ptc_inner: bool,
    /// 用户是否明确要求由主模型亲自执行、不委派 / User explicitly forbids delegation.
    pub user_forbids_delegation: bool,
    /// 用户明确要求只读/只分析/只审查，不改文件 / User explicitly asked for a read-only session.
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

/// 前置评估决策 / Pre-execution evaluation decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreExecDecision {
    /// `features.soft_gate == false`：完全关闭，不改变任何状态或输出。
    Disabled,
    /// 权限/路径安全校验未通过：绝不消耗重试凭证，绝不转为 BehaviorSoftReject。
    BlockedBySafetyOrPermission,
    /// 参数结构校验未通过：绝不提前消耗重试凭证。
    BlockedByParamsOrRationale,
    /// 放行执行（可能原子消费了一次性重试凭证，或附带后置提示）。
    Allow {
        consumed_retry_grant: bool,
        pending_hint: Option<SoftGateHint>,
    },
    /// 顶层执行前软拒绝一次，无任何工具副作用。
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

/// D4 动态软闸门状态机 / D4 Dynamic Soft Gate state machine.
#[derive(Clone, Debug, Default)]
pub struct BehaviorGate {
    states: HashMap<(String, RuleId), RuleState>,
    policies: HashMap<RuleId, RulePolicy>,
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
    policies: Vec<(RuleId, RulePolicy)>,
    next_grant_id: u64,
    no_write_streak: HashMap<String, u32>,
    seen_since_write: HashMap<String, HashSet<String>>,
    #[serde(default)]
    responses: HashMap<String, ResponseProgress>,
    #[serde(default)]
    windows: HashMap<String, WindowProgress>,
}

impl BehaviorGate {
    pub(crate) fn hot_state(&self) -> HotGateState {
        HotGateState { states: self.states.clone().into_iter().collect(),
            policies: self.policies.clone().into_iter().collect(), next_grant_id: self.next_grant_id,
            no_write_streak: self.no_write_streak.clone(), seen_since_write: self.seen_since_write.clone(),
            responses: self.responses.clone(), windows: self.windows.clone() }
    }
    pub(crate) fn restore_hot(&mut self, s: HotGateState) {
        self.states = s.states.into_iter().collect(); self.policies = s.policies.into_iter().collect();
        self.next_grant_id = s.next_grant_id; self.no_write_streak = s.no_write_streak;
        self.seen_since_write = s.seen_since_write;
        self.responses = s.responses;
        self.windows = s.windows;
    }
}
impl BehaviorGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_policy(&mut self, rule_id: RuleId, policy: RulePolicy) {
        self.policies.insert(rule_id, policy);
    }

    pub fn policy_for(&self, rule_id: &RuleId) -> RulePolicy {
        self.policies
            .get(rule_id)
            .cloned()
            .unwrap_or_else(|| rule_id.default_policy())
    }

    pub fn state(&self, session_id: &str, rule_id: &RuleId) -> Option<&RuleState> {
        self.states.get(&(session_id.to_owned(), rule_id.clone()))
    }

    /// 评估工具调用前的软闸门状态（严格遵守 §23.5 前置次序与 §23.6 隔离约束）。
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
        // §23.5 硬不变量：权限/路径安全校验 -> 参数与 rationale 校验 -> BehaviorGate
        if !ctx.permission_ok {
            return PreExecDecision::BlockedBySafetyOrPermission;
        }
        if !ctx.params_and_rationale_ok {
            return PreExecDecision::BlockedByParamsOrRationale;
        }
        // §23.6：禁止在 compact_2 run_code 内部 h.* 中途发生行为软拒绝
        if ctx.in_ptc_inner {
            return PreExecDecision::Allow {
                consumed_retry_grant: false,
                pending_hint: None,
            };
        }

        let policy = self.policy_for(&rule_id);
        let key = (session_id.to_owned(), rule_id.clone());
        let state = self.states.entry(key).or_default();

        // 清理过期 pending_retry
        if let Some(grant) = &state.pending_retry {
            if ctx.now_ms >= grant.expires_at_ms {
                state.pending_retry = None;
                if state.phase == GatePhase::PendingRetry {
                    state.phase = GatePhase::Warned;
                }
            }
        }

        // 处理 Grace 到期：恢复可提醒资格，清零 streak，不因历史累计立即突袭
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

        // 处理 PendingRetry：仅当签名匹配时一次性原子消费；并发无关调用不误过期凭证
        if state.phase == GatePhase::PendingRetry {
            if let Some(grant) = state.pending_retry.as_ref() {
                if grant.signature.matches(&signature) {
                    let _consumed = state.pending_retry.take();
                    state.phase = GatePhase::Grace;
                    state.grace_until_ms = Some(ctx.now_ms.saturating_add(policy.grace_duration_ms));
                    state.streak = 0;
                    state.recent_hits.clear();
                    return PreExecDecision::Allow {
                        consumed_retry_grant: true,
                        pending_hint: None,
                    };
                } else {
                    // 无关调用或并发读取先执行：保留 pending_retry，直接放行
                    return PreExecDecision::Allow {
                        consumed_retry_grant: false,
                        pending_hint: None,
                    };
                }
            } else {
                state.phase = GatePhase::Warned;
            }
        }

        // 尊重用户明确不委派要求
        if ctx.user_forbids_delegation && rule_id == RuleId::SubagentDelegation {
            return PreExecDecision::Allow {
                consumed_retry_grant: false,
                pending_hint: None,
            };
        }

        // 只读会话没有可写的目标，“连续未写入”不是空转
        if ctx.user_readonly_intent && rule_id == RuleId::HighContextStall {
            return PreExecDecision::Allow {
                consumed_retry_grant: false,
                pending_hint: None,
            };
        }

        if !hit_detected {
            return PreExecDecision::Allow {
                consumed_retry_grant: false,
                pending_hint: None,
            };
        }

        // 裁剪滚动窗口并记录本次命中
        let window_start = ctx.now_ms.saturating_sub(policy.rolling_window_ms);
        while let Some(&front) = state.recent_hits.front() {
            if front < window_start {
                state.recent_hits.pop_front();
            } else {
                break;
            }
        }
        // 若滚动窗口已完全清空且处于 Warned（例如隔夜/一周后新任务），回到 Normal 逐级提醒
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
            if *rule == RuleId::MicroHintOnly
                && st.hint_emit_count >= MICRO_HINT_MAX_PER_SESSION
            {
                return false;
            }
            st.hint_emit_count = st.hint_emit_count.saturating_add(1);
            true
        };

        match state.phase {
            GatePhase::Grace => {
                // 30 分钟宽限期内允许提示，绝不触发同规则再次软拒绝
                let pending_hint = take_hint_slot(&rule_id, state)
                    .then(|| make_hint(GatePhase::Grace));
                PreExecDecision::Allow {
                    consumed_retry_grant: false,
                    pending_hint,
                }
            }
            GatePhase::Normal => {
                // Normal -> Warned：首次命中正常执行并附带简短可操作提示
                state.phase = GatePhase::Warned;
                state.last_warned_ms = Some(ctx.now_ms);
                let pending_hint = take_hint_slot(&rule_id, state)
                    .then(|| make_hint(GatePhase::Warned));
                PreExecDecision::Allow {
                    consumed_retry_grant: false,
                    pending_hint,
                }
            }
            GatePhase::Warned => {
                let in_backoff = state
                    .short_backoff_until_ms
                    .is_some_and(|until| ctx.now_ms < until);
                if policy.allow_soft_reject
                    && !in_backoff
                    && state.streak >= policy.hit_threshold
                    && state.recent_hits.len() as u32 >= policy.hit_threshold
                {
                    self.next_grant_id = self.next_grant_id.saturating_add(1);
                    let grant_id = self.next_grant_id;
                    state.phase = GatePhase::PendingRetry;
                    state.pending_retry = Some(PendingRetryGrant {
                        grant_id,
                        rule_id: rule_id.clone(),
                        signature: signature.clone(),
                        expires_at_ms: ctx.now_ms.saturating_add(policy.retry_grant_ttl_ms),
                    });
                    if let Some(backoff) = policy.short_backoff_ms {
                        state.short_backoff_until_ms = Some(ctx.now_ms.saturating_add(backoff));
                    }
                    PreExecDecision::BehaviorSoftReject(BehaviorSoftReject {
                        code: BEHAVIOR_SOFT_REJECT_CODE.to_owned(),
                        rule_id,
                        message: hint_msg,
                        retry_hint: "如需继续原操作，请直接重试同类调用即可放行并进入 30 分钟宽限期。".to_owned(),
                        signature,
                        grant_id,
                    })
                } else {
                    let pending_hint = take_hint_slot(&rule_id, state)
                        .then(|| make_hint(GatePhase::Warned));
                    PreExecDecision::Allow {
                        consumed_retry_grant: false,
                        pending_hint,
                    }
                }
            }
            GatePhase::PendingRetry => unreachable!("handled above"),
        }
    }

    /// 正向替代采纳：清理对应规则的 streak（不永久关闭规则）。
    pub fn record_positive_adoption(&mut self, session_id: &str, rule_id: &RuleId) {
        if let Some(state) = self
            .states
            .get_mut(&(session_id.to_owned(), rule_id.clone()))
        {
            state.streak = 0;
        }
    }

    /// 用户取消、权限变更或切换明显替代方案时失效待消费放行凭证。
    pub fn invalidate_pending_retry(&mut self, session_id: &str, rule_id: &RuleId) {
        if let Some(state) = self
            .states
            .get_mut(&(session_id.to_owned(), rule_id.clone()))
        {
            state.pending_retry = None;
            if state.phase == GatePhase::PendingRetry {
                state.phase = GatePhase::Warned;
            }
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
        self.responses.insert(session.to_owned(), ResponseProgress {
            context_window: context_window.filter(|w| *w > 0),
            preceding_steps: self.no_write_streak(session),
            ..Default::default()
        });
    }

    /// A single SDK step may contain multiple model messages. Use the identity
    /// observed by the bridge, not tool call IDs or changes in token counts.
    pub fn observe_sdk_batch(&mut self, session: &str, batch: &(String, String)) {
        let Some(progress) = self.responses.get(session) else { return };
        if progress.sdk_batch.as_ref() == Some(batch) { return; }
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
        previous >= steps && response.and_then(|r| r.context_window).map_or(
            context >= fallback, |limit| u128::from(context) * 100 >= u128::from(limit) * percent,
        )
    }

    /// Permit at most one macro reminder per decision, not one per parallel
    /// tool. A consumed grant already delivered its grace hint.
    pub fn claim_advisory(&mut self, session: &str, rule: &RuleId, now_ms: u64) -> bool {
        if self.state(session, rule).is_some_and(|state| {
            state.phase == GatePhase::Grace && state.grace_until_ms.is_some_and(|until| now_ms < until)
        }) { return false; }
        let Some(response) = self.responses.get_mut(session) else { return true };
        if response.advised { return false; }
        if *rule == RuleId::HighContextStall && self.windows.get_mut(session)
            .is_some_and(|w| std::mem::replace(&mut w.stall_advised, true))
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
        if self.seen_since_write.entry(session.to_owned()).or_default()
            .insert(format!("observed:{fingerprint}"))
        {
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

    /// 获取当前会话连续无有效文件修改步数。
    pub fn no_write_streak(&self, session_id: &str) -> u32 {
        self.no_write_streak.get(session_id).copied().unwrap_or(0)
    }

    /// 记录一次有效文件修改：清零无写入计数与重复操作集合，并重置滞留/重复规则 streak。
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

    /// 判断逻辑键自上次有效文件修改以来是否已经执行过（只读判定，不记录）。
    pub fn check_repeat_since_write(&self, session_id: &str, key: &str) -> bool {
        self.seen_since_write
            .get(session_id)
            .is_some_and(|set| set.contains(key))
    }

    /// 在确认允许执行后记录已执行的逻辑键（软拒绝时不调用，避免污染重复计数）。
    pub fn record_executed_key(&mut self, session_id: &str, key: String) {
        self.seen_since_write
            .entry(session_id.to_owned())
            .or_default()
            .insert(key);
    }

    /// 查找是否存在匹配当前动作签名的未过期一次性放行凭证。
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

    /// 执行后结果评价（用于 `MicroHintOnly` 等仅提示规则，绝不触发软拒绝）。
    #[allow(clippy::too_many_arguments)]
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
        match self.evaluate_pre_exec(
            features,
            session_id,
            rule_id,
            signature,
            true,
            hint_message,
            suggested_api,
            ctx,
        ) {
            PreExecDecision::Allow { pending_hint, .. } => pending_hint,
            _ => None,
        }
    }
}

/// 后置结果提示注入（§23.10）：
/// - `features.soft_gate == false` 或 `is_replay == true` 时逐字节不变。
/// - JSON 对象增加 `_harness_hint` 字段，保持 JSON 合法。
/// - 纯文本响应追加有界提示文本。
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
        format!("{output}
[harness_hint: {bounded_msg}]")
    }
}

/// 跨后端标识（Claude、AGY、GPT）/ Cross-backend identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateBackendKind {
    Claude,
    Agy,
    Gpt,
}

/// 规范化消息块类型 / Normalized message block kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageBlockKind {
    Thinking,
    Text,
    ToolUse,
    ToolResult,
}

/// 规范化工具事件类型 / Normalized tool event payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolEventKind {
    Call { input: Value },
    Result { output: String, is_error: bool },
}

/// 跨后端规范化工具事件 / Canonical normalized tool event across Claude, AGY, and GPT.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormalizedToolEvent {
    pub backend: GateBackendKind,
    pub call_id: String,
    pub tool_name: String,
    pub event: ToolEventKind,
}

/// 将 Claude / AGY / GPT 原始事件规范化为统一事件结构。
pub fn normalize_backend_event(
    backend: GateBackendKind,
    raw: &Value,
) -> Option<NormalizedToolEvent> {
    match backend {
        GateBackendKind::Claude => {
            let block_type = raw.get("type").and_then(Value::as_str)?;
            match block_type {
                "tool_use" => Some(NormalizedToolEvent {
                    backend,
                    call_id: raw.get("id").and_then(Value::as_str)?.to_owned(),
                    tool_name: raw.get("name").and_then(Value::as_str)?.to_owned(),
                    event: ToolEventKind::Call {
                        input: raw.get("input").cloned().unwrap_or(Value::Null),
                    },
                }),
                "tool_result" => {
                    let call_id = raw.get("tool_use_id").and_then(Value::as_str)?.to_owned();
                    let tool_name = raw
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned();
                    let content = raw.get("content");
                    let output = match content {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    let is_error = raw
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some(NormalizedToolEvent {
                        backend,
                        call_id,
                        tool_name,
                        event: ToolEventKind::Result { output, is_error },
                    })
                }
                _ => None,
            }
        }
        GateBackendKind::Agy => {
            if let Some(fc) = raw.get("functionCall") {
                return Some(NormalizedToolEvent {
                    backend,
                    call_id: fc
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("agy_call")
                        .to_owned(),
                    tool_name: fc.get("name").and_then(Value::as_str)?.to_owned(),
                    event: ToolEventKind::Call {
                        input: fc.get("args").cloned().unwrap_or(Value::Null),
                    },
                });
            }
            if let Some(fr) = raw.get("functionResponse") {
                let response_val = fr.get("response").cloned().unwrap_or(Value::Null);
                let is_error = response_val
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let output = match &response_val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                return Some(NormalizedToolEvent {
                    backend,
                    call_id: fr
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("agy_call")
                        .to_owned(),
                    tool_name: fr
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned(),
                    event: ToolEventKind::Result { output, is_error },
                });
            }
            None
        }
        GateBackendKind::Gpt => {
            let item_type = raw.get("type").and_then(Value::as_str)?;
            match item_type {
                "function_call" => {
                    let args_val = match raw.get("arguments") {
                        Some(Value::String(s)) => {
                            serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone()))
                        }
                        Some(other) => other.clone(),
                        None => Value::Null,
                    };
                    Some(NormalizedToolEvent {
                        backend,
                        call_id: raw.get("call_id").and_then(Value::as_str)?.to_owned(),
                        tool_name: raw.get("name").and_then(Value::as_str)?.to_owned(),
                        event: ToolEventKind::Call { input: args_val },
                    })
                }
                "function_call_output" => {
                    let output = match raw.get("output") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    let is_error = raw
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some(NormalizedToolEvent {
                        backend,
                        call_id: raw.get("call_id").and_then(Value::as_str)?.to_owned(),
                        tool_name: raw
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned(),
                        event: ToolEventKind::Result { output, is_error },
                    })
                }
                _ => None,
            }
        }
    }
}

/// 用于离线回放稳定性校验的规范化历史块 / Normalized history block for stability checks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormalizedHistoryBlock {
    pub block_kind: MessageBlockKind,
    pub call_id: Option<String>,
    pub finalized: bool,
    pub payload: Value,
}

/// 校验历史块序与已定稿工具结果是否稳定（§23.10）：
/// - 已定稿块（含 thinking / tool_result）顺序和内容不得被事后篡改或重注入。
pub fn verify_history_stability(
    before: &[NormalizedHistoryBlock],
    after: &[NormalizedHistoryBlock],
) -> bool {
    if after.len() < before.len() {
        return false;
    }
    for (b, a) in before.iter().zip(after.iter()) {
        if b.block_kind != a.block_kind || b.call_id != a.call_id {
            return false;
        }
        if b.finalized && b.payload != a.payload {
            return false;
        }
    }
    true
}
