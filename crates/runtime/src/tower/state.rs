//! The state of a context window, as it is stored and restored.

use harness_context::{ChapterCard, HandoffReason, HotFileEntry, LedgerNoteEntry, PinnedItem, SkeletalTower};
use harness_types::{EpochId, Message};
use serde::{Deserialize, Serialize};

/// 抽骨记忆塔与纪元运行时快照 / Runtime snapshot of the 15k skeletal tower and active epoch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TowerStateSnapshot {
    /// Epoch, system layers and tool catalog of the run that this delegation continues.
    #[serde(rename = "legacy_prompt_prefix", default, skip_serializing_if = "Option::is_none")]
    pub inherited_prompt_prefix: Option<(u64, Vec<String>, serde_json::Value)>,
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
            inherited_prompt_prefix: None,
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
