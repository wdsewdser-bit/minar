//! The context of a session: what a request contains, what is remembered, and the change to a new window.

use std::collections::BTreeSet;

use harness_context::skeletal_tower::LedgerNoteEntry;
use harness_context::{build_skeletal_tower, effective_context_limit, SkeletalTower, SkeletalTowerInput, TowerBudget};
use harness_types::{BlobRef, HarnessFeatures, Message};

use self::assemble::EpochPrefixCache;
use self::retention::{stays_in_skeletal_history, without_old_notices};

pub(crate) use self::assemble::hash_features_for_prefix;
pub use self::config::{ContextAssemblyConfig, CHANGE_DISCIPLINE};
pub(crate) use self::hot_files::hot_file_path_key;
pub use self::state::{SkeletalHandoffResult, TowerStateSnapshot};

mod assemble;
mod config;
mod handoff;
mod hot_files;
mod pins;
mod retention;
mod state;

/// Limit for the recent conversation (what the user and the assistant said) carried across a window switch.
const CONVERSATION_TOKENS: u64 = 7_000;

/// Coordinator for 15k skeletal tower & byte-stable context assembly.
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
    /// Set for a handoff whose first message carries the latest ledger entry of each task itself.
    ledger_in_handoff: bool,
    state: TowerStateSnapshot,
}

impl TowerEngine {
    pub fn new(config: ContextAssemblyConfig) -> Self {
        Self::from_snapshot(config, TowerStateSnapshot::default())
    }

    pub fn from_snapshot(config: ContextAssemblyConfig, mut state: TowerStateSnapshot) -> Self {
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
            ledger_in_handoff: false,
        }
    }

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

    /// Compute effective context limit and 15k tower budget.
    pub fn tower_budget(&self) -> TowerBudget {
        let effective_limit =
            effective_context_limit(&self.config.limits, self.config.model_window, self.config.max_output_reserve);
        let mut budget = TowerBudget::for_effective_limit(effective_limit);
        // Bare tool signposts and full notices no longer take conversation room; keep what they used out of the prompt.
        budget.tier3_tokens = budget.tier3_tokens.min(CONVERSATION_TOKENS);
        budget.total_tokens = budget.tier1_tokens + budget.tier2_tokens + budget.tier3_tokens;
        budget
    }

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

    /// Compute deterministic BlobRef for serialized tower state snapshot.
    pub fn snapshot_blob(&self) -> BlobRef {
        let bytes = serde_json::to_vec(&self.state).unwrap_or_default();
        BlobRef::from_bytes(&bytes, "application/json")
    }

    pub(crate) fn set_ledger_in_handoff(&mut self, carried: bool) {
        self.ledger_in_handoff = carried;
    }

    /// The handoff message lists the latest entry of each task, so the tower does not repeat it. Turning
    /// that entry into a tombstone still marks the task's older entries historical: settled decisions stay.
    fn tower_notes(&self) -> Vec<LedgerNoteEntry> {
        let mut notes = self.state.notes.clone();
        if !self.ledger_in_handoff {
            return notes;
        }
        let mut listed = BTreeSet::new();
        for note in notes.iter_mut().rev() {
            let Some(task) = note.task_key.clone() else { continue };
            // An inline progress note older than the task's ledger entry is out of date as well.
            let covered = if note.id.starts_with("bridge-ledger-") {
                listed.insert(task)
            } else {
                note.kind == "progress" && listed.contains(&task)
            };
            if covered && !note.is_pinned {
                note.status = Some("revoked".into());
            }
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
}
