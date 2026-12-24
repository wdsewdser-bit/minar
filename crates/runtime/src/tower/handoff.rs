//! Moves the session to a new context window.

use std::collections::BTreeSet;

use harness_context::skeletal_tower::build_skeletal_tower_with_live_pins;
use harness_context::{
    compress_messages_to_chapter_card, effective_context_limit, evaluate_handoff_at_limit, fold_expired_images,
    HandoffDecision, HandoffReason, SkeletalTower,
};
use harness_types::message::Block;
use harness_types::{EpochId, HarnessFeatures, Message, RequestCapabilities, Role};

use super::retention::{
    finalize_handoff_retained, is_active_turn_trigger, mark_resumed_turn_trigger, stays_in_skeletal_history,
};
use super::state::SkeletalHandoffResult;
use super::TowerEngine;

impl TowerEngine {
    /// 评估当前用量是否达到 50% / 75% / 90% 或缓存过期换窗条件。
    /// Evaluate ratio-based skeletal handoff decision against effective limit & cache TTL.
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
        // 字节限制独立于 token 比例；到达 80% 时在安全边界交接 / Byte cap is independent: hand off at 80% on a safe boundary.
        if features.enable_skeletal_handoff && self.local_data_bytes >= 20 * 1024 * 1024 {
            decision.action = harness_context::HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold };
        }
        decision
    }

    /// 软化近上限的催促线，保留缓存过期、硬线和字节上限的换窗条件。
    /// Remove only the soft force threshold, not independent cache-expiry or byte-cap triggers.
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

    /// 执行 15k 抽骨换窗：压缩被逐出的历史为章节卡、将 Pin 消息固化进永驻区、推进纪元并锁定新 Layer 3。
    /// Execute 15k skeletal handoff: compress evicted messages into ChapterCard, promote Pins, advance epoch.
    pub fn execute_handoff(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
        reason: HandoffReason,
    ) -> SkeletalHandoffResult {
        self.execute_handoff_inner(features, window_messages, reason, false)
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

        // 合并旧底座结构化近期抽骨历史与当前窗口增量，按 seq 升序去重，避免多次换窗丢失早期保留对话。
        // Merge persisted structured recent skeletal history with incremental window messages.
        let mut combined_messages: Vec<Message> = Vec::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        for msg in self.state.recent_skeletal_history.iter().chain(window_messages.iter()) {
            if seen_ids.insert(msg.id.0.clone()) {
                combined_messages.push(msg.clone());
            }
        }
        combined_messages.sort_by_key(|m| m.seq);

        let before_tokens: u64 = combined_messages
            .iter()
            .map(|m| {
                let s = serde_json::to_string(m).unwrap_or_default();
                (s.len() as u64).div_ceil(4)
            })
            .sum();

        // 先将合并历史中被用户 Pin 钉住的消息提升至 pinned_items 永驻区，保证跨多次换窗绝不丢失。
        // Promote pinned messages into permanent pinned_items so Pins survive repeated handoffs.
        for msg in combined_messages.iter().filter(|m| m.is_pinned) {
            self.promote_pinned_message(msg);
        }

        // A root API continuation needs the active turn trigger (real user input, job_notification,
        // or synthetic continuation prompt) plus the latest complete tool exchange belonging to that
        // turn (including parallel tool results and trailing harness notes). Never resurrect an
        // ancient already-answered user question, emit orphan ToolResults, or start with Assistant.
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        // Fold expired unpinned images strictly at this window transition (epoch boundary),
        // computing turn age against the full pre-handoff window before selecting retained messages.
        let retained_messages = if live_briefs && self.delegation_tools_schema.is_none() {
            let folded_window = fold_expired_images(window_messages, image_ttl_turns);
            let mut keep = vec![false; folded_window.len()];
            let trigger_idx = folded_window
                .iter()
                .rposition(is_active_turn_trigger)
                .or_else(|| folded_window.iter().rposition(|m| m.role == Role::User));
            if let Some(t_idx) = trigger_idx {
                keep[t_idx] = true;
            }
            let search_from = trigger_idx.unwrap_or(0);
            if let Some(rel_tool) = folded_window[search_from..].iter().rposition(|m| m.role == Role::Tool) {
                let last_tool = search_from + rel_tool;
                // Keep trailing messages after the latest tool result (e.g. harness notes / steers).
                for flag in &mut keep[last_tool..] {
                    *flag = true;
                }
                // Include all contiguous Role::Tool results from the same parallel batch.
                let mut k = last_tool;
                while k > search_from && folded_window[k - 1].role == Role::Tool {
                    k -= 1;
                    keep[k] = true;
                }
            } else if let Some(rel_user) = folded_window[search_from..].iter().rposition(|m| m.role == Role::User) {
                // Keep any trailing harness-note continuation after the active trigger.
                let last_user = search_from + rel_user;
                if Some(last_user) != trigger_idx {
                    for flag in &mut keep[last_user..] {
                        *flag = true;
                    }
                }
            }
            let mut retained = finalize_handoff_retained(&folded_window, keep);
            mark_resumed_turn_trigger(&folded_window, &mut retained);
            retained
        } else if self.delegation_tools_schema.is_some() {
            let folded_combined = fold_expired_images(&combined_messages, image_ttl_turns);
            let mut keep = vec![false; folded_combined.len()];
            for (idx, msg) in folded_combined.iter().enumerate() {
                if msg.is_pinned {
                    keep[idx] = true;
                }
            }
            if let Some(last_tool) = folded_combined.iter().rposition(|m| m.role == Role::Tool) {
                keep[last_tool] = true;
                let mut k = last_tool;
                while k > 0 && folded_combined[k - 1].role == Role::Tool {
                    k -= 1;
                    keep[k] = true;
                }
                for flag in &mut keep[last_tool + 1..] {
                    *flag = true;
                }
            }
            let mut retained = finalize_handoff_retained(&folded_combined, keep);
            mark_resumed_turn_trigger(&folded_combined, &mut retained);
            retained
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

        let budget = self.tower_budget();
        const MAX_COMPACTION_PASSES: usize = 5;
        let card_id = format!("chap-ep{}-{}", previous_epoch_no, self.state.chapter_cards.len() + 1);
        let mut evicted_seqs: BTreeSet<u64> = BTreeSet::new();
        let mut new_chapter_card = None;
        let mut card_slot: Option<usize> = None;
        let mut tier3_retained: Vec<Message> = combined_messages.clone();
        let mut final_tower = {
            let input = self.build_tower_input(budget, &tier3_retained, image_ttl_turns);
            build_skeletal_tower_with_live_pins(&input, features, &live_pins)
        };
        for _ in 0..MAX_COMPACTION_PASSES {
            if final_tower.chapter_compression_candidate_seqs.is_empty() {
                break;
            }
            let before_len = evicted_seqs.len();
            evicted_seqs.extend(final_tower.chapter_compression_candidate_seqs.iter().copied());
            if evicted_seqs.len() == before_len {
                break;
            }
            tier3_retained =
                combined_messages.iter().filter(|m| m.is_pinned || !evicted_seqs.contains(&m.seq)).cloned().collect();
            let evicted_vec: Vec<u64> = evicted_seqs.iter().copied().collect();
            if let Some(card) = compress_messages_to_chapter_card(card_id.clone(), &combined_messages, &evicted_vec) {
                if let Some(idx) = card_slot {
                    if let Some(slot) = self.state.chapter_cards.get_mut(idx) {
                        *slot = card.clone();
                    }
                    new_chapter_card = Some(card);
                } else if let Some(existing_idx) = self
                    .state
                    .chapter_cards
                    .iter()
                    .position(|c| c.start_seq == card.start_seq && c.end_seq == card.end_seq)
                {
                    card_slot = Some(existing_idx);
                } else {
                    card_slot = Some(self.state.chapter_cards.len());
                    self.state.chapter_cards.push(card.clone());
                    new_chapter_card = Some(card);
                }
            }
            let next_input = self.build_tower_input(budget, &tier3_retained, image_ttl_turns);
            final_tower = build_skeletal_tower_with_live_pins(&next_input, features, &live_pins);
        }

        tier3_retained.retain(stays_in_skeletal_history);
        self.state.recent_skeletal_history = tier3_retained;

        let new_epoch_no = previous_epoch_no + 1;
        let new_epoch_id = EpochId(format!("epoch-{}", new_epoch_no));
        self.state.epoch_no = new_epoch_no;
        self.state.epoch_id = new_epoch_id.clone();
        self.state.handoff_advice_level = 0;
        self.state.handoff_advice_prompt = None;
        self.state.sealed_layer3_text =
            if final_tower.rendered_text.is_empty() { None } else { Some(final_tower.rendered_text.clone()) };
        self.invalidate_epoch_prefix();

        let tokens_freed = before_tokens.saturating_sub(final_tower.total_tokens);

        SkeletalHandoffResult {
            previous_epoch_no,
            previous_epoch_id,
            new_epoch_no,
            new_epoch_id,
            reason,
            tower: final_tower,
            new_chapter_card,
            tokens_freed,
            retained_messages,
        }
    }
}
