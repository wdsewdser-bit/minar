//! Which model and thinking level answer: the baseline of the session, and overrides for one step or one turn.
//!
//! A temporary override always ends by going back to the baseline, also when the turn fails or is cancelled. One that
//! would cost a large main window its prompt cache does not switch in place: the other model answers one separate
//! request, and that answer goes into the main window (shadow consult).

use std::collections::BTreeMap;

use harness_types::{
    ModelPoolItem, ModelSelector, OverrideDuration, PersistentEvent, ProviderId, RejectionCode, RejectionError,
    RequestCapabilities, SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

use crate::cache_guard::CacheInvalidationGuard;

/// Above this window size a temporary override that would lose the cache becomes a shadow consult.
pub const SHADOW_CONSULT_WINDOW_THRESHOLD: u64 = 4_000;

/// Above this window size a permanent switch that loses the cache asks for a handoff first.
pub const PINNED_HANDOFF_WINDOW_THRESHOLD: u64 = 15_000;

/// A tier, model and thinking level that a request can be sent to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModelTarget {
    pub tier: Tier,
    pub provider_id: ProviderId,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub thinking: ThinkingLevel,
}

impl ResolvedModelTarget {
    /// The primary model of a tier, under the name the pool gives it.
    fn of_binding(info: &TierBindingInfo, pool: &[ModelPoolItem]) -> Self {
        let binding = &info.primary;
        Self {
            tier: info.tier,
            provider_id: binding.provider_id.clone(),
            model_id: binding.model_id.clone(),
            alias: pool.iter().find(|item| is_bound(binding, item)).map(|item| item.alias.clone()),
            thinking: binding.default_thinking,
        }
    }

    fn same_model(&self, other: &Self) -> bool {
        self.provider_id == other.provider_id && self.model_id == other.model_id
    }
}

/// How an override takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    /// The main window goes to the new target.
    InPlace,
    /// The new target answers one separate request, so that the main window keeps its cache.
    ShadowConsultAndInject,
}

/// The result of an override, applied or only previewed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverrideOutcome {
    pub previous: ResolvedModelTarget,
    pub active: ResolvedModelTarget,
    pub duration: OverrideDuration,
    pub routing_mode: RoutingMode,
    pub requires_skeletal_handoff: bool,
    pub replaced_existing_override: bool,
    pub event: PersistentEvent,
}

