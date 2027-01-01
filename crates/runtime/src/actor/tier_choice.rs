//! Chooses the model of a new turn. The user's choice wins. Without one, a slump of the last turn borrows a stronger
//! model, and otherwise the automatic selection decides.

use harness_types::auto_tier::{
    accepted_direction, relative_effort, relative_tier, AutoTierMode, TierAdvice, TierDecision, TierHistory,
};
use harness_types::features::AntiSlumpMode;

use super::*;

/// What the turn keeps of the choice of its model.
#[derive(Default)]
pub(super) struct TierChoice {
    pub(super) decision: Option<TierDecision>,
    pub(super) events: Vec<PersistentEvent>,
    pub(super) overrides: Vec<OverrideOutcome>,
    pub(super) slump_borrowed: bool,
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Fails if the model that the user asked for cannot be used.
    pub(super) fn choose_tier(&mut self, request: &TurnRequest) -> Result<TierChoice, RejectionError> {
        let mut selector = request.override_selector.clone();
        if selector.is_none() && self.tier_router.active_override_duration().is_none() {
            selector = self.pending_once_override.take();
        }
        let explicit = selector.is_some();
        let protected = self.pending_slump || self.auto_slump_protection > 0;
        self.set_auto_slump_protection(self.auto_slump_protection.saturating_sub(1));

        let mut choice = TierChoice::default();
        // Decide after earlier queued turns finish, never on a stale server snapshot.
        let advice = request
            .tier_advice
            .clone()
            .filter(|a| a.shadow || self.backend.auto_selection_still_enabled(&self.session_id, a.mode));
        if let Some(advice) = advice {
            let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
            let mut decision = self.judge_advice(advice, explicit, protected, &caps);
            selector = self.adopt_decision(&mut decision, &caps).or(selector);
            choice.decision = Some(decision);
        } else {
            self.tier_history.reset();
        }
        if self.pending_slump {
            self.set_pending_slump(false);
            if !explicit && self.borrow_after_slump(&mut choice) {
                selector = None;
            }
        }
        if let Some(selector) = selector {
            if explicit {
                self.include_discovered_model(&selector);
            }
            let outcome = self.apply_choice(selector, choice.decision.as_ref())?;
            self.next_step_routing_mode = outcome.routing_mode;
            if outcome.previous != outcome.active {
                choice.events.push(outcome.event.clone());
            }
            choice.overrides.push(outcome);
        }
        Ok(choice)
    }

    /// Weighs the advice against the last ones and against the cost of a switch.
    fn judge_advice(
        &mut self,
        mut advice: TierAdvice,
        explicit: bool,
        protected: bool,
        caps: &RequestCapabilities,
    ) -> TierDecision {
        self.settle_direction(&mut advice, protected);
        let active = self.tier_router.active();
        let effort = advice
            .suggested_thinking
            .and_then(|effort| self.backend.map_auto_effort(&active.provider_id, &active.model_id, effort));
        let tier = advice.suggested.unwrap_or(advice.baseline_tier);
        let selector = pinned_choice(advice.mode, tier, Some(effort.unwrap_or(advice.baseline_thinking)));
        let preview = self.tier_router.preview_override(&selector, caps, self.estimated_window_tokens).ok();
        let breaks_cache = preview.as_ref().is_none_or(|p| {
            self.tier_router.cache_guard().is_downgraded(&active.provider_id, &active.model_id)
                || self.switch_breaks_cache(active, &p.active)
        });

        let shadow = advice.shadow;
        let explicit = explicit && !shadow;
        let mut shadow_history = TierHistory::default();
        let history = if shadow { &mut shadow_history } else { &mut self.tier_history };
        let mut decision = match advice.mode {
            AutoTierMode::Tier => history.decide_with_cache(active.tier, explicit, advice, breaks_cache),
            AutoTierMode::Effort => {
                history.decide_effort(active.tier, active.thinking, effort, explicit, advice, breaks_cache)
            }
        };
        if shadow {
            decision.adopted = false;
            decision.reason = "shadow_only".into();
        }
        decision
    }

