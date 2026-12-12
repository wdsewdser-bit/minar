//! 四档抽象模型池与思考强度选择类型（SPEC 3.1）。
//! Four-tier abstract model pool and thinking-level selector types (SPEC 3.1).

use serde::{Deserialize, Serialize};
use crate::ids::ProviderId;

/// 四档抽象能力模型池 / Four abstract model capability tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// 极速轻量档（如 Haiku / DS-Flash 关闭思考）/ Ultra-fast lightweight tier.
    Low,
    /// 主力腰部档（如 AGY 4h / DS-Flash / Sonnet）/ Workhorse default tier.
    Med,
    /// 旗舰攻坚档（如 Claude Opus / AGY 4a / AGY 4c）/ Flagship tier.
    High,
    /// 超旗舰极限档（如 Claude Fable / GPT-6 Astra）/ Extreme flagship tier.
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
        Self {
            main: Tier::High,
            lead: Tier::Med,
            one_shot: Tier::Low,
            resident: Tier::Med,
            review: Tier::High,
        }
    }
}

/// 模型思考强度档位 / Model reasoning / thinking intensity level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    /// 关闭思考 / Thinking disabled.
    Off,
    /// 低强度思考 / Low thinking effort.
    Low,
    /// 中等强度思考 / Medium thinking effort.
    Medium,
    /// 高强度思考 / High thinking effort.
    High,
    /// 极高思考 / Extra-high thinking effort.
    XHigh,
    /// 最高思考 / Maximum thinking effort.
    Max,
    /// Native GPT-6.3 persistent reasoning, not an automatic effort tier.
    Persistent,
}

/// 越级/切换模型或思考强度的有效时长 / Lifetime of a model or thinking override.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideDuration {
    /// 仅下一步请求有效 / Valid for the next single request only.
    Once,
    /// 仅本回合有效，Idle 后弹回 baseline_tier / Valid for this turn, auto-reverts on Idle.
    Turn,
    /// 持久生效（新基准）/ Persistently pinned as the new baseline.
    Pinned,
}

/// 模型与思考强度选择器 / Model and thinking-level override selector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    /// 显式模型别名，如 "claude/fable" 或 "agy/4a" / Explicit model alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    pub duration: OverrideDuration,
}

/// 单个档位的绑定目标（主/备）/ Target provider+model binding for a tier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBindingTarget {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub default_thinking: ThinkingLevel,
}

/// 档位绑定信息（对应 tier.list）/ Tier binding entry returned by tier.list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierBindingInfo {
    pub tier: Tier,
    pub primary: TierBindingTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<TierBindingTarget>,
}

/// 模型池可用项 / Available model entry in the user's enabled model pool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPoolItem {
    pub provider_id: ProviderId,
    pub model_id: String,
    /// 显示别名，例如 "agy/4h" / Canonical alias such as "agy/4h".
    pub alias: String,
    pub default_thinking: ThinkingLevel,
    pub supports_vision: bool,
    pub context_window: u64,
    pub max_output_tokens: u64,
}
