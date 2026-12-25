//! Moves the session to a new context window.

use std::borrow::Cow;
use std::collections::BTreeSet;

use harness_context::skeletal_tower::build_skeletal_tower_with_live_pins;
use harness_context::{
    compress_messages_to_chapter_card, effective_context_limit, evaluate_handoff_at_limit, fold_expired_images,
    ChapterCard, HandoffDecision, HandoffReason, SkeletalTower,
};
use harness_types::message::Block;
use harness_types::{EpochId, HarnessFeatures, Message, MessageId, RequestCapabilities};

use super::retention::{retain_for_api, retain_for_delegation, stays_in_skeletal_history, without_old_notices};
use super::state::SkeletalHandoffResult;
use super::TowerEngine;

impl TowerEngine {
    /// Whether the session should move to a new window, by its share of the effective limit and the cache lifetime.
    pub fn evaluate_handoff(
        &self,
        current_usage_tokens: u64,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        last_cache_write_elapsed_secs: Option<u64>,
    ) -> HandoffDecision {
        let limits = self.effective_limits_for_features(features);
        let limit = self.resolved_window.unwrap_or_else(|| {
            effective_context_limit(&limits, self.config.model_window, self.config.max_output_reserve)
        });
        let mut decision = evaluate_handoff_at_limit(
            &limits,
            capabilities,
            features,
            limit,
            current_usage_tokens,
            last_cache_write_elapsed_secs.unwrap_or(0),
        );
        // The byte cap is independent of the tokens: hand off at 80% of it, on a safe boundary.
        if features.enable_skeletal_handoff && self.local_data_bytes >= 20 * 1024 * 1024 {
            decision.action = harness_context::HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold };
        }
        decision
    }

    /// Removes only the soft force threshold, not the independent triggers cache expiry and byte cap.
    pub fn soften_for_model_managed(
        &self,
        decision: HandoffDecision,
        features: &HarnessFeatures,
        caps: &RequestCapabilities,
        idle_secs: Option<u64>,
    ) -> HandoffDecision {
        if matches!(
            decision.action,
            harness_context::HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold }
        ) && decision.current_usage_tokens < decision.effective_limit
            && self.local_data_bytes < 20 * 1024 * 1024
        {
            // The shared evaluator checks the token threshold before cache expiration. Re-evaluate
            // without the soft threshold so an expired cache at (say) 95% still triggers a switch.
            let mut limits = self.effective_limits_for_features(features);
            limits.thresholds.force = 1.0;
            return evaluate_handoff_at_limit(
                &limits,
                caps,
                features,
                decision.effective_limit,
                decision.current_usage_tokens,
                idle_secs.unwrap_or(0),
            );
        }
        decision
    }

    /// Moves to a new window: evicted messages become a chapter card, pins become records of their own, and the new
    /// tower is sealed as layer 3 of the next epoch.
    pub fn execute_handoff(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
    ) -> SkeletalHandoffResult {
        self.execute_handoff_inner(features, window_messages, reason, false)
    }

    /// The tower for a bridge handoff message, which has its own ledger section. A preview only: the
    /// sealed tower still carries the ledger for a later switch to another channel.
    pub fn preview_bridge_handoff(
        &self,
        features: &HarnessFeatures,
        window_messages: &[Message],
    ) -> SkeletalHandoffResult {
        let mut preview = self.clone();
        preview.ledger_in_handoff = true;
        preview.execute_handoff(features, window_messages, HandoffReason::UrgeThreshold)
    }

    /// On this route retained TaskBriefs are actually sent as live API messages.
    /// Claude SDK handoffs use the tower instead, so leave their pin bodies in it.
    pub(crate) fn execute_api_delegation_handoff(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
    ) -> SkeletalHandoffResult {
        self.execute_handoff_inner(features, window_messages, reason, true)
    }

    fn execute_handoff_inner(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
        live_briefs: bool,
    ) -> SkeletalHandoffResult {
        let previous_epoch_no = self.state.epoch_no;
        let previous_epoch_id = self.state.epoch_id.clone();

        if !features.enable_skeletal_handoff {
            return SkeletalHandoffResult {
                previous_epoch_no,
                previous_epoch_id: previous_epoch_id.clone(),
                new_epoch_no: previous_epoch_no,
                new_epoch_id: previous_epoch_id,
                reason,
                tower: SkeletalTower::disabled(),
                new_chapter_card: None,
                tokens_freed: 0,
                retained_messages: window_messages.to_vec(),
            };
        }

        let history = self.merged_history(window_messages);
        let before_tokens: u64 =
            history.iter().map(|m| (serde_json::to_string(m).unwrap_or_default().len() as u64).div_ceil(4)).sum();
        // A pin becomes a record of its own, so that it survives any number of handoffs.
        for msg in history.iter().filter(|m| m.is_pinned) {
            self.promote_pinned_message(msg);
        }

        // Expired images are folded exactly here, where the window changes anyway. Their age counts in turns of the
        // whole old window, so fold before choosing the messages to keep.
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        let retained_messages = if self.delegation_tools_schema.is_some() {
            retain_for_delegation(&fold_expired_images(&history, image_ttl_turns))
        } else if live_briefs {
            retain_for_api(&fold_expired_images(window_messages, image_ttl_turns))
        } else {
            Vec::new()
        };
        let live_pins = retained_messages
            .iter()
            .filter(|msg| {
                live_briefs
                    && msg.is_pinned
                    && msg.is_real_user_input()
                    && msg.extracted_notes.is_empty()
                    && msg.blocks.iter().all(|block| matches!(block, Block::Text { .. }))
            })
            .map(|msg| msg.id.clone())
            .collect();

        let (tower, new_chapter_card) = self.compact_into_tower(features, &history, image_ttl_turns, &live_pins);
        self.enter_next_epoch(&tower);
        SkeletalHandoffResult {
            previous_epoch_no,
            previous_epoch_id,
            new_epoch_no: self.state.epoch_no,
            new_epoch_id: self.state.epoch_id.clone(),
            reason,
            tokens_freed: before_tokens.saturating_sub(tower.total_tokens),
            tower,
            new_chapter_card,
            retained_messages,
        }
    }

    /// The recent messages the last handoff kept and the current window, in order and without doubles. Without the
    /// first part an early conversation would be lost at the second handoff.
    fn merged_history(&self, window_messages: &[Message]) -> Vec<Message> {
        let mut seen = BTreeSet::new();
        let mut history: Vec<Message> = self
            .state
            .recent_skeletal_history
            .iter()
            .chain(window_messages)
            .filter(|msg| seen.insert(msg.id.0.as_str()))
            .cloned()
            .collect();
        history.sort_by_key(|m| m.seq);
        history
    }

    /// Builds the tower of the next window. What does not fit its recent history goes into one chapter card per
    /// handoff; the card needs room too, so this can take a few passes.
    fn compact_into_tower(
        &mut self,
        features: &HarnessFeatures,
        history: &[Message],
        image_ttl_turns: u64,
        live_pins: &BTreeSet<MessageId>,
    ) -> (SkeletalTower, Option<ChapterCard>) {
        const MAX_COMPACTION_PASSES: usize = 5;
        let budget = self.tower_budget();
        let card_id = format!("chap-ep{}-{}", self.state.epoch_no, self.state.chapter_cards.len() + 1);
        let build = |engine: &Self, recent: &[Message]| {
            let input = engine.build_tower_input(budget, recent, image_ttl_turns);
            build_skeletal_tower_with_live_pins(&input, features, live_pins)
        };

        let mut evicted_seqs = BTreeSet::new();
        let mut new_card = None;
        let mut card_slot = None;
        let mut recent = Cow::Borrowed(history);
        let mut tower = build(self, &recent);
        for _ in 0..MAX_COMPACTION_PASSES {
            let before_len = evicted_seqs.len();
            evicted_seqs.extend(tower.chapter_compression_candidate_seqs.iter().copied());
            if evicted_seqs.len() == before_len {
                break;
            }
            recent = history.iter().filter(|m| m.is_pinned || !evicted_seqs.contains(&m.seq)).cloned().collect();
            let evicted: Vec<u64> = evicted_seqs.iter().copied().collect();
            if let Some(card) = compress_messages_to_chapter_card(card_id.clone(), history, &evicted) {
                let cards = &mut self.state.chapter_cards;
                if let Some(slot) = card_slot {
                    let slot: usize = slot;
                    cards[slot] = card.clone();
                    new_card = Some(card);
                } else if let Some(same) =
                    cards.iter().position(|c| c.start_seq == card.start_seq && c.end_seq == card.end_seq)
                {
                    card_slot = Some(same);
                } else {
                    card_slot = Some(cards.len());
                    cards.push(card.clone());
                    new_card = Some(card);
                }
            }
            tower = build(self, &recent);
        }
        let mut kept = without_old_notices(&recent);
        kept.retain(stays_in_skeletal_history);
        self.state.recent_skeletal_history = kept;
        (tower, new_card)
    }

    fn enter_next_epoch(&mut self, tower: &SkeletalTower) {
        self.state.epoch_no += 1;
        self.state.epoch_id = EpochId(format!("epoch-{}", self.state.epoch_no));
        self.state.handoff_advice_level = 0;
        self.state.handoff_advice_prompt = None;
        self.state.sealed_layer3_text = (!tower.rendered_text.is_empty()).then(|| tower.rendered_text.clone());
        self.invalidate_epoch_prefix();
    }
}
