//! Four-tier abstract model pool and thinking-level selector types (SPEC 3.1).

use crate::ids::ProviderId;
use serde::{Deserialize, Serialize};

/// Four abstract model capability tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Ultra-fast lightweight tier.
    Low,
    /// Workhorse default tier.
    Med,
    /// Flagship tier.
    High,
    /// Extreme flagship tier.
    XHigh,
}

/// Machine defaults for new Ultra participants. A running or resumed card never consults these.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UltraDefaultTiers {
    pub main: Tier,
    pub lead: Tier,
    pub one_shot: Tier,
    pub resident: Tier,
    pub review: Tier,
}

impl Default for UltraDefaultTiers {
    fn default() -> Self {
        Self { main: Tier::High, lead: Tier::Med, one_shot: Tier::Low, resident: Tier::Med, review: Tier::High }
    }
}

/// thinking intensity level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    /// Thinking disabled.
    Off,
    /// Low thinking effort.
    Low,
    /// Medium thinking effort.
    Medium,
    /// High thinking effort.
    High,
    /// Extra-high thinking effort.
    XHigh,
    /// Maximum thinking effort.
    Max,
    /// Native GPT-6.3 persistent reasoning, not an automatic effort tier.
    Persistent,
}

/// Lifetime of a model or thinking override.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideDuration {
    /// Valid for the next single request only.
    Once,
    /// Valid for this turn, auto-reverts on Idle.
    Turn,
    /// Persistently pinned as the new baseline.
    Pinned,
}

/// Model and thinking-level override selector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    /// Explicit model alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    pub duration: OverrideDuration,
}

/// Target provider+model binding for a tier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBindingTarget {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub default_thinking: ThinkingLevel,
}

/// Tier binding entry returned by tier.list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBindingInfo {
    pub tier: Tier,
    pub primary: TierBindingTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<TierBindingTarget>,
}

/// Available model entry in the user's enabled model pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPoolItem {
    pub provider_id: ProviderId,
    pub model_id: String,
    /// Alias shown to the user, for example "agy/4h".
    pub alias: String,
    pub default_thinking: ThinkingLevel,
    pub supports_vision: bool,
    pub context_window: u64,
    pub max_output_tokens: u64,
}
