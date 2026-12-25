//! 15k 3-tier skeletal memory tower coordinator and byte-stable sandwich assembly (W17).

use std::collections::{BTreeMap, BTreeSet};

use harness_context::{
    assemble_sandwich_with_prefix_and_patch, build_skeletal_tower, compress_messages_to_chapter_card,
    effective_context_limit, fold_expired_images, normalize_newlines, AssembledContext, ChapterCard,
    HandoffDecision, HandoffReason, HotFileEntry, LedgerNoteEntry, PinnedItem, SandwichInput,
    SkeletalTower, SkeletalTowerInput, TowerBudget, DEFAULT_IMAGE_TTL_TURNS,
};
use harness_context::skeletal_tower::{build_skeletal_tower_with_live_pins, evaluate_handoff_at_limit, has_skeleton};
use harness_types::events::{Block, PinTargetKind, PrefetchedSlice};
use harness_types::{
    BlobRef, EpochId, HarnessFeatures, Message, MessageId, Provenance, RequestCapabilities, Role,
    Tier,
};
use serde::{Deserialize, Serialize};

/// 热文件路径归一化键（反斜杠归一 + 小写），在线合并与事件重放共用同一口径。
/// Normalized hot-file path key shared by the live merge and event replay.
fn hot_file_path_key(path_display: &str) -> String {
    path_display.replace('\\', "/").to_lowercase()
}

/// 会话级上下文拼装与抽骨塔静态配置 / Per-session configuration for sandwich & skeletal tower assembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextAssemblyConfig {
    pub model_window: u64,
    pub max_output_reserve: u64,
    pub limits: harness_types::features::ContextLimits,
    pub core_discipline: String,
    pub project_instructions: String,
    pub directory_tree: String,
    #[serde(default)]
    pub mcp_skills_index: Vec<String>,
    #[serde(default)]
    pub available_tier_models: BTreeMap<Tier, Vec<String>>,
    #[serde(default = "default_image_ttl")]
    pub image_ttl_turns: u64,
    #[serde(default = "default_auto_handoff_on_force")]
    pub auto_handoff_on_force: bool,
}

fn default_image_ttl() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

fn default_auto_handoff_on_force() -> bool {
    true
}

impl Default for ContextAssemblyConfig {
    fn default() -> Self {
        Self::new("遵守最小改动原则，修改前核对符号与边界。")
    }
}

impl ContextAssemblyConfig {
    pub fn new(core_discipline: impl Into<String>) -> Self {
        Self {
            model_window: 200_000,
            max_output_reserve: 16_384,
            limits: harness_types::features::ContextLimits::default(),
            core_discipline: core_discipline.into(),
            project_instructions: String::new(),
            directory_tree: String::new(),
            mcp_skills_index: Vec::new(),
            available_tier_models: BTreeMap::new(),
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            auto_handoff_on_force: true,
        }
    }

    pub fn with_model_window(mut self, model_window: u64) -> Self {
        self.model_window = model_window;
        self
    }

    pub fn with_max_output_reserve(mut self, max_output_reserve: u64) -> Self {
        self.max_output_reserve = max_output_reserve;
        self
    }

    pub fn with_limits(mut self, limits: harness_types::features::ContextLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_project_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.project_instructions = instructions.into();
        self
    }

    pub fn with_directory_tree(mut self, tree: impl Into<String>) -> Self {
        self.directory_tree = tree.into();
        self
    }

    pub fn with_mcp_skills_index(mut self, entries: Vec<String>) -> Self {
        self.mcp_skills_index = entries;
        self
    }

    pub fn with_available_tier_models(mut self, models: BTreeMap<Tier, Vec<String>>) -> Self {
        self.available_tier_models = models;
        self
    }

    pub fn with_image_ttl_turns(mut self, turns: u64) -> Self {
        self.image_ttl_turns = turns;
        self
    }

    pub fn with_auto_handoff_on_force(mut self, enabled: bool) -> Self {
        self.auto_handoff_on_force = enabled;
        self
    }
}

/// 抽骨记忆塔与纪元运行时快照 / Runtime snapshot of the 15k skeletal tower and active epoch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TowerStateSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_prompt_prefix: Option<(u64, Vec<String>, serde_json::Value)>,
    pub epoch_no: u64,
    pub epoch_id: EpochId,
    /// Historical advice level (retained for status/replay).
    #[serde(default)]
    pub handoff_advice_level: u8,
    /// Legacy snapshot field; never sent to the model.
    #[serde(default)]
    pub handoff_advice_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_layer3_text: Option<String>,
    #[serde(default)]
    pub core_ledger_summary: String,
    #[serde(default)]
    pub pinned_items: Vec<PinnedItem>,
    #[serde(default)]
    pub notes: Vec<LedgerNoteEntry>,
    #[serde(default)]
    pub hot_files: Vec<HotFileEntry>,
    #[serde(default)]
    pub chapter_cards: Vec<ChapterCard>,
    #[serde(default)]
    pub recent_skeletal_history: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prefix_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canonical_blake3: Option<String>,
}

impl Default for TowerStateSnapshot {
    fn default() -> Self {
        Self {
            legacy_prompt_prefix: None,
            handoff_advice_level: 0,
            handoff_advice_prompt: None,
            epoch_no: 1,
            epoch_id: EpochId("epoch-1".to_string()),
            sealed_layer3_text: None,
            core_ledger_summary: String::new(),
            pinned_items: Vec::new(),
            notes: Vec::new(),
            hot_files: Vec::new(),
            chapter_cards: Vec::new(),
            recent_skeletal_history: Vec::new(),
            last_prefix_blake3: None,
            last_canonical_blake3: None,
        }
    }
}

/// 抽骨换窗执行结果 / Result of executing a 15k skeletal handoff transition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkeletalHandoffResult {
    pub previous_epoch_no: u64,
    pub previous_epoch_id: EpochId,
    pub new_epoch_no: u64,
    pub new_epoch_id: EpochId,
    pub reason: HandoffReason,
    pub tower: SkeletalTower,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_chapter_card: Option<ChapterCard>,
    pub tokens_freed: u64,
    pub retained_messages: Vec<Message>,
}

#[derive(Clone, Debug)]
struct EpochPrefixCache {
    epoch_no: u64,
    prefix_version: u64,
    features_hash: Option<String>,
    sealed_layer3_hash: Option<Option<String>>,
    system_layers: Vec<String>,
}