/// What the end of a step or turn did to a temporary override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TierRevertOutcome {
    pub reverted: bool,
    pub from: ResolvedModelTarget,
    pub to: ResolvedModelTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<PersistentEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TierRouterError {
    #[error("missing binding for baseline tier {0:?}")]
    MissingBaselineBinding(Tier),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierRouterConfig {
    pub session_id: SessionId,
    pub baseline_tier: Tier,
    pub tier_bindings: Vec<TierBindingInfo>,
    pub enabled_pool: Vec<ModelPoolItem>,
}

#[derive(Clone, Debug)]
pub struct TierRouter {
    session_id: SessionId,
    baseline: ResolvedModelTarget,
    // A catalog refresh must not turn an explicit selection into a tier binding,
    // even when both currently resolve to the very same model.
    explicit_model: bool,
    explicit_thinking: bool,
    active: ResolvedModelTarget,
    active_override_duration: Option<OverrideDuration>,
    /// The running override only changed the thinking level and keeps the cache. So does going back, and that gets
    /// checked as well.
    active_override_lossless_in_place: bool,
    tier_bindings: BTreeMap<Tier, TierBindingInfo>,
    enabled_pool: Vec<ModelPoolItem>,
    cache_guard: CacheInvalidationGuard,
}

impl TierRouter {
    pub fn new(config: TierRouterConfig) -> Result<Self, TierRouterError> {
        Self::new_with_guard(config, CacheInvalidationGuard::new())
    }

    /// A router whose guard already knows the downgrades of earlier sessions.
    pub fn new_with_guard(
        config: TierRouterConfig,
        cache_guard: CacheInvalidationGuard,
    ) -> Result<Self, TierRouterError> {
        let tier_bindings = by_tier(config.tier_bindings);
        let binding = tier_bindings
            .get(&config.baseline_tier)
            .ok_or(TierRouterError::MissingBaselineBinding(config.baseline_tier))?;
        let baseline = ResolvedModelTarget::of_binding(binding, &config.enabled_pool);
        Ok(Self {
            session_id: config.session_id,
            active: baseline.clone(),
            baseline,
            explicit_model: false,
            explicit_thinking: false,
            active_override_duration: None,
            active_override_lossless_in_place: false,
            tier_bindings,
            enabled_pool: config.enabled_pool,
            cache_guard,
        })
    }

    pub(crate) fn restore_hot_route(
        &mut self,
        baseline: ResolvedModelTarget,
        active: ResolvedModelTarget,
        duration: Option<OverrideDuration>,
        explicit_model: bool,
        explicit_thinking: bool,
    ) {
        self.baseline = baseline;
        self.active = active;
        self.active_override_duration = duration;
        self.active_override_lossless_in_place = false;
        self.explicit_model = explicit_model;
        self.explicit_thinking = explicit_thinking;
    }

    /// Where the session returns to when no override runs.
    pub fn baseline(&self) -> &ResolvedModelTarget {
        &self.baseline
    }

    /// Where the next request goes, overrides included.
    pub fn active(&self) -> &ResolvedModelTarget {
        &self.active
    }

    pub fn active_override_duration(&self) -> Option<OverrideDuration> {
        self.active_override_duration
    }

    pub fn enabled_aliases(&self) -> Vec<String> {
        self.enabled_pool.iter().map(|m| m.alias.clone()).collect()
    }

    pub fn cache_guard(&self) -> &CacheInvalidationGuard {
        &self.cache_guard
    }

    pub fn cache_guard_mut(&mut self) -> &mut CacheInvalidationGuard {
        &mut self.cache_guard
    }

    pub(crate) fn has_explicit_model(&self) -> bool {
        self.explicit_model
    }

    pub(crate) fn has_explicit_thinking(&self) -> bool {
        self.explicit_thinking
    }

    /// New tier bindings and models. A running override stays until its turn ends and then goes back to the new
    /// baseline.
    pub fn refresh_bindings(
        &mut self,
        tier_bindings: Vec<TierBindingInfo>,
        enabled_pool: Vec<ModelPoolItem>,
    ) -> Result<(), TierRouterError> {
        let tier_bindings = by_tier(tier_bindings);
        let binding = tier_bindings
            .get(&self.baseline.tier)
            .ok_or(TierRouterError::MissingBaselineBinding(self.baseline.tier))?;
        if !self.explicit_model {
            let thinking = self.baseline.thinking;
            self.baseline = ResolvedModelTarget::of_binding(binding, &enabled_pool);
            if self.explicit_thinking {
                self.baseline.thinking = thinking;
            }
        }
        self.tier_bindings = tier_bindings;
        self.enabled_pool = enabled_pool;
        self.follow_baseline();
        Ok(())
    }

    /// The user chose another baseline. A running override stays, like in [`Self::refresh_bindings`].
    pub fn update_baseline(&mut self, selector: ModelSelector) -> Result<OverrideOutcome, RejectionError> {
        let baseline = self.resolve_selector(&selector, &self.baseline)?;
        self.remember_selection(&selector);
        let previous = std::mem::replace(&mut self.baseline, baseline);
        self.follow_baseline();
        Ok(OverrideOutcome {
            event: self.effort_changed(&previous, &self.baseline, OverrideDuration::Pinned, "session_baseline_updated"),
            previous,
            active: self.active.clone(),
            duration: OverrideDuration::Pinned,
            routing_mode: RoutingMode::InPlace,
            requires_skeletal_handoff: false,
            replaced_existing_override: false,
        })
    }

    fn remember_selection(&mut self, selector: &ModelSelector) {
        if selector.tier.is_some() || selector.explicit_model.is_some() {
            self.explicit_model = selector.explicit_model.is_some();
            self.explicit_thinking = selector.thinking.is_some();
        } else if selector.thinking.is_some() {
            self.explicit_thinking = true;
        }
    }

    /// Without a running override the active target is the baseline, and a check armed for the old one is void.
    fn follow_baseline(&mut self) {
        if self.active_override_duration.is_none() {
            self.active = self.baseline.clone();
            self.cache_guard.clear_pending();
        }
    }

    /// What [`Self::apply_override`] would do.
    pub fn preview_override(
        &self,
        selector: &ModelSelector,
        capabilities: &RequestCapabilities,
        estimated_window_tokens: u64,
    ) -> Result<OverrideOutcome, RejectionError> {
        let target = self.resolve_selector(selector, &self.active)?;
        let lossless = self.keeps_cache_on_thinking_switch(&target, capabilities);
        Ok(self.plan_switch(target, selector.duration, "effort_override", lossless, estimated_window_tokens).0)
    }

    /// Fails when the pool does not have the requested model.
    pub fn apply_override(
        &mut self,
        selector: ModelSelector,
        capabilities: &RequestCapabilities,
        estimated_window_tokens: u64,
    ) -> Result<OverrideOutcome, RejectionError> {
        let target = self.resolve_selector(&selector, &self.active)?;
        let lossless = self.keeps_cache_on_thinking_switch(&target, capabilities);
        Ok(self.switch(target, &selector, lossless, estimated_window_tokens))
    }

    /// The caller knows whether the switch breaks the cache; the probed capabilities can be out of date.
    pub fn apply_auto_selection(
        &mut self,
        selector: ModelSelector,
        estimated_window_tokens: u64,
        breaks_cache: bool,
    ) -> Result<OverrideOutcome, RejectionError> {
        let target = self.resolve_selector(&selector, &self.active)?;
        if target.thinking == ThinkingLevel::Persistent && self.active.thinking != ThinkingLevel::Persistent {
            return Err(RejectionError::new(
                RejectionCode::UnavailableModelOverride,
                "Persistent requires an explicit tier or model choice",
            ));
        }
        Ok(self.switch(target, &selector, !breaks_cache, estimated_window_tokens))
    }

    fn switch(
        &mut self,
        target: ResolvedModelTarget,
        selector: &ModelSelector,
        lossless: bool,
        window_tokens: u64,
    ) -> OverrideOutcome {
        let duration = selector.duration;
        let pinned = duration == OverrideDuration::Pinned;
        let (outcome, keeps_cache) = self.plan_switch(target, duration, "effort_override", lossless, window_tokens);
        // Only a switch that promises to keep the cache can break that promise; any other one voids an open check.
        if keeps_cache {
            let active = &outcome.active;
            self.cache_guard.arm_in_place_thinking_switch(&active.provider_id, &active.model_id, true, !pinned);
        } else {
            self.cache_guard.clear_pending();
        }
        self.active = outcome.active.clone();
        if pinned {
            self.remember_selection(selector);
            self.baseline = outcome.active.clone();
            self.active_override_duration = None;
            self.active_override_lossless_in_place = false;
        } else {
            self.active_override_duration = Some(duration);
            self.active_override_lossless_in_place = keeps_cache;
        }
        outcome
    }

    /// Two failures in a row on the low tier: the rest of the turn runs on the middle one. The baseline stays.
    pub fn escalate_from_slump(
        &mut self,
        capabilities: &RequestCapabilities,
        estimated_window_tokens: u64,
    ) -> Option<OverrideOutcome> {
        if self.active.tier != Tier::Low {
            return None;
        }
        let target = match self.tier_bindings.get(&Tier::Med) {
            Some(binding) => ResolvedModelTarget::of_binding(binding, &self.enabled_pool),
            None => ResolvedModelTarget { tier: Tier::Med, ..self.active.clone() },
        };
        if target.thinking == ThinkingLevel::Persistent && self.active.thinking != ThinkingLevel::Persistent {
            return None;
        }
        let lossless = self.keeps_cache_on_thinking_switch(&target, capabilities);
        let (outcome, _) = self.plan_switch(
            target,
            OverrideDuration::Turn,
            RejectionCode::SlumpGuardEscalated.code_name(),
            lossless,
            estimated_window_tokens,
        );
        self.cache_guard.clear_pending();
        self.active = outcome.active.clone();
        self.active_override_duration = Some(OverrideDuration::Turn);
        self.active_override_lossless_in_place = false;
        Some(outcome)
    }

    fn keeps_cache_on_thinking_switch(&self, target: &ResolvedModelTarget, capabilities: &RequestCapabilities) -> bool {
        let declared = capabilities.lossless_thinking_switch;
        self.cache_guard.effective_lossless_thinking_switch(&target.provider_id, &target.model_id, declared)
    }

    /// The outcome of a switch, and whether it changes only the thinking level without losing the cache.
    /// `lossless` says that a thinking change keeps the cache of the target.
    fn plan_switch(
        &self,
        target: ResolvedModelTarget,
        duration: OverrideDuration,
        reason: &str,
        lossless: bool,
        window_tokens: u64,
    ) -> (OverrideOutcome, bool) {
        let pinned = duration == OverrideDuration::Pinned;
        let same_model = target.same_model(&self.active);
        let thinking_changed = target.thinking != self.active.thinking;
        let loses_cache = !same_model || (thinking_changed && !lossless);
        let consult = !pinned && loses_cache && window_tokens > SHADOW_CONSULT_WINDOW_THRESHOLD;
        let outcome = OverrideOutcome {
            event: self.effort_changed(&self.active, &target, duration, reason),
            previous: self.active.clone(),
            active: target,
            duration,
            routing_mode: if consult { RoutingMode::ShadowConsultAndInject } else { RoutingMode::InPlace },
            requires_skeletal_handoff: pinned && loses_cache && window_tokens > PINNED_HANDOFF_WINDOW_THRESHOLD,
            replaced_existing_override: self.active_override_duration.is_some(),
        };
        (outcome, same_model && thinking_changed && lossless)
    }

    fn effort_changed(
        &self,
        from: &ResolvedModelTarget,
        to: &ResolvedModelTarget,
        duration: OverrideDuration,
        reason: &str,
    ) -> PersistentEvent {
        PersistentEvent::EffortChanged {
            session_id: self.session_id.clone(),
            previous_tier: from.tier,
            active_tier: to.tier,
            active_model: to.alias.clone().unwrap_or_else(|| to.model_id.clone()),
            active_thinking: to.thinking,
            duration,
            reason: reason.to_owned(),
            auto_reverted: false,
        }
    }

    /// Call this after every step: an override for one step ends here.
    pub fn on_step_finished(&mut self) -> TierRevertOutcome {
        if self.active_override_duration == Some(OverrideDuration::Once) {
            self.revert_to_baseline("once_override_consumed")
        } else {
            self.stay()
        }
    }

    /// Call this at the end of every turn, however it ended. A cache check of a pinned switch stays open.
    pub fn on_turn_finished(&mut self) -> TierRevertOutcome {
        if matches!(self.active_override_duration, Some(OverrideDuration::Turn | OverrideDuration::Once)) {
            return self.revert_to_baseline("turn_idle_revert");
        }
        self.cache_guard.clear_temporary_pending();
        self.active_override_lossless_in_place = false;
        self.stay()
    }

    fn stay(&self) -> TierRevertOutcome {
        TierRevertOutcome { reverted: false, from: self.active.clone(), to: self.active.clone(), event: None }
    }

    fn revert_to_baseline(&mut self, reason: &str) -> TierRevertOutcome {
        // A check that is still open means that no request ran on the changed thinking level.
        let never_used = self.cache_guard.pending_check().is_some_and(|check| check.is_temporary);
        self.cache_guard.clear_temporary_pending();
        let duration = self.active_override_duration.take().unwrap_or(OverrideDuration::Turn);
        let was_lossless_in_place = std::mem::take(&mut self.active_override_lossless_in_place);
        let to = self.baseline.clone();
        let from = std::mem::replace(&mut self.active, to.clone());
        // Low for one turn on a middle baseline, then escalated: there is nothing to announce.
        if from == to {
            return TierRevertOutcome { reverted: false, from, to, event: None };
        }

        // Going back is a thinking switch in place too, so its first cache read is checked like that of the way there.
        if was_lossless_in_place && !never_used && from.same_model(&to) && from.thinking != to.thinking {
            self.cache_guard.arm_in_place_thinking_switch(&to.provider_id, &to.model_id, true, false);
        }

        let mut event = self.effort_changed(&from, &to, duration, reason);
        if let PersistentEvent::EffortChanged { auto_reverted, .. } = &mut event {
            *auto_reverted = true;
        }
        TierRevertOutcome { reverted: true, from, to, event: Some(event) }
    }

    /// `base` is what a selector that names only a thinking level starts from.
    fn resolve_selector(
        &self,
        selector: &ModelSelector,
        base: &ResolvedModelTarget,
    ) -> Result<ResolvedModelTarget, RejectionError> {
        if let Some(requested_model) = selector.explicit_model.as_deref() {
            let (item, suffix_thinking) =
                Self::find_enabled_model(&self.enabled_pool, requested_model).ok_or_else(|| {
                    RejectionError::new(
                        RejectionCode::UnavailableModelOverride,
                        format!(
                            "The requested model '{requested_model}' is not among the enabled and authenticated models"
                        ),
                    )
                    .with_detail(json!({
                        "requested_model": requested_model,
                        "available_aliases": self.enabled_aliases(),
                    }))
                })?;
            return Ok(ResolvedModelTarget {
                tier: selector.tier.or_else(|| self.tier_of(item)).unwrap_or(self.active.tier),
                provider_id: item.provider_id.clone(),
                model_id: item.model_id.clone(),
                alias: Some(item.alias.clone()),
                thinking: selector.thinking.or(suffix_thinking).unwrap_or(item.default_thinking),
            });
        }

        let mut target = match selector.tier {
            Some(tier) => {
                let binding = self.tier_bindings.get(&tier).ok_or_else(|| {
                    RejectionError::new(
                        RejectionCode::UnavailableModelOverride,
                        format!("The tier {tier:?} has no available model"),
                    )
                    .with_detail(json!({
                        "requested_tier": tier,
                        "available_aliases": self.enabled_aliases(),
                    }))
                })?;
                ResolvedModelTarget::of_binding(binding, &self.enabled_pool)
            }
            None => base.clone(),
        };
        if let Some(thinking) = selector.thinking {
            target.thinking = thinking;
        }
        Ok(target)
    }

    /// Finds a model by alias, id or provider/id. A name with a thinking level at its end ("opus-high") finds the
    /// model without it, unless a model has exactly that name.
    fn find_enabled_model<'a>(
        pool: &'a [ModelPoolItem],
        requested: &str,
    ) -> Option<(&'a ModelPoolItem, Option<ThinkingLevel>)> {
        let find = |name: &str| {
            pool.iter().find(|item| {
                item.alias == name
                    || item.model_id == name
                    || format!("{}/{}", item.provider_id.0, item.model_id) == name
            })
        };
        if let Some(item) = find(requested) {
            return Some((item, None));
        }
        let (base, suffix) = requested.rsplit_once('-')?;
        if base.is_empty() {
            return None;
        }
        let thinking = match suffix {
            "off" => ThinkingLevel::Off,
            "low" => ThinkingLevel::Low,
            "medium" => ThinkingLevel::Medium,
            "high" => ThinkingLevel::High,
            "xhigh" => ThinkingLevel::XHigh,
            "max" => ThinkingLevel::Max,
            _ => return None,
        };
        find(base).map(|item| (item, Some(thinking)))
    }

    /// Consult discovery on an explicit miss. Do not rebind tiers or reset any
    /// active/temporary selection or cache state when the catalog changes.
    pub(crate) fn include_discovered_model(
        &mut self,
        requested: &str,
        discover: impl FnOnce() -> Option<Vec<ModelPoolItem>>,
    ) {
        if Self::find_enabled_model(&self.enabled_pool, requested).is_some() {
            return;
        }
        if let Some(pool) = discover() {
            if let Some((item, _)) = Self::find_enabled_model(&pool, requested) {
                self.enabled_pool.push(item.clone());
            }
        }
    }

    fn tier_of(&self, item: &ModelPoolItem) -> Option<Tier> {
        self.tier_bindings
            .values()
            .find(|info| is_bound(&info.primary, item) || info.fallback.as_ref().is_some_and(|fb| is_bound(fb, item)))
            .map(|info| info.tier)
    }
}

fn is_bound(binding: &TierBindingTarget, item: &ModelPoolItem) -> bool {
    binding.provider_id == item.provider_id && binding.model_id == item.model_id
}

fn by_tier(bindings: Vec<TierBindingInfo>) -> BTreeMap<Tier, TierBindingInfo> {
    bindings.into_iter().map(|info| (info.tier, info)).collect()
}
