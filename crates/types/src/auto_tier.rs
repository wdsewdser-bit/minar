//! Explicit per-session auto/manual selection, cache identity and turn-boundary hysteresis.
use crate::{ChannelKind, QuotaSource, ThinkingLevel, Tier, TierBindingTarget};
use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoTierMode {
    Tier,
    #[default]
    Effort,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoSelection {
    pub tier_auto: bool,
    pub effort_auto: bool,
    pub baseline_tier: Tier,
    #[serde(rename = "baseline_effort")]
    pub baseline_thinking: ThinkingLevel,
}
impl AutoSelection {
    pub fn manual(tier: Tier, effort: ThinkingLevel) -> Self {
        Self { tier_auto: false, effort_auto: false, baseline_tier: tier, baseline_thinking: effort }
    }
    pub fn enabled(&self, mode: AutoTierMode) -> bool {
        match mode {
            AutoTierMode::Tier => self.tier_auto,
            AutoTierMode::Effort => self.effort_auto,
        }
    }
}
/// Same provider+model and unchanged thinking is free everywhere. Thinking-only switches
/// are free ONLY on the subscriptions of Claude and GPT, not for look-alike API model IDs.
pub fn tier_switch_breaks_cache(
    channel: Option<ChannelKind>,
    old: &TierBindingTarget,
    new: &TierBindingTarget,
) -> bool {
    if old.provider_id != new.provider_id || old.model_id != new.model_id {
        return true;
    }
    if old.default_thinking == new.default_thinking {
        return false;
    }
    let either = |level: ThinkingLevel| old.default_thinking == level || new.default_thinking == level;
    match channel.map(ChannelKind::quota_source) {
        // Turning thinking off changes the thinking type, which no model keeps.
        Some(QuotaSource::Claude) => either(ThinkingLevel::Off) || !claude_effort_keeps_cache(&old.model_id),
        // Persistent uses its own request layout, so it shares no prefix with the other levels.
        Some(QuotaSource::ChatGpt) => either(ThinkingLevel::Persistent),
        _ => true,
    }
}
/// Claude Code keeps the cache across effort changes from Fable 5.1 and Opus/Sonnet/Haiku 5.5 on;
/// earlier models keep one cache per level. Names without a version are aliases of current models.
fn claude_effort_keeps_cache(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("claude-") else {
        return true;
    };
    let mut parts = rest.split(['-', '[']);
    let family = parts.next().unwrap_or_default();
    let mut number = || parts.next().and_then(|part| part.parse::<u32>().ok()).filter(|n| *n < 100);
    let Some(major) = number() else {
        return true;
    };
    let since = if matches!(family, "fable" | "mythos") { (5, 1) } else { (5, 5) };
    (major, number().unwrap_or(0)) >= since
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TierAdvice {
    pub input_id: String,
    pub mode: AutoTierMode,
    pub suggested: Option<Tier>,
    #[serde(rename = "suggested_effort")]
    pub suggested_thinking: Option<ThinkingLevel>,
    pub baseline_tier: Tier,
    #[serde(rename = "baseline_effort")]
    pub baseline_thinking: ThinkingLevel,
    pub score: Option<f64>,
    pub reason: String,
    pub downgrade_confirmations: u8,
    #[serde(default)]
    pub shadow: bool,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TierDecision {
    pub advice: TierAdvice,
    pub previous: Tier,
    pub selected: Tier,
    pub previous_effort: Option<ThinkingLevel>,
    pub selected_effort: Option<ThinkingLevel>,
    pub adopted: bool,
    pub reason: String,
    pub downgrade_streak: u8,
    pub switch_breaks_cache: bool,
    pub cache_rebuild: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TierHistory {
    candidate: Option<(AutoTierMode, u8, u8)>,
    streak: u8,
}
fn effort_rank(e: ThinkingLevel) -> u8 {
    match e {
        ThinkingLevel::Off => 0,
        ThinkingLevel::Low => 1,
        ThinkingLevel::Medium => 2,
        ThinkingLevel::High => 3,
        ThinkingLevel::XHigh => 4,
        ThinkingLevel::Max | ThinkingLevel::Persistent => 5,
    }
}
impl TierHistory {
    fn choose(
        &mut self,
        mode: AutoTierMode,
        current: u8,
        suggested: Option<u8>,
        explicit: bool,
        cost: bool,
        n: u8,
    ) -> (bool, &'static str) {
        if explicit {
            self.reset();
            return (false, "explicit_selection");
        }
        let Some(next) = suggested else {
            self.reset();
            return (false, "api_unavailable_baseline");
        };
        if next == current {
            self.reset();
            return (true, "same_value_cache_preserved");
        }
        if !cost {
            self.reset();
            return (true, "cache_free_switch");
        }
        if next > current {
            self.reset();
            return (true, "upgrade");
        }
        if n == 0 {
            self.reset();
            return (false, "upgrade_only");
        }
        let candidate = Some((mode, current, next));
        self.streak = if self.candidate == candidate { self.streak.saturating_add(1) } else { 1 };
        self.candidate = candidate;
        if self.streak >= n {
            self.reset();
            (true, "confirmed_downgrade")
        } else {
            (false, "downgrade_wait_cache_preserved")
        }
    }
    pub fn decide(&mut self, current: Tier, explicit: bool, advice: TierAdvice) -> TierDecision {
        self.decide_with_cache(current, explicit, advice, true)
    }
    pub fn decide_with_cache(&mut self, current: Tier, explicit: bool, advice: TierAdvice, cost: bool) -> TierDecision {
        let (adopted, reason) = self.choose(
            AutoTierMode::Tier,
            current as u8,
            advice.suggested.map(|v| v as u8),
            explicit,
            cost,
            advice.downgrade_confirmations,
        );
        let selected = if adopted {
            advice.suggested.unwrap()
        } else if !explicit && advice.suggested.is_none() {
            advice.baseline_tier
        } else {
            current
        };
        TierDecision {
            advice,
            previous: current,
            selected,
            previous_effort: None,
            selected_effort: None,
            adopted,
            reason: reason.into(),
            downgrade_streak: self.streak,
            switch_breaks_cache: cost,
            cache_rebuild: false,
        }
    }
    pub fn decide_effort(
        &mut self,
        tier: Tier,
        current: ThinkingLevel,
        mapped: Option<ThinkingLevel>,
        explicit: bool,
        advice: TierAdvice,
        cost: bool,
    ) -> TierDecision {
        let (adopted, reason) = self.choose(
            AutoTierMode::Effort,
            effort_rank(current),
            mapped.map(effort_rank),
            explicit,
            cost,
            advice.downgrade_confirmations,
        );
        let selected = if adopted {
            mapped.unwrap()
        } else if !explicit && advice.suggested_thinking.is_none() {
            advice.baseline_thinking
        } else {
            current
        };
        let reason = if mapped.is_none() && advice.suggested_thinking.is_some() && !explicit {
            "unsupported_effort"
        } else {
            reason
        };
        TierDecision {
            advice,
            previous: tier,
            selected: tier,
            previous_effort: Some(current),
            selected_effort: Some(selected),
            adopted,
            reason: reason.into(),
            downgrade_streak: self.streak,
            switch_breaks_cache: cost,
            cache_rebuild: false,
        }
    }
    pub fn reset(&mut self) {
        self.candidate = None;
        self.streak = 0;
    }
}
pub fn decision_input(tier: Tier, effort: ThinkingLevel, user: &str, assistant: &str) -> String {
    let tail = assistant.chars().rev().take(1500).collect::<String>().chars().rev().collect::<String>();
    serde_json::json!({"current_tier":tier,"current_effort":effort,"user_message":user.chars().take(8000).collect::<String>(),"previous_assistant_tail":tail}).to_string()
}
pub fn relative_tier(current: Tier, direction: &str) -> Tier {
    match direction {
        "up" => match current {
            Tier::Low => Tier::Med,
            Tier::Med => Tier::High,
            _ => current,
        },
        "down" => match current {
            Tier::XHigh => Tier::High,
            Tier::High => Tier::Med,
            Tier::Med => Tier::Low,
            _ => current,
        },
        _ => current,
    }
}
pub fn relative_effort(current: ThinkingLevel, direction: &str) -> ThinkingLevel {
    use ThinkingLevel::*;
    match direction {
        "up" => match current {
            Off => Low,
            Low => Medium,
            Medium => High,
            High => XHigh,
            XHigh => Max,
            Max => Max,
            Persistent => Persistent,
        },
        "down" => match current {
            Max => XHigh,
            XHigh => High,
            High => Medium,
            Medium => Low,
            Low => Off,
            Off => Off,
            Persistent => Persistent,
        },
        _ => current,
    }
}
pub fn accepted_direction(direction: &str, confidence: Option<f64>, up: f64, down: f64, protected: bool) -> &str {
    if direction == "down" && (protected || confidence.is_none_or(|c| c < down))
        || direction == "up" && confidence.is_none_or(|c| c < up)
    {
        "keep"
    } else {
        direction
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn advice(t: Option<Tier>, n: u8) -> TierAdvice {
        TierAdvice {
            input_id: "i".into(),
            mode: AutoTierMode::Tier,
            suggested: t,
            suggested_thinking: None,
            baseline_tier: Tier::High,
            baseline_thinking: ThinkingLevel::Medium,
            score: Some(0.5),
            reason: "test".into(),
            downgrade_confirmations: n,
            shadow: false,
            direction: None,
            confidence: None,
        }
    }
    #[test]
    fn short_followups_preserve_difficult_context_and_current_value() {
        for short in ["继续", "好", "修一下"] {
            let previous = format!("{}正在证明跨区域账本守恒，复杂工作尚未结束", "旧".repeat(2000));
            let input: serde_json::Value =
                serde_json::from_str(&decision_input(Tier::High, ThinkingLevel::High, short, &previous)).unwrap();
            assert_eq!(input["current_effort"], "high");
            assert_eq!(input["user_message"], short);
            assert_eq!(input["previous_assistant_tail"].as_str().unwrap().chars().count(), 1500);
            assert!(input["previous_assistant_tail"].as_str().unwrap().ends_with("复杂工作尚未结束"));
            assert_eq!(
                relative_effort(ThinkingLevel::High, accepted_direction("down", Some(0.6), 0.6, 0.85, false)),
                ThinkingLevel::High
            );
        }
    }
    #[test]
    fn relative_short_followup_and_slump_protection() {
        assert_eq!(accepted_direction("down", Some(0.7), 0.6, 0.85, false), "keep");
        assert_eq!(accepted_direction("down", Some(0.99), 0.6, 0.85, true), "keep");
        assert_eq!(accepted_direction("up", Some(0.7), 0.6, 0.85, true), "up");
        for short in ["继续", "好", "修一下"] {
            let _ = short;
            assert_eq!(
                relative_effort(ThinkingLevel::High, accepted_direction("down", Some(0.5), 0.6, 0.85, false)),
                ThinkingLevel::High
            );
        }
    }
    #[test]
    fn explicit_always_wins() {
        let d = TierHistory::default().decide(Tier::Low, true, advice(Some(Tier::High), 2));
        assert_eq!(d.selected, Tier::Low);
        assert!(!d.adopted);
    }
    #[test]
    fn upgrade_only_never_downgrades() {
        let mut h = TierHistory::default();
        for _ in 0..4 {
            assert_eq!(h.decide(Tier::High, false, advice(Some(Tier::Low), 0)).selected, Tier::High);
        }
        assert_eq!(h.decide(Tier::Low, false, advice(Some(Tier::Med), 0)).selected, Tier::Med);
    }
    #[test]
    fn two_consecutive_identical_lower_suggestions() {
        let mut h = TierHistory::default();
        assert_eq!(h.decide(Tier::High, false, advice(Some(Tier::Med), 2)).selected, Tier::High);
        assert_eq!(h.decide(Tier::High, false, advice(Some(Tier::Med), 2)).selected, Tier::Med);
    }
    #[test]
    fn interruptions_reset_streak() {
        let mut h = TierHistory::default();
        for gap in [advice(None, 2), advice(Some(Tier::High), 2), advice(Some(Tier::Low), 2)] {
            h.decide(Tier::High, false, advice(Some(Tier::Med), 2));
            h.decide(Tier::High, false, gap);
            assert_eq!(h.decide(Tier::High, false, advice(Some(Tier::Med), 2)).selected, Tier::High);
            h.reset();
        }
    }
    #[test]
    fn cache_identity_and_subscription_only_effort() {
        use crate::ProviderId;
        let old = TierBindingTarget {
            provider_id: ProviderId::new("provider"),
            model_id: "a".into(),
            default_thinking: ThinkingLevel::High,
        };
        let mut new = old.clone();
        new.default_thinking = ThinkingLevel::Low;
        for channel in [ChannelKind::ClaudeSdk, ChannelKind::ClaudeInteractive, ChannelKind::ChatGpt] {
            assert!(!tier_switch_breaks_cache(Some(channel), &old, &new));
        }
        use ChannelKind::{AgyCli, AgyGateway, Anthropic, Chat, Responses};
        for channel in [AgyCli, AgyGateway, Anthropic, Chat, Responses] {
            assert!(tier_switch_breaks_cache(Some(channel), &old, &new));
        }
        assert!(tier_switch_breaks_cache(None, &old, &new));
        for channel in [ChannelKind::ClaudeSdk, ChannelKind::ChatGpt, AgyCli, Chat].map(Some) {
            let mut other = new.clone();
            other.model_id = "b".into();
            assert!(tier_switch_breaks_cache(channel, &old, &other));
            other = new.clone();
            other.provider_id = ProviderId::new("other");
            assert!(tier_switch_breaks_cache(channel, &old, &other));
            assert!(!tier_switch_breaks_cache(channel, &old, &old));
        }
    }
    #[test]
    fn effort_switch_cost_depends_on_model_and_level() {
        use crate::ProviderId;
        let at = |model: &str, level| TierBindingTarget {
            provider_id: ProviderId::new("p"),
            model_id: model.into(),
            default_thinking: level,
        };
        let breaks =
            |channel, model, from, to| tier_switch_breaks_cache(Some(channel), &at(model, from), &at(model, to));
        use ChannelKind::{ChatGpt, ClaudeSdk};
        use ThinkingLevel::*;
        for model in ["claude-opus-5-6", "claude-opus-5-5[1m]", "claude-fable-5-1", "claude-haiku-5-5-20260901", "opus"]
        {
            assert!(!breaks(ClaudeSdk, model, Medium, High), "{model}");
        }
        for model in [
            "claude-opus-4-6",
            "claude-opus-5",
            "claude-fable-5",
            "claude-haiku-4-5-20251001",
            "claude-3-5-sonnet-20241022",
        ] {
            assert!(breaks(ClaudeSdk, model, Medium, High), "{model}");
        }
        assert!(breaks(ClaudeSdk, "claude-haiku-5-5", Off, High));
        assert!(!breaks(ChatGpt, "gpt-6.3-astra", High, Low));
        assert!(breaks(ChatGpt, "gpt-6.3-astra", Max, Persistent) && breaks(ChatGpt, "gpt-6.3-astra", Persistent, Max));
    }
    #[test]
    fn free_tier_switch_downgrades_immediately() {
        let d = TierHistory::default().decide_with_cache(Tier::High, false, advice(Some(Tier::Low), 0), false);
        assert_eq!(d.selected, Tier::Low);
        assert!(d.adopted);
    }
    #[test]
    fn effort_explicit_cache_hysteresis_and_unavailable() {
        let mut a = advice(None, 2);
        a.mode = AutoTierMode::Effort;
        a.suggested_thinking = Some(ThinkingLevel::Low);
        let mut h = TierHistory::default();
        let d = h.decide_effort(Tier::Med, ThinkingLevel::High, Some(ThinkingLevel::Low), true, a.clone(), false);
        assert_eq!(d.selected_effort, Some(ThinkingLevel::High));
        assert!(!d.adopted);
        for kind in ["claude-bridge", "chatgpt", "agy", "deepseek"] {
            h.reset();
            let cost = !matches!(kind, "claude-bridge" | "chatgpt");
            let d = h.decide_effort(Tier::Med, ThinkingLevel::High, Some(ThinkingLevel::Low), false, a.clone(), cost);
            assert_eq!(d.selected, Tier::Med);
            assert_eq!(d.selected_effort, Some(if cost { ThinkingLevel::High } else { ThinkingLevel::Low }));
            let d = h.decide_effort(Tier::Med, ThinkingLevel::High, Some(ThinkingLevel::Low), false, a.clone(), cost);
            assert_eq!(d.selected_effort, Some(ThinkingLevel::Low));
        }
        a.suggested_thinking = None;
        let d = h.decide_effort(Tier::Med, ThinkingLevel::High, None, false, a, true);
        assert_eq!(d.selected_effort, Some(ThinkingLevel::Medium));
        assert!(!d.adopted);
    }
    #[test]
    fn explicit_session_state_not_inferred_from_missing_overrides() {
        let mut s = AutoSelection::manual(Tier::High, ThinkingLevel::High);
        assert!(!s.enabled(AutoTierMode::Tier));
        assert!(!s.enabled(AutoTierMode::Effort));
        s.effort_auto = true;
        assert!(s.enabled(AutoTierMode::Effort));
        assert_eq!(s.baseline_thinking, ThinkingLevel::High);
    }
    #[test]
    fn stored_selections_and_advice_keep_their_field_names() {
        let selection = serde_json::to_value(AutoSelection::manual(Tier::High, ThinkingLevel::Low)).unwrap();
        assert_eq!(selection["baseline_effort"], "low");
        let advice = serde_json::to_value(advice(None, 1)).unwrap();
        assert_eq!(advice["baseline_effort"], "medium");
        assert!(advice.as_object().unwrap().contains_key("suggested_effort"));
    }
    #[test]
    fn relative_tier_steps_down_from_xhigh() {
        assert_eq!(relative_tier(Tier::XHigh, "down"), Tier::High);
        assert_eq!(relative_tier(Tier::XHigh, "up"), Tier::XHigh);
    }
}