    /// Turns "up" or "down" into a target, as far as the confidence and the protection after a slump allow it.
    fn settle_direction(&self, advice: &mut TierAdvice, protected: bool) {
        let active = self.tier_router.active();
        let Some(raw) = advice.direction.clone() else {
            if protected {
                advice.baseline_tier = advice.baseline_tier.max(active.tier);
                advice.baseline_thinking = advice.baseline_thinking.max(active.thinking);
            }
            return;
        };
        let (up, down, _) = self.backend.auto_thresholds();
        let direction = accepted_direction(&raw, advice.confidence, up, down, protected);
        match advice.mode {
            AutoTierMode::Tier => advice.suggested = Some(relative_tier(active.tier, direction)),
            AutoTierMode::Effort => advice.suggested_thinking = Some(relative_effort(active.thinking, direction)),
        }
        if raw != direction {
            let reason = if protected && raw == "down" {
                "No automatic step down while the anti-slump protection lasts"
            } else {
                "Not sure enough: the tier stays"
            };
            advice.reason = reason.into();
        }
    }

    /// The choice that carries out the decision, if it changes anything and the target can be used.
    fn adopt_decision(&mut self, decision: &mut TierDecision, caps: &RequestCapabilities) -> Option<ModelSelector> {
        let wanted = !decision.advice.shadow && (decision.adopted || decision.reason == "api_unavailable_baseline");
        let changed = decision.selected != decision.previous
            || decision.selected_effort.is_some_and(|effort| effort != self.tier_router.active().thinking);
        if !wanted || !changed {
            return None;
        }
        let selector = pinned_choice(decision.advice.mode, decision.selected, decision.selected_effort);
        let refusal = match self.tier_router.preview_override(&selector, caps, self.estimated_window_tokens) {
            Ok(preview)
                if preview.active.thinking == ThinkingLevel::Persistent
                    && self.tier_router.active().thinking != ThinkingLevel::Persistent =>
            {
                "persistent_requires_explicit_selection"
            }
            Ok(preview) if decision.switch_breaks_cache && preview.requires_skeletal_handoff => {
                "large_cache_rebuild_requires_explicit_selection"
            }
            Ok(_) => {
                decision.cache_rebuild = decision.switch_breaks_cache;
                return Some(selector);
            }
            Err(_) => "unavailable_target",
        };
        decision.adopted = false;
        decision.selected = decision.previous;
        decision.selected_effort = decision.previous_effort;
        decision.reason = refusal.into();
        self.tier_history.reset();
        None
    }

    /// Borrows the stronger model for this turn. Returns whether it did.
    fn borrow_after_slump(&mut self, choice: &mut TierChoice) -> bool {
        let allowed = self.features.enable_anti_slump
            && self.features.anti_slump_mode == AntiSlumpMode::Borrow
            && !self.tier_router.has_explicit_model()
            && self.tier_router.active_override_duration().is_none();
        if !allowed {
            return false;
        }
        let caps = self.switch_capabilities(&ModelSelector {
            tier: Some(Tier::Med),
            explicit_model: None,
            thinking: None,
            duration: OverrideDuration::Turn,
        });
        let Some(outcome) = self.tier_router.escalate_from_slump(&caps, self.estimated_window_tokens) else {
            return false;
        };
        // Preserve ShadowConsultAndInject on large windows instead of forcing InPlace.
        self.next_step_routing_mode = outcome.routing_mode;
        choice.events.push(outcome.event.clone());
        choice.overrides.push(outcome);
        choice.slump_borrowed = true;
        self.set_auto_slump_protection(self.backend.auto_thresholds().2);
        if let Some(decision) = &mut choice.decision {
            decision.adopted = false;
            decision.cache_rebuild = false;
            decision.reason = "anti_slump_priority".into();
        }
        true
    }

    fn apply_choice(
        &mut self,
        selector: ModelSelector,
        decision: Option<&TierDecision>,
    ) -> Result<OverrideOutcome, RejectionError> {
        let window_tokens = self.estimated_window_tokens;
        match decision.filter(|d| !d.advice.shadow && d.reason != "explicit_selection") {
            Some(decision) => {
                self.tier_router.apply_auto_selection(selector, window_tokens, decision.switch_breaks_cache)
            }
            None => {
                let caps = self.switch_capabilities(&selector);
                self.tier_router.apply_override(selector, &caps, window_tokens)
            }
        }
    }
}

/// The automatic selection changes one of the two and leaves the other as it is.
fn pinned_choice(mode: AutoTierMode, tier: Tier, effort: Option<ThinkingLevel>) -> ModelSelector {
    let (tier, thinking) = match mode {
        AutoTierMode::Tier => (Some(tier), None),
        AutoTierMode::Effort => (None, effort),
    };
    ModelSelector { tier, explicit_model: None, thinking, duration: OverrideDuration::Pinned }
}
