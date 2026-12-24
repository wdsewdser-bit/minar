//! What the tower is built from, and what comes out.

use harness_types::message::Message;
use serde::{Deserialize, Serialize};

use super::image_fold::DEFAULT_IMAGE_TTL_TURNS;

/// Standard Layer 3 skeletal tower ceiling (15,000 tokens, split 2:3:10 across 3 tiers).
const DEFAULT_TOWER_TOTAL_TOKENS: u64 = 15_000;

/// A smaller window gives the tower a quarter of its tokens instead.
const PROPORTIONAL_SCALE_CUTOFF_TOKENS: u64 = 60_000;

/// Token budget for the 3-level skeletal memory tower.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TowerBudget {
    pub total_tokens: u64,
    pub tier1_tokens: u64,
    pub tier2_tokens: u64,
    pub tier3_tokens: u64,
}

impl Default for TowerBudget {
    fn default() -> Self {
        Self { total_tokens: 15_000, tier1_tokens: 2_000, tier2_tokens: 3_000, tier3_tokens: 10_000 }
    }
}

impl TowerBudget {
    /// The standard tower, or a quarter of a small window split in the same way.
    pub fn for_effective_limit(effective_limit: u64) -> Self {
        if effective_limit >= PROPORTIONAL_SCALE_CUTOFF_TOKENS {
            return Self::default();
        }
        let total = (effective_limit.saturating_mul(25) / 100).min(DEFAULT_TOWER_TOTAL_TOKENS);
        let tier1 = total.saturating_mul(2) / 15;
        let tier2 = total.saturating_mul(3) / 15;
        let tier3 = total.saturating_sub(tier1).saturating_sub(tier2);
        Self { total_tokens: total, tier1_tokens: tier1, tier2_tokens: tier2, tier3_tokens: tier3 }
    }
}

/// User-pinned item. Durable even when an old projection is evicted from Tier 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedItem {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_seq: Option<u64>,
}

/// Ledger note entry for Tier 1 assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerNoteEntry {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_seq: Option<u64>,
    pub is_pinned: bool,
}

/// Hot file workset entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotFileEntry {
    pub path_display: String,
    pub rev_short: String,
    pub last_touched_seq: u64,
    pub is_pinned: bool,
}

/// Tier 2 historical chapter card (~350 tokens/card, preserving user_quotes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterCard {
    pub id: String,
    pub start_seq: u64,
    pub end_seq: u64,
    pub title: String,
    pub user_quotes: Vec<String>,
    pub outcome_summary: String,
    pub token_count: u64,
}

/// Pure input for building the 3-level skeletal tower.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkeletalTowerInput {
    pub budget: TowerBudget,
    pub core_ledger_summary: String,
    pub pinned_items: Vec<PinnedItem>,
    pub notes: Vec<LedgerNoteEntry>,
    pub hot_files: Vec<HotFileEntry>,
    pub chapter_cards: Vec<ChapterCard>,
    pub messages: Vec<Message>,
    #[serde(default = "default_image_ttl_turns")]
    pub image_ttl_turns: u64,
}

fn default_image_ttl_turns() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

/// Built 3-level skeletal tower result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkeletalTower {
    pub enabled: bool,
    pub tier1_text: String,
    pub tier2_text: String,
    pub tier3_text: String,
    pub rendered_text: String,
    pub tier1_tokens: u64,
    pub tier2_tokens: u64,
    pub tier3_tokens: u64,
    pub total_tokens: u64,
    /// True if message pin previews had to be shortened or the permanent pins exceed the Tier 1 soft budget.
    pub pinned_overflow: bool,
    /// Message seqs evicted from Tier 3 due to budget, candidates for chapter_card compression.
    pub chapter_compression_candidate_seqs: Vec<u64>,
}

impl SkeletalTower {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            tier1_text: String::new(),
            tier2_text: String::new(),
            tier3_text: String::new(),
            rendered_text: String::new(),
            tier1_tokens: 0,
            tier2_tokens: 0,
            tier3_tokens: 0,
            total_tokens: 0,
            pinned_overflow: false,
            chapter_compression_candidate_seqs: Vec::new(),
        }
    }
}