/// Normalize out UI/runtime-only feature fields that do not affect Layer 1/2/3 or tools_schema,
/// so tuning settings like handoff thresholds, image_ttl_turns, or Tier 2 preflight mid-session
/// never invalidates the live KV-cache epoch prefix.
pub(crate) fn hash_features_for_prefix(features: &HarnessFeatures) -> String {
    let mut prefix_only = features.clone();
    prefix_only.enable_chat_image_preview = true;
    prefix_only.enable_turn_quota = true;
    prefix_only.enable_tier2_preflight = false;
    prefix_only.image_ttl_turns = harness_types::features::DEFAULT_IMAGE_TTL_TURNS;
    prefix_only.handoff_soft_remind_percent = None;
    prefix_only.handoff_force_percent = None;
    let bytes = serde_json::to_vec(&prefix_only).unwrap_or_default();
    blake3::hash(&bytes).to_hex().to_string()
}

fn hash_sealed_layer3(features: &HarnessFeatures, sealed_layer3: Option<&str>) -> Option<String> {
    if !features.enable_skeletal_handoff {
        return None;
    }
    sealed_layer3.map(|s| blake3::hash(s.as_bytes()).to_hex().to_string())
}

fn is_job_notification_message(msg: &Message) -> bool {
    msg.role == Role::User
        && msg
            .native_items
            .iter()
            .any(|item| item.backend == "harness" && item.kind == "job_notification")
}

/// 只留最近几条后台通知：结果已写进助手的回复和账本，更早的通知只占位置。
/// Keep only the latest background notices: replies and the ledger already state what came of older ones.
const RECENT_NOTICES: usize = 5;

fn without_old_notices(messages: &[Message]) -> Vec<Message> {
    let mut left = RECENT_NOTICES;
    let mut kept: Vec<Message> = messages.iter().rev().filter(|msg| {
        if msg.is_pinned || !is_job_notification_message(msg) { return true; }
        let keep = left > 0;
        left = left.saturating_sub(1);
        keep
    }).cloned().collect();
    kept.reverse();
    kept
}

/// 骨架历史只留能渲染进塔的消息。工具原始输出没有骨架，永远不会被淘汰，却会让之后每回合的快照都再存一份。
/// Keep only what the tower can render: raw tool output has no skeleton, so nothing would ever
/// evict it and every later snapshot would store it again.
fn stays_in_skeletal_history(msg: &Message) -> bool {
    msg.is_pinned || has_skeleton(msg)
}

fn is_active_turn_trigger(msg: &Message) -> bool {
    msg.is_real_user_input()
        || is_job_notification_message(msg)
        || (msg.role == Role::User
            && matches!(msg.source, Provenance::CoreSynthetic)
            && msg
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Text { .. } | Block::Image { .. })))
}

/// 换窗时近期对话（用户和助手消息）的上限 / Limit for the recent conversation carried across a window switch.
const CONVERSATION_TOKENS: u64 = 7_000;

/// 回合中途换窗保留的触发请求上的说明：请求已在前面窗口处理过，防止模型把它当新请求重做。
/// Note on a turn trigger kept across an in-turn rollover so the model resumes instead of restarting.
pub(crate) const RESUMED_TURN_TRIGGER_NOTE: &str = "[Harness 换窗说明] 上面是本回合开始时的请求，不是新消息。前面的窗口已经处理过它并执行了若干步骤（做过什么见上下文里的任务账本，最后一步及其结果在下方）。不要从头重做、不要重读已读过的文件，从最后一步之后接着做。";

/// Annotate the kept turn trigger when earlier steps of the same turn were dropped from the window.
fn mark_resumed_turn_trigger(source: &[Message], retained: &mut [Message]) {
    let kept: BTreeSet<&str> = retained.iter().map(|m| m.id.0.as_str()).collect();
    // Only the current turn's trigger; an older kept (pinned) request was answered in its own turn.
    let Some(t_idx) = source.iter().rposition(is_active_turn_trigger) else {
        return;
    };
    if !kept.contains(source[t_idx].id.0.as_str()) {
        return;
    }
    let dropped_steps = source[t_idx + 1..].iter().any(|m| {
        matches!(m.role, Role::Assistant | Role::Tool) && !kept.contains(m.id.0.as_str())
    });
    if !dropped_steps {
        return;
    }
    let trigger_id = source[t_idx].id.clone();
    if let Some(msg) = retained.iter_mut().find(|m| m.id == trigger_id) {
        let already = msg.blocks.iter().any(|b| matches!(b, Block::Text { text } if text.starts_with("[Harness 换窗说明]")));
        if !already {
            msg.blocks.push(Block::Text { text: RESUMED_TURN_TRIGGER_NOTE.to_string() });
        }
    }
}

