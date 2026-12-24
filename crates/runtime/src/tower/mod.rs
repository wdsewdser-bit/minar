//! The context of a session: what a request contains, what is remembered, and the change to a new window.

use std::collections::{BTreeMap, BTreeSet};

use harness_context::{build_skeletal_tower, effective_context_limit, SkeletalTower, SkeletalTowerInput, TowerBudget};
use harness_types::{BlobRef, HarnessFeatures, Message};

use self::assemble::EpochPrefixCache;
use self::retention::stays_in_skeletal_history;

pub(crate) use self::assemble::hash_features_for_prefix;
pub use self::config::ContextAssemblyConfig;
pub(crate) use self::hot_files::hot_file_path_key;
pub use self::state::{SkeletalHandoffResult, TowerStateSnapshot};

mod assemble;
mod config;
mod handoff;
mod hot_files;
mod pins;
mod retention;
mod state;

/// 抽骨记忆塔与确定性三明治请求组装协调器 / Coordinator for 15k skeletal tower & byte-stable context assembly.
#[derive(Clone, Debug)]
pub struct TowerEngine {
    config: ContextAssemblyConfig,
    base_config: ContextAssemblyConfig,
    routed_base_thresholds: harness_types::features::ContextThresholds,
    feature_handoff_thresholds: (Option<u8>, Option<u8>),
    local_data_bytes: u64,
    resolved_window: Option<u64>,
    /// Standing layers of the current epoch, so that their bytes cannot drift between two turns.
    epoch_prefix: Option<EpochPrefixCache>,
    delegation_tools_schema: Option<serde_json::Value>,
    /// Set for a handoff whose first message already carries the ledger's standing rules.
    omit_standing_notes: bool,
    state: TowerStateSnapshot,
}

impl TowerEngine {
    pub fn new(config: ContextAssemblyConfig) -> Self {
        Self::from_snapshot(config, TowerStateSnapshot::default())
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
            state,
            epoch_prefix: None,
            delegation_tools_schema: None,
            omit_standing_notes: false,
        }
    }

    /// 同步来自 `HarnessFeatures` 的用户自定义换窗阈值，确保路由刷新 `update_model_context` 后仍严格生效。
    /// Sync user-configured handoff thresholds from `HarnessFeatures` so `update_model_context` always respects them.
    pub fn set_feature_handoff_thresholds(&mut self, soft_remind_percent: Option<u8>, force_percent: Option<u8>) {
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
        self.config.limits.thresholds = f.apply_handoff_thresholds(self.routed_base_thresholds.clone());
    }

    fn effective_limits_for_features(&self, features: &HarnessFeatures) -> harness_types::features::ContextLimits {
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

    /// 替换全部塔快照状态（用于 `RestoreFromStoreEvents`），同步清除旧内存 `epoch_prefix` 缓存。
    /// Replace full tower snapshot state (e.g. on restore) while clearing any stale in-memory `epoch_prefix`.
    pub fn replace_state(&mut self, state: TowerStateSnapshot) {
        self.state = state;
        self.epoch_prefix = None;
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
        let effective_limit =
            effective_context_limit(&self.config.limits, self.config.model_window, self.config.max_output_reserve);
        TowerBudget::for_effective_limit(effective_limit)
    }

    /// 重新构建并锁定当前 epoch 的 Layer 3 抽骨文本（在 Pin 变更或回退后调用）。
    /// Rebuild and lock Layer 3 skeletal tower text for the current state.
    pub fn rebuild_sealed_layer3(&mut self, features: &HarnessFeatures, window_messages: &[Message]) -> SkeletalTower {
        if !features.enable_skeletal_handoff {
            self.state.sealed_layer3_text = None;
            self.invalidate_epoch_prefix();
            return SkeletalTower::disabled();
        }
        let budget = self.tower_budget();
        let mut combined: Vec<Message> = Vec::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        for msg in self.state.recent_skeletal_history.iter().chain(window_messages.iter()) {
            if seen_ids.insert(msg.id.0.clone()) {
                combined.push(msg.clone());
            }
        }
        combined.sort_by_key(|m| m.seq);
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        let tower_input = self.build_tower_input(budget, &combined, image_ttl_turns);
        let tower = build_skeletal_tower(&tower_input, features);
        self.state.sealed_layer3_text =
            if tower.rendered_text.is_empty() { None } else { Some(tower.rendered_text.clone()) };
        self.invalidate_epoch_prefix();
        tower
    }

    /// 为当前上下文规范拼装结果计算一个独立于具体消息的上下文 Spec BlobRef。
    /// Compute deterministic BlobRef for serialized tower state snapshot.
    pub fn snapshot_blob(&self) -> BlobRef {
        let bytes = serde_json::to_vec(&self.state).unwrap_or_default();
        BlobRef::from_bytes(&bytes, "application/json")
    }

    pub(crate) fn set_omit_standing_notes(&mut self, omit: bool) {
        self.omit_standing_notes = omit;
    }

    fn build_tower_input(
        &self,
        budget: TowerBudget,
        window_messages: &[Message],
        image_ttl_turns: u64,
    ) -> SkeletalTowerInput {
        // The handoff message carries the standing rules of open tasks; a finished task keeps its own.
        // The last note of a task holds its status.
        let task_status: BTreeMap<_, _> = if self.omit_standing_notes {
            self.state.notes.iter().map(|note| (note.task_key.as_deref(), note.status.as_deref())).collect()
        } else {
            BTreeMap::new()
        };
        SkeletalTowerInput {
            budget,
            core_ledger_summary: self.state.core_ledger_summary.clone(),
            pinned_items: self.state.pinned_items.clone(),
            notes: self
                .state
                .notes
                .iter()
                .cloned()
                .map(|mut note| {
                    let status = task_status.get(&note.task_key.as_deref()).copied().flatten();
                    let open = matches!(status, Some("active" | "blocked"));
                    if open && note.id.starts_with("bridge-ledger-") {
                        if let Ok(serde_json::Value::Object(mut entry)) = serde_json::from_str(&note.content) {
                            entry.remove("standing");
                            note.content = serde_json::Value::Object(entry).to_string();
                        }
                    }
                    note
                })
                .collect(),
            hot_files: self.state.hot_files.clone(),
            chapter_cards: self.state.chapter_cards.clone(),
            messages: window_messages.to_vec(),
            image_ttl_turns,
        }
    }
}
