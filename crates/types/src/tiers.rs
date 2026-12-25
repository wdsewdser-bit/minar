//! Four-tier abstract model pool and thinking-level selector types.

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

impl Tier {
    pub const ALL: [Self; 4] = [Self::Low, Self::Med, Self::High, Self::XHigh];

    /// The name in settings, stored rows and messages; serde writes the same one.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Med => "med",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }
}

impl std::str::FromStr for Tier {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        Self::ALL.into_iter().find(|tier| tier.as_str() == name).ok_or(())
    }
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

impl ThinkingLevel {
    pub const ALL: [Self; 7] =
        [Self::Off, Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max, Self::Persistent];

    /// The name in settings, stored rows and messages; serde writes the same one.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Persistent => "persistent",
        }
    }
}

impl std::str::FromStr for ThinkingLevel {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        Self::ALL.into_iter().find(|level| level.as_str() == name).ok_or(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_tiers_and_thinking_levels_are_the_ones_serde_writes() {
        for tier in Tier::ALL {
            assert_eq!(serde_json::to_value(tier).unwrap(), tier.as_str());
            assert_eq!(tier.as_str().parse(), Ok(tier));
        }
        for level in ThinkingLevel::ALL {
            assert_eq!(serde_json::to_value(level).unwrap(), level.as_str());
            assert_eq!(level.as_str().parse(), Ok(level));
        }
        assert_eq!("High".parse::<Tier>(), Err(()));
        assert_eq!("".parse::<ThinkingLevel>(), Err(()));
    }
}