/// Close retained indices over `call_id` pairs, strip any still-unmatched ToolUse/ToolResult blocks,
/// and ensure the retained window never begins with `Role::Assistant` or `Role::Tool`.
fn finalize_handoff_retained(source: &[Message], mut keep: Vec<bool>) -> Vec<Message> {
    if source.is_empty() || !keep.iter().any(|&k| k) {
        return Vec::new();
    }

    // Fixed-point closure on call_id across source messages so paired ToolUse/ToolResult travel together.
    loop {
        let mut kept_uses: BTreeSet<String> = BTreeSet::new();
        let mut kept_results: BTreeSet<String> = BTreeSet::new();
        for (idx, msg) in source.iter().enumerate() {
            if !keep[idx] {
                continue;
            }
            for block in &msg.blocks {
                match block {
                    Block::ToolUse { call_id, .. } => {
                        kept_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        kept_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }
        let unmatched: BTreeSet<String> = kept_uses
            .symmetric_difference(&kept_results)
            .cloned()
            .collect();
        if unmatched.is_empty() {
            break;
        }
        let mut added = false;
        for (idx, msg) in source.iter().enumerate() {
            if keep[idx] {
                continue;
            }
            if msg.blocks.iter().any(|b| match b {
                Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => {
                    unmatched.contains(&call_id.0)
                }
                _ => false,
            }) {
                keep[idx] = true;
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    // Compute exact matched call_ids so any dangling ToolUse/ToolResult in source can never leak as an orphan.
    let mut all_uses: BTreeSet<String> = BTreeSet::new();
    let mut all_results: BTreeSet<String> = BTreeSet::new();
    for (idx, msg) in source.iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        for block in &msg.blocks {
            match block {
                Block::ToolUse { call_id, .. } => {
                    all_uses.insert(call_id.0.clone());
                }
                Block::ToolResult { call_id, .. } => {
                    all_results.insert(call_id.0.clone());
                }
                _ => {}
            }
        }
    }
    let matched_calls: BTreeSet<String> = all_uses.intersection(&all_results).cloned().collect();

    // Ensure the first kept message is never Role::Assistant or Role::Tool by pulling the closest preceding Role::User.
    if let Some(first_kept) = keep.iter().position(|&k| k) {
        if matches!(source[first_kept].role, Role::Assistant | Role::Tool) {
            if let Some(prev_user) = source[..first_kept]
                .iter()
                .rposition(|m| is_active_turn_trigger(m))
                .or_else(|| source[..first_kept].iter().rposition(|m| m.role == Role::User))
            {
                keep[prev_user] = true;
            }
        }
    }

    let mut out: Vec<Message> = Vec::new();
    for (idx, msg) in source.iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        let mut cloned = msg.clone();
        let before = cloned.blocks.len();
        cloned.blocks.retain(|b| match b {
            Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => {
                matched_calls.contains(&call_id.0)
            }
            _ => true,
        });
        if cloned.blocks.len() != before {
            cloned.canonical_bytes_ref = None;
        }
        if !cloned.blocks.is_empty() {
            out.push(cloned);
        }
    }

    // Final safety net: if retained still starts with Assistant or Tool (no User message existed in source),
    // prepend a minimal synthetic User continuation anchor so providers never reject an Assistant-first window.
    if let Some(first) = out.first() {
        if matches!(first.role, Role::Assistant | Role::Tool) {
            let anchor_seq = first.seq.saturating_sub(1);
            out.insert(
                0,
                Message {
                    id: MessageId(format!("handoff-continuation-anchor-{anchor_seq}")),
                    seq: anchor_seq,
                    role: Role::User,
                    blocks: vec![Block::Text {
                        text: "[Continuation after context handoff]".to_string(),
                    }],
                    extracted_notes: Vec::new(),
                    skeletal_summary: String::new(),
                    canonical_bytes_ref: None,
                    source: Provenance::CoreSynthetic,
                    is_pinned: false,
                    complete: true,
                    native_items: Vec::new(),
                },
            );
        }
    }

    out
}

/// 抽骨记忆塔与确定性三明治请求组装协调器 / Coordinator for 15k skeletal tower & byte-stable context assembly.
#[derive(Clone, Debug)]
pub struct TowerEngine {
    config: ContextAssemblyConfig,
    base_config: ContextAssemblyConfig,
    routed_base_thresholds: harness_types::features::ContextThresholds,
    feature_handoff_thresholds: (Option<u8>, Option<u8>),
    local_data_bytes: u64,
    resolved_window: Option<u64>,
    prefix_version: u64,
    allow_canonical_prefix_hydration: bool,
    // Retain standing layers and the matching tool catalog together. The canonical
    // request restores this cache after restart without a second copy in snapshots.
    epoch_prefix: Option<EpochPrefixCache>,
    delegation_tools_schema: Option<serde_json::Value>,
    /// Set for a handoff whose first message carries the latest ledger entry of each task itself.
    ledger_in_handoff: bool,
    state: TowerStateSnapshot,
}

impl TowerEngine {
    pub fn new(config: ContextAssemblyConfig) -> Self {
        let routed_base_thresholds = config.limits.thresholds.clone();
        Self {
            base_config: config.clone(),
            config,
            routed_base_thresholds,
            feature_handoff_thresholds: (None, None),
            local_data_bytes: 0,
            resolved_window: None,
            prefix_version: 0,
            allow_canonical_prefix_hydration: true,
            epoch_prefix: None,
            delegation_tools_schema: None,
            ledger_in_handoff: false,
            state: TowerStateSnapshot::default(),
        }
    }

    pub fn from_snapshot(config: ContextAssemblyConfig, mut state: TowerStateSnapshot) -> Self {
        // 旧版本存下的快照里还带着工具原始输出。
        // Snapshots written by earlier versions still carry raw tool output.
        state.recent_skeletal_history.retain(stays_in_skeletal_history);
        let routed_base_thresholds = config.limits.thresholds.clone();
        Self {
            base_config: config.clone(),
            config,
            routed_base_thresholds,
            feature_handoff_thresholds: (None, None),
            local_data_bytes: 0,
            resolved_window: None,
            prefix_version: 0,
            allow_canonical_prefix_hydration: true,
            state,
            epoch_prefix: None,
            delegation_tools_schema: None,
            ledger_in_handoff: false,
        }
    }

    /// 同步来自 `HarnessFeatures` 的用户自定义换窗阈值，确保路由刷新 `update_model_context` 后仍严格生效。
    /// Sync user-configured handoff thresholds from `HarnessFeatures` so `update_model_context` always respects them.
    pub fn set_feature_handoff_thresholds(
        &mut self,
        soft_remind_percent: Option<u8>,
        force_percent: Option<u8>,
    ) {
        self.feature_handoff_thresholds = (soft_remind_percent, force_percent);
        self.apply_stored_feature_thresholds();
    }

    fn apply_stored_feature_thresholds(&mut self) {
        self.config.limits.thresholds = self.routed_base_thresholds.clone();
        let (soft, force) = self.feature_handoff_thresholds;
        if soft.is_none() && force.is_none() {
            return;
        }
        let mut f = HarnessFeatures::default();
        f.handoff_soft_remind_percent = soft;
        f.handoff_force_percent = force;
        self.config.limits.thresholds =
            f.apply_handoff_thresholds(self.routed_base_thresholds.clone());
    }

    fn effective_limits_for_features(
        &self,
        features: &HarnessFeatures,
    ) -> harness_types::features::ContextLimits {
        let mut limits = self.config.limits.clone();
        limits.thresholds = self.routed_base_thresholds.clone();
        if features.has_custom_handoff_thresholds() {
            limits.thresholds = features.apply_handoff_thresholds(limits.thresholds);
        }
        limits
    }

    /// 每次路由后更新容量，离开 AGY 时恢复原配置；默认阈值沿用路由窗口 0.50/0.65/0.75，并保留显式自定义 ContextLimits 与用户配置阈值。
    /// Refresh model window after routing (0.50/0.65/0.75 for default limits) while preserving explicit custom ContextLimits and feature thresholds.
    pub fn update_model_context(&mut self, window: Option<u64>, local_data_bytes: u64) {
        self.resolved_window = None;
        self.config = self.base_config.clone();
        self.local_data_bytes = 0;
        if let Some(window) = window.filter(|n| *n > 0) {
            self.config.model_window = window;
            let default_limits = harness_types::features::ContextLimits::default();
            if self.base_config.limits.limit_tokens == default_limits.limit_tokens {
                self.config.limits.limit_tokens = window;
            }
            if self.base_config.limits.thresholds == default_limits.thresholds {
                self.config.limits.thresholds.hint = 0.50;
                self.config.limits.thresholds.urge = 0.65;
                self.config.limits.thresholds.force = 0.75;
            }
            self.local_data_bytes = local_data_bytes;
        }
        self.routed_base_thresholds = self.config.limits.thresholds.clone();
        self.apply_stored_feature_thresholds();
    }

    /// Unlike a raw model capacity, a registry window is already resolved against
    /// physical capacity and model/provider/global overrides (context.usage).
    pub(crate) fn update_routed_context(&mut self, window: Option<u64>, local_data_bytes: u64) {
        self.update_model_context(window, local_data_bytes);
        // Private delegations have no main-window meter and explicitly reserve
        // output space in their own rollover contract (including tiny windows).
        if self.delegation_tools_schema.is_none() {
            self.resolved_window = window.filter(|&n| n > 0);
        }
    }

    /// 失效缓存的纪元系统前缀，确保开关变更、Pin/Layer 3 重建、RewindSquash 或回退立即生效。
    /// Invalidate cached epoch prefix so subsequent assembly rebuilds cleanly without re-hydrating stale blobs.
    pub fn invalidate_epoch_prefix(&mut self) {
        self.epoch_prefix = None;
        self.state.legacy_prompt_prefix = None;
        self.allow_canonical_prefix_hydration = false;
        self.prefix_version = self.prefix_version.wrapping_add(1);
    }

    /// 替换全部塔快照状态（用于 `RestoreFromStoreEvents`），同步清除旧内存 `epoch_prefix` 缓存。
    /// Replace full tower snapshot state (e.g. on restore) while clearing any stale in-memory `epoch_prefix`.
    pub fn replace_state(&mut self, state: TowerStateSnapshot) {
        self.state = state;
        self.epoch_prefix = None;
        self.allow_canonical_prefix_hydration = true;
        self.prefix_version = self.prefix_version.wrapping_add(1);
    }

    pub(crate) fn should_hydrate_legacy_prompt(&self) -> bool {
        self.allow_canonical_prefix_hydration
            && self.epoch_prefix.is_none()
            && self.state.legacy_prompt_prefix.is_none()
    }

    pub(crate) fn configure_delegation(&mut self, schema: serde_json::Value) {
        self.delegation_tools_schema = Some(schema);
    }

    pub fn config(&self) -> &ContextAssemblyConfig {
        &self.config
    }

    pub fn state(&self) -> &TowerStateSnapshot {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut TowerStateSnapshot {
        &mut self.state
    }

    /// 计算当前模型有效上限与 15k 抽骨预算 / Compute effective context limit and 15k tower budget.
    pub fn tower_budget(&self) -> TowerBudget {
        let effective_limit = effective_context_limit(
            &self.config.limits,
            self.config.model_window,
            self.config.max_output_reserve,
        );
        let mut budget = TowerBudget::for_effective_limit(effective_limit);
        // Bare tool signposts and full notices no longer take conversation room; keep what they used out of the prompt.
        budget.tier3_tokens = budget.tier3_tokens.min(CONVERSATION_TOKENS);
        budget.total_tokens = budget.tier1_tokens + budget.tier2_tokens + budget.tier3_tokens;
        budget
    }

    /// Upgrade compatibility: old epochs reuse their actual persisted prefix, never reconstructed literals.
    pub fn retain_legacy_prompt_from_canonical(&mut self,bytes:&[u8]) {
        if self.state.legacy_prompt_prefix.is_some(){return;}
        let Ok(value)=serde_json::from_slice::<serde_json::Value>(bytes) else{return;};
        if value["epoch_no"].as_u64()!=Some(self.state.epoch_no){return;}
        let Ok(layers)=serde_json::from_value::<Vec<String>>(value["system_layers"].clone()) else{return;};
        // Only freeze upgraded prefixes containing the prior contract. Fresh epochs use current text.
        if layers.iter().any(|s| {
            s.contains("已排除死胡同")
                || s.contains("decision|progress|constraint|reasoning")
                || s.contains("写清为什么执行这一步、已排除的方案和预期结果")
        }) || value["tools_schema"].to_string().contains("alternatives already ruled out") {
            self.state.legacy_prompt_prefix=Some((self.state.epoch_no,layers,value["tools_schema"].clone()));
        } else if value["tools_schema"].is_object() && self.epoch_prefix.is_none() {
            self.epoch_prefix = Some(EpochPrefixCache {
                epoch_no: self.state.epoch_no,
                prefix_version: self.prefix_version,
                features_hash: None,
                sealed_layer3_hash: None,
                system_layers: layers,
            });
        }
    }

    /// 在请求组装时按 15k 预算锁定 Layer 3 并生成四层三明治（同 epoch 内前缀字节严格一致）。
    /// Assemble 4-layer sandwich request with epoch-locked 15k Layer 3 and byte-stable prefix.
    pub fn assemble_request(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: &[Message],
        prefetched_slices: &[PrefetchedSlice],
        user_steer_notes: &[String],
        is_first_turn_in_session: bool,
    ) -> AssembledContext {
        self.assemble_request_with_mcp(
            features,
            capabilities,
            window_messages,
            prefetched_slices,
            user_steer_notes,
            is_first_turn_in_session,
            &[],
            &[],
        )
    }

    pub fn assemble_request_with_mcp(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: &[Message],
        prefetched_slices: &[PrefetchedSlice],
        user_steer_notes: &[String],
        is_first_turn_in_session: bool,
        mcp_tools: &[serde_json::Value],
        mcp_skills: &[String],
    ) -> AssembledContext {
        self.assemble_request_with_mcp_and_tools_patch(
            features,
            capabilities,
            window_messages,
            prefetched_slices,
            user_steer_notes,
            is_first_turn_in_session,
            mcp_tools,
            mcp_skills,
            |_| {},
        )
    }

    /// 与 [`Self::assemble_request_with_mcp`] 等价，并允许在唯一一次 `CanonicalEnvelope` 序列化与 BLAKE3
    /// 哈希之前应用工具表修补（如 `deploy_hot`），避免重复序列化整窗消息。
    pub(crate) fn assemble_request_with_mcp_and_tools_patch<F>(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: &[Message],
        prefetched_slices: &[PrefetchedSlice],
        user_steer_notes: &[String],
        is_first_turn_in_session: bool,
        mcp_tools: &[serde_json::Value],
        mcp_skills: &[String],
        patch_tools: F,
    ) -> AssembledContext
    where
        F: FnOnce(&mut serde_json::Value),
    {
        let budget = self.tower_budget();

        // 若开启抽骨换窗且当前 epoch 尚未锁定 Layer 3，则在首次组装时按 15k 预算构建并锁定。
        // Lock Layer 3 on first assembly of the epoch so intra-epoch prefix bytes never drift.
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        if features.enable_skeletal_handoff && self.state.sealed_layer3_text.is_none() {
            let tower_input = self.build_tower_input(budget, &[], image_ttl_turns);
            let tower = build_skeletal_tower(&tower_input, features);
            if tower.enabled && !tower.rendered_text.is_empty() {
                self.state.sealed_layer3_text = Some(tower.rendered_text);
            }
        }

        let tower_input = if !features.enable_skeletal_handoff {
            None
        } else if self.state.sealed_layer3_text.is_none() {
            Some(self.build_tower_input(budget, window_messages, image_ttl_turns))
        } else {
            None
        };

        let input = SandwichInput {
            epoch_no: self.state.epoch_no,
            features: features.clone(),
            capabilities: capabilities.clone(),
            limits: self.effective_limits_for_features(features),
            model_window: self.config.model_window,
            max_output_reserve: self.config.max_output_reserve,
            core_discipline: self.config.core_discipline.clone(),
            project_instructions: self.config.project_instructions.clone(),
            directory_tree: self.config.directory_tree.clone(),
            mcp_skills_index: {
                let mut merged = self.config.mcp_skills_index.clone();
                merged.extend(mcp_skills.iter().cloned());
                merged
            },
            available_tier_models: self.config.available_tier_models.clone(),
            sealed_layer3_text: if features.enable_skeletal_handoff {
                self.state.sealed_layer3_text.clone()
            } else {
                None
            },
            skeletal_tower: tower_input,
            window_messages: window_messages.to_vec(),
            prefetched_slices: prefetched_slices.to_vec(),
            user_steer_notes: user_steer_notes.to_vec(),
            is_first_turn_in_session,
            image_ttl_turns,
            extra_tools: mcp_tools.to_vec(),
        };

        if self
            .state
            .legacy_prompt_prefix
            .as_ref()
            .is_some_and(|(epoch, _, _)| *epoch != self.state.epoch_no)
        {
            self.state.legacy_prompt_prefix = None;
        }

        let features_hash = hash_features_for_prefix(features);
        let sealed_layer3_hash =
            hash_sealed_layer3(features, self.state.sealed_layer3_text.as_deref());

        let (layers_override, schema_override, cache_hit) =
            if let Some((_, layers, schema)) = &self.state.legacy_prompt_prefix {
                (Some(layers.clone()), Some(schema.clone()), true)
            } else if let Some(cached) = self.epoch_prefix.as_ref().filter(|p| {
                p.epoch_no == self.state.epoch_no
                    && p.prefix_version == self.prefix_version
                    && p.features_hash.as_ref().is_none_or(|h| *h == features_hash)
                    && p.sealed_layer3_hash
                        .as_ref()
                        .is_none_or(|h| *h == sealed_layer3_hash)
            }) {
                // Layers stay byte-stable within an epoch; the tool catalog must follow live
                // MCP changes (reconnect adding a tool has to reach the model immediately).
                // A delegated child keeps its dispatch catalog: the session surface would drop
                // run_code and expose subagent/effort from the second step on.
                (
                    Some(cached.system_layers.clone()),
                    self.delegation_tools_schema.clone(),
                    true,
                )
            } else {
                (None, self.delegation_tools_schema.clone(), false)
            };

        let assembled = assemble_sandwich_with_prefix_and_patch(
            &input,
            layers_override,
            schema_override,
            patch_tools,
        );

        if self.state.legacy_prompt_prefix.is_none() {
            let needs_store = !cache_hit
                || self
                    .epoch_prefix
                    .as_ref()
                    .is_none_or(|p| p.features_hash.is_none() || p.sealed_layer3_hash.is_none());
            if needs_store {
                self.epoch_prefix = Some(EpochPrefixCache {
                    epoch_no: self.state.epoch_no,
                    prefix_version: self.prefix_version,
                    features_hash: Some(features_hash),
                    sealed_layer3_hash: Some(sealed_layer3_hash),
                    system_layers: assembled.system_layers.clone(),
                });
            }
        }
        self.state.last_prefix_blake3 = Some(assembled.prefix_blob.blake3.clone());
        self.state.last_canonical_blake3 = Some(assembled.canonical_blob.blake3.clone());
        assembled
    }

    /// 评估当前用量是否达到 50% / 75% / 90% 或缓存过期换窗条件。
    /// Evaluate ratio-based skeletal handoff decision against effective limit & cache TTL.
    pub fn evaluate_handoff(
        &self,
        current_usage_tokens: u64,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        last_cache_write_elapsed_secs: Option<u64>,
    ) -> HandoffDecision {
        let limits = self.effective_limits_for_features(features);
        let limit = self.resolved_window.unwrap_or_else(|| {
            effective_context_limit(
                &limits,
                self.config.model_window,
                self.config.max_output_reserve,
            )
        });
        let mut decision = evaluate_handoff_at_limit(
            &limits, capabilities, features, limit, current_usage_tokens,
            last_cache_write_elapsed_secs.unwrap_or(0),
        );
        // 字节限制独立于 token 比例；到达 80% 时在安全边界交接 / Byte cap is independent: hand off at 80% on a safe boundary.
        if features.enable_skeletal_handoff && self.local_data_bytes >= 20 * 1024 * 1024 {
            decision.action = harness_context::HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold };
        }
        decision
    }

    /// 软化近上限的催促线，保留缓存过期、硬线和字节上限的换窗条件。
    /// Remove only the soft force threshold, not independent cache-expiry or byte-cap triggers.
    pub fn soften_for_model_managed(
        &self,
        decision: HandoffDecision,
        features: &HarnessFeatures,
        caps: &RequestCapabilities,
        idle_secs: Option<u64>,
    ) -> HandoffDecision {
        if matches!(decision.action, harness_context::HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold })
            && decision.current_usage_tokens < decision.effective_limit
            && self.local_data_bytes < 20 * 1024 * 1024
        {
            // The shared evaluator checks the token threshold before cache expiration. Re-evaluate
            // without the soft threshold so an expired cache at (say) 95% still triggers a switch.
            let mut limits = self.effective_limits_for_features(features);
            limits.thresholds.force = 1.0;
            return evaluate_handoff_at_limit(&limits, caps, features, decision.effective_limit,
                decision.current_usage_tokens, idle_secs.unwrap_or(0));
        }
        decision
    }

    /// 执行 15k 抽骨换窗：压缩被逐出的历史为章节卡、将 Pin 消息固化进永驻区、推进纪元并锁定新 Layer 3。
    /// Execute 15k skeletal handoff: compress evicted messages into ChapterCard, promote Pins, advance epoch.
    pub fn execute_handoff(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
    ) -> SkeletalHandoffResult {
        self.execute_handoff_inner(features, window_messages, reason, false)
    }

    /// On this route retained TaskBriefs are actually sent as live API messages.
    /// Claude SDK handoffs use the tower instead, so leave their pin bodies in it.
    pub(crate) fn execute_api_delegation_handoff(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
    ) -> SkeletalHandoffResult {
        self.execute_handoff_inner(features, window_messages, reason, true)
    }

    fn execute_handoff_inner(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
        live_briefs: bool,
    ) -> SkeletalHandoffResult {
        let previous_epoch_no = self.state.epoch_no;
        let previous_epoch_id = self.state.epoch_id.clone();

        if !features.enable_skeletal_handoff {
            return SkeletalHandoffResult {
                previous_epoch_no,
                previous_epoch_id: previous_epoch_id.clone(),
                new_epoch_no: previous_epoch_no,
                new_epoch_id: previous_epoch_id,
                reason,
                tower: SkeletalTower::disabled(),
                new_chapter_card: None,
                tokens_freed: 0,
                retained_messages: window_messages.to_vec(),
            };
        }

        // 合并旧底座结构化近期抽骨历史与当前窗口增量，按 seq 升序去重，避免多次换窗丢失早期保留对话。
        // Merge persisted structured recent skeletal history with incremental window messages.
        let mut combined_messages: Vec<Message> = Vec::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        for msg in self
            .state
            .recent_skeletal_history
            .iter()
            .chain(window_messages.iter())
        {
            if seen_ids.insert(msg.id.0.clone()) {
                combined_messages.push(msg.clone());
            }
        }
        combined_messages.sort_by_key(|m| m.seq);

        let before_tokens: u64 = combined_messages
            .iter()
            .map(|m| {
                let s = serde_json::to_string(m).unwrap_or_default();
                (s.len() as u64).div_ceil(4)
            })
            .sum();

        // 先将合并历史中被用户 Pin 钉住的消息提升至 pinned_items 永驻区，保证跨多次换窗绝不丢失。
        // Promote pinned messages into permanent pinned_items so Pins survive repeated handoffs.
        for msg in combined_messages.iter().filter(|m| m.is_pinned) {
            self.promote_pinned_message(msg);
        }

        // A root API continuation needs the active turn trigger (real user input, job_notification,
        // or synthetic continuation prompt) plus the latest complete tool exchange belonging to that
        // turn (including parallel tool results and trailing harness notes). Never resurrect an
        // ancient already-answered user question, emit orphan ToolResults, or start with Assistant.
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        // Fold expired unpinned images strictly at this window transition (epoch boundary),
        // computing turn age against the full pre-handoff window before selecting retained messages.
        let folded_window = fold_expired_images(window_messages, image_ttl_turns);
        let folded_combined = fold_expired_images(&combined_messages, image_ttl_turns);
        let retained_messages = if live_briefs && self.delegation_tools_schema.is_none() {
            let mut keep = vec![false; folded_window.len()];
            let trigger_idx = folded_window
                .iter()
                .rposition(is_active_turn_trigger)
                .or_else(|| folded_window.iter().rposition(|m| m.role == Role::User));
            if let Some(t_idx) = trigger_idx {
                keep[t_idx] = true;
            }
            let search_from = trigger_idx.unwrap_or(0);
            if let Some(rel_tool) = folded_window[search_from..]
                .iter()
                .rposition(|m| m.role == Role::Tool)
            {
                let last_tool = search_from + rel_tool;
                // Keep trailing messages after the latest tool result (e.g. harness notes / steers).
                for flag in &mut keep[last_tool..] {
                    *flag = true;
                }
                // Include all contiguous Role::Tool results from the same parallel batch.
                let mut k = last_tool;
                while k > search_from && folded_window[k - 1].role == Role::Tool {
                    k -= 1;
                    keep[k] = true;
                }
            } else if let Some(rel_user) = folded_window[search_from..]
                .iter()
                .rposition(|m| m.role == Role::User)
            {
                // Keep any trailing harness-note continuation after the active trigger.
                let last_user = search_from + rel_user;
                if Some(last_user) != trigger_idx {
                    for flag in &mut keep[last_user..] {
                        *flag = true;
                    }
                }
            }
            let mut retained = finalize_handoff_retained(&folded_window, keep);
            mark_resumed_turn_trigger(&folded_window, &mut retained);
            retained
        } else if self.delegation_tools_schema.is_some() {
            let mut keep = vec![false; folded_combined.len()];
            for (idx, msg) in folded_combined.iter().enumerate() {
                if msg.is_pinned {
                    keep[idx] = true;
                }
            }
            if let Some(last_tool) = folded_combined
                .iter()
                .rposition(|m| m.role == Role::Tool)
            {
                keep[last_tool] = true;
                let mut k = last_tool;
                while k > 0 && folded_combined[k - 1].role == Role::Tool {
                    k -= 1;
                    keep[k] = true;
                }
                for flag in &mut keep[last_tool + 1..] {
                    *flag = true;
                }
            }
            let mut retained = finalize_handoff_retained(&folded_combined, keep);
            mark_resumed_turn_trigger(&folded_combined, &mut retained);
            retained
        } else {
            Vec::new()
        };
        let live_pins = retained_messages.iter().filter(|msg| {
            live_briefs && msg.is_pinned && msg.is_real_user_input()
                && msg.extracted_notes.is_empty()
                && msg.blocks.iter().all(|block| matches!(block, Block::Text { .. }))
        }).map(|msg| msg.id.clone()).collect();

        let budget = self.tower_budget();
        const MAX_COMPACTION_PASSES: usize = 5;
        let card_id = format!(
            "chap-ep{}-{}",
            previous_epoch_no,
            self.state.chapter_cards.len() + 1
        );
        let mut evicted_seqs: BTreeSet<u64> = BTreeSet::new();
        let mut new_chapter_card = None;
        let mut card_slot: Option<usize> = None;
        let mut tier3_retained: Vec<Message> = combined_messages.clone();
        let mut final_tower = {
            let input = self.build_tower_input(budget, &tier3_retained, image_ttl_turns);
            build_skeletal_tower_with_live_pins(&input, features, &live_pins)
        };
        for _ in 0..MAX_COMPACTION_PASSES {
            if final_tower.chapter_compression_candidate_seqs.is_empty() {
                break;
            }
            let before_len = evicted_seqs.len();
            evicted_seqs.extend(final_tower.chapter_compression_candidate_seqs.iter().copied());
            if evicted_seqs.len() == before_len {
                break;
            }
            tier3_retained = combined_messages
                .iter()
                .filter(|m| m.is_pinned || !evicted_seqs.contains(&m.seq))
                .cloned()
                .collect();
            let evicted_vec: Vec<u64> = evicted_seqs.iter().copied().collect();
            if let Some(card) = compress_messages_to_chapter_card(
                card_id.clone(),
                &combined_messages,
                &evicted_vec,
            ) {
                if let Some(idx) = card_slot {
                    if let Some(slot) = self.state.chapter_cards.get_mut(idx) {
                        *slot = card.clone();
                    }
                    new_chapter_card = Some(card);
                } else if let Some(existing_idx) = self
                    .state
                    .chapter_cards
                    .iter()
                    .position(|c| c.start_seq == card.start_seq && c.end_seq == card.end_seq)
                {
                    card_slot = Some(existing_idx);
                } else {
                    card_slot = Some(self.state.chapter_cards.len());
                    self.state.chapter_cards.push(card.clone());
                    new_chapter_card = Some(card);
                }
            }
            let next_input = self.build_tower_input(budget, &tier3_retained, image_ttl_turns);
            final_tower = build_skeletal_tower_with_live_pins(&next_input, features, &live_pins);
        }

        let mut history = without_old_notices(&tier3_retained);
        history.retain(stays_in_skeletal_history);
        self.state.recent_skeletal_history = history;

        let new_epoch_no = previous_epoch_no + 1;
        let new_epoch_id = EpochId(format!("epoch-{}", new_epoch_no));
        self.state.epoch_no = new_epoch_no;
        self.state.epoch_id = new_epoch_id.clone();
        self.state.handoff_advice_level=0;
        self.state.handoff_advice_prompt=None;
        self.state.sealed_layer3_text = if final_tower.rendered_text.is_empty() {
            None
        } else {
            Some(final_tower.rendered_text.clone())
        };
        self.invalidate_epoch_prefix();

        let tokens_freed = before_tokens.saturating_sub(final_tower.total_tokens);

        SkeletalHandoffResult {
            previous_epoch_no,
            previous_epoch_id,
            new_epoch_no,
            new_epoch_id,
            reason,
            tower: final_tower,
            new_chapter_card,
            tokens_freed,
            retained_messages,
        }
    }

    /// 切换 Pin 永驻状态并按最新状态重新锁定 Layer 3（保证 Pin 永驻且后续回合前缀稳定）。
    /// Toggle permanent Pin status across Layer 3 state and re-seal Layer 3 deterministically.
    pub fn toggle_pin(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &mut [Message],
        target_kind: PinTargetKind,
        target_id: &str,
        pinned: bool,
    ) -> bool {
        let mut changed = false;
        match target_kind {
            PinTargetKind::Message => {
                // 同步更新当前窗口与已转入抽骨底座的历史消息，防止二次换窗时旧状态重钉或新 Pin 漏网。
                for msg in window_messages
                    .iter_mut()
                    .chain(self.state.recent_skeletal_history.iter_mut())
                {
                    if msg.id.0 == target_id && msg.is_pinned != pinned {
                        msg.is_pinned = pinned;
                        msg.canonical_bytes_ref = None;
                        changed = true;
                    }
                }
                if pinned {
                    if let Some(msg) = window_messages
                        .iter()
                        .chain(self.state.recent_skeletal_history.iter())
                        .find(|m| m.id.0 == target_id)
                        .cloned()
                    {
                        self.promote_pinned_message(&msg);
                        changed = true;
                    }
                } else {
                    let before = self.state.pinned_items.len();
                    self.state
                        .pinned_items
                        .retain(|p| !(p.kind == "message" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
            PinTargetKind::Note => {
                for note in &mut self.state.notes {
                    if note.id == target_id && note.is_pinned != pinned {
                        note.is_pinned = pinned;
                        changed = true;
                    }
                }
                if !pinned {
                    let before = self.state.pinned_items.len();
                    self.state
                        .pinned_items
                        .retain(|p| !(p.kind == "note" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
            PinTargetKind::FileSlice => {
                let target_key = hot_file_path_key(target_id);
                for hf in &mut self.state.hot_files {
                    if hot_file_path_key(&hf.path_display) == target_key && hf.is_pinned != pinned {
                        hf.is_pinned = pinned;
                        changed = true;
                    }
                }
                if pinned {
                    if !self
                        .state
                        .pinned_items
                        .iter()
                        .any(|p| p.kind == "file_slice" && hot_file_path_key(&p.id) == target_key)
                    {
                        self.state.pinned_items.push(PinnedItem {
                            id: target_id.to_string(),
                            kind: "file_slice".to_string(),
                            title: target_id.to_string(),
                            content: target_id.to_string(),
                            source_seq: None,
                        });
                        changed = true;
                    }
                } else {
                    let before = self.state.pinned_items.len();
                    self.state.pinned_items.retain(|p| {
                        !(p.kind == "file_slice" && hot_file_path_key(&p.id) == target_key)
                    });
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
        }

        // 仅在当前 epoch 尚未锁定 Layer 3 时才构建；窗口期已锁定则保持静态前缀不被中途打破。
        // Preserve intra-epoch cache prefix stability: only build if Layer 3 is not yet sealed.
        if features.enable_skeletal_handoff && self.state.sealed_layer3_text.is_none() {
            self.rebuild_sealed_layer3(features, window_messages);
        } else if !features.enable_skeletal_handoff && changed {
            self.epoch_prefix = None;
            self.prefix_version = self.prefix_version.wrapping_add(1);
        }
        changed
    }

    /// 新增或更新账本笔记条目（按 id 幂等更新）。
    /// Insert or update a ledger note entry by id.
    pub fn upsert_note(&mut self, note: LedgerNoteEntry) {
        if let Some(existing) = self.state.notes.iter_mut().find(|n| n.id == note.id) {
            *existing = note;
        } else {
            self.state.notes.push(note);
        }
    }

    /// 在线合并逻辑：按规范化路径幂等更新并保留既有 Pin。这是热文件 Pin 的唯一合并点，
    /// 其返回值即为持久化与事件重放采用的权威载荷。
    /// Live merge helper preserving the existing Pin; its return value is the single source of truth
    /// that both the Store row and the event payload carry.
    pub fn merge_hot_file_entry(
        hot_files: &mut Vec<HotFileEntry>,
        mut file: HotFileEntry,
    ) -> HotFileEntry {
        let target_key = hot_file_path_key(&file.path_display);
        if let Some(existing) = hot_files
            .iter_mut()
            .find(|f| hot_file_path_key(&f.path_display) == target_key)
        {
            file.is_pinned = file.is_pinned || existing.is_pinned;
            *existing = file.clone();
            file
        } else {
            hot_files.push(file.clone());
            file
        }
    }

    /// 事件重放专用：按规范化路径原样写入事件载荷（含 is_pinned），不再与既有条目合并。
    /// Replay-only: adopt the event payload verbatim; the live actor already performed the merge.
    pub fn apply_hot_file_event(hot_files: &mut Vec<HotFileEntry>, file: HotFileEntry) {
        let target_key = hot_file_path_key(&file.path_display);
        if let Some(existing) = hot_files
            .iter_mut()
            .find(|f| hot_file_path_key(&f.path_display) == target_key)
        {
            *existing = file;
        } else {
            hot_files.push(file);
        }
    }

    /// 新增或更新热文件工作集条目（按 path_display 幂等更新，保留已有 is_pinned）。
    /// Insert or update a hot file workset entry by path_display, preserving existing Pin.
    pub fn upsert_hot_file(&mut self, file: HotFileEntry) {
        let _ = Self::merge_hot_file_entry(&mut self.state.hot_files, file);
    }

    /// 重新构建并锁定当前 epoch 的 Layer 3 抽骨文本（在 Pin 变更或回退后调用）。
    /// Rebuild and lock Layer 3 skeletal tower text for the current state.
    pub fn rebuild_sealed_layer3(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
    ) -> SkeletalTower {
        if !features.enable_skeletal_handoff {
            self.state.sealed_layer3_text = None;
            self.invalidate_epoch_prefix();
            return SkeletalTower::disabled();
        }
        let budget = self.tower_budget();
        let mut combined: Vec<Message> = Vec::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        for msg in self
            .state
            .recent_skeletal_history
            .iter()
            .chain(window_messages.iter())
        {
            if seen_ids.insert(msg.id.0.clone()) {
                combined.push(msg.clone());
            }
        }
        combined.sort_by_key(|m| m.seq);
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        let tower_input = self.build_tower_input(budget, &combined, image_ttl_turns);
        let tower = build_skeletal_tower(&tower_input, features);
        self.state.sealed_layer3_text = if tower.rendered_text.is_empty() {
            None
        } else {
            Some(tower.rendered_text.clone())
        };
        self.invalidate_epoch_prefix();
        tower
    }

    /// 为当前上下文规范拼装结果计算一个独立于具体消息的上下文 Spec BlobRef。
    /// Compute deterministic BlobRef for serialized tower state snapshot.
    pub fn snapshot_blob(&self) -> BlobRef {
        let bytes = serde_json::to_vec(&self.state).unwrap_or_default();
        BlobRef::from_bytes(&bytes, "application/json")
    }

    pub(crate) fn set_ledger_in_handoff(&mut self, carried: bool) {
        self.ledger_in_handoff = carried;
    }

    /// 桥接换窗正文要用的塔。只预览，不改动引擎：封存的塔仍带账本，供之后换通道时使用。
    /// The tower for a bridge handoff message, which has its own ledger section. A preview only: the
    /// sealed tower still carries the ledger for a later switch to another channel.
    pub fn preview_bridge_handoff(&self, features: &HarnessFeatures, window_messages: &[Message]) -> SkeletalHandoffResult {
        let mut preview = self.clone();
        preview.ledger_in_handoff = true;
        preview.execute_handoff(features, window_messages, HandoffReason::UrgeThreshold)
    }

    /// 交接正文自带每个任务的最新账本，塔里就不再重复；只有更早的“决定”是塔独有的。
    /// The handoff message lists the latest entry of each task, so the tower does not repeat it. Turning
    /// that entry into a tombstone still marks the task's older entries historical: settled decisions stay.
    fn tower_notes(&self) -> Vec<LedgerNoteEntry> {
        let mut notes = self.state.notes.clone();
        if !self.ledger_in_handoff { return notes; }
        let mut listed = BTreeSet::new();
        for note in notes.iter_mut().rev() {
            let Some(task) = note.task_key.clone() else { continue };
            // An inline progress note older than the task's ledger entry is out of date as well.
            let covered = if note.id.starts_with("bridge-ledger-") { listed.insert(task) }
                else { note.kind == "progress" && listed.contains(&task) };
            if covered && !note.is_pinned { note.status = Some("revoked".into()); }
        }
        notes
    }

    fn build_tower_input(
        &self,
        budget: TowerBudget,
        window_messages: &[Message],
        image_ttl_turns: u64,
    ) -> SkeletalTowerInput {
        SkeletalTowerInput {
            budget,
            core_ledger_summary: self.state.core_ledger_summary.clone(),
            pinned_items: self.state.pinned_items.clone(),
            notes: self.tower_notes(),
            hot_files: self.state.hot_files.clone(),
            chapter_cards: self.state.chapter_cards.clone(),
            messages: without_old_notices(window_messages),
            image_ttl_turns,
        }
    }

    fn promote_pinned_message(&mut self, msg: &Message) {
        if self
            .state
            .pinned_items
            .iter()
            .any(|p| p.kind == "message" && p.id == msg.id.0)
        {
            return;
        }
        let mut text_parts = Vec::new();
        for b in &msg.blocks {
            match b {
                Block::Text { text } => {
                    let norm = normalize_newlines(text.trim());
                    if !norm.is_empty() {
                        text_parts.push(norm);
                    }
                }
                Block::SystemSquash { summary, .. } => {
                    let norm = normalize_newlines(summary.trim());
                    if !norm.is_empty() {
                        text_parts.push(norm);
                    }
                }
                Block::Image { blob, alt_text } => {
                    let alt = alt_text.as_deref().unwrap_or("已钉住图像");
                    text_parts.push(format!("[📌 图像 #{}: {}]", blob.rev_short, alt));
                }
                _ => {}
            }
        }
        let content = if text_parts.is_empty() {
            msg.skeletal_summary.clone()
        } else {
            text_parts.join(" ")
        };
        let role_tag = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool => "tool",
        };
        self.state.pinned_items.push(PinnedItem {
            id: msg.id.0.clone(),
            kind: "message".to_string(),
            title: format!("{} #{}", role_tag, msg.seq),
            content,
            source_seq: Some(msg.seq),
        });
    }
}
