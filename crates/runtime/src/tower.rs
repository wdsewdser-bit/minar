//! 15k 3-tier skeletal memory tower coordinator and byte-stable sandwich assembly (W17).

use std::collections::{BTreeMap, BTreeSet};

use harness_context::{
    assemble_sandwich, build_skeletal_tower, compress_messages_to_chapter_card,
    effective_context_limit, normalize_newlines, AssembledContext, ChapterCard,
    HandoffDecision, HandoffReason, HotFileEntry, LedgerNoteEntry, PinnedItem, SandwichInput,
    SkeletalTower, SkeletalTowerInput, TowerBudget, DEFAULT_IMAGE_TTL_TURNS,
};
use harness_context::skeletal_tower::{build_skeletal_tower_with_live_pins, evaluate_handoff_at_limit};
use harness_types::events::{Block, PinTargetKind, PrefetchedSlice};
use harness_types::{
    BlobRef, EpochId, HarnessFeatures, Message, RequestCapabilities, Role, Tier,
};
use serde::{Deserialize, Serialize};

/// 热文件路径归一化键（反斜杠归一 + 小写），在线合并与事件重放共用同一口径。
/// Normalized hot-file path key shared by the live merge and event replay.
fn hot_file_path_key(path_display: &str) -> String {
    path_display.replace('\\', "/").to_lowercase()
}

/// 会话级上下文拼装与抽骨塔静态配置 / Per-session configuration for sandwich & skeletal tower assembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextAssemblyConfig {
    pub model_window: u64,
    pub max_output_reserve: u64,
    pub limits: harness_types::features::ContextLimits,
    pub core_discipline: String,
    pub project_instructions: String,
    pub directory_tree: String,
    #[serde(default)]
    pub mcp_skills_index: Vec<String>,
    #[serde(default)]
    pub available_tier_models: BTreeMap<Tier, Vec<String>>,
    #[serde(default = "default_image_ttl")]
    pub image_ttl_turns: u64,
    #[serde(default = "default_auto_handoff_on_force")]
    pub auto_handoff_on_force: bool,
}

fn default_image_ttl() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

fn default_auto_handoff_on_force() -> bool {
    true
}

impl Default for ContextAssemblyConfig {
    fn default() -> Self {
        Self::new("遵守最小改动原则，修改前核对符号与边界。")
    }
}

impl ContextAssemblyConfig {
    pub fn new(core_discipline: impl Into<String>) -> Self {
        Self {
            model_window: 200_000,
            max_output_reserve: 16_384,
            limits: harness_types::features::ContextLimits::default(),
            core_discipline: core_discipline.into(),
            project_instructions: String::new(),
            directory_tree: String::new(),
            mcp_skills_index: Vec::new(),
            available_tier_models: BTreeMap::new(),
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            auto_handoff_on_force: true,
        }
    }

    pub fn with_model_window(mut self, model_window: u64) -> Self {
        self.model_window = model_window;
        self
    }

    pub fn with_max_output_reserve(mut self, max_output_reserve: u64) -> Self {
        self.max_output_reserve = max_output_reserve;
        self
    }

    pub fn with_limits(mut self, limits: harness_types::features::ContextLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_project_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.project_instructions = instructions.into();
        self
    }

    pub fn with_directory_tree(mut self, tree: impl Into<String>) -> Self {
        self.directory_tree = tree.into();
        self
    }

    pub fn with_mcp_skills_index(mut self, entries: Vec<String>) -> Self {
        self.mcp_skills_index = entries;
        self
    }

    pub fn with_available_tier_models(mut self, models: BTreeMap<Tier, Vec<String>>) -> Self {
        self.available_tier_models = models;
        self
    }

    pub fn with_image_ttl_turns(mut self, turns: u64) -> Self {
        self.image_ttl_turns = turns;
        self
    }

    pub fn with_auto_handoff_on_force(mut self, enabled: bool) -> Self {
        self.auto_handoff_on_force = enabled;
        self
    }
}

/// 抽骨记忆塔与纪元运行时快照 / Runtime snapshot of the 15k skeletal tower and active epoch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TowerStateSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_prompt_prefix: Option<(u64, Vec<String>, serde_json::Value)>,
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
            legacy_prompt_prefix: None,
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

/// 抽骨记忆塔与确定性三明治请求组装协调器 / Coordinator for 15k skeletal tower & byte-stable context assembly.
#[derive(Clone, Debug)]
pub struct TowerEngine {
    config: ContextAssemblyConfig,
    base_config: ContextAssemblyConfig,
    local_data_bytes: u64,
    resolved_window: Option<u64>,
    // Retain standing layers and the matching tool catalog together. The canonical
    // request restores this cache after restart without a second copy in snapshots.
    epoch_prefix: Option<(u64, Vec<String>, serde_json::Value)>,
    delegation_tools_schema: Option<serde_json::Value>,
    state: TowerStateSnapshot,
}

impl TowerEngine {
    pub fn new(config: ContextAssemblyConfig) -> Self {
        Self {
            base_config: config.clone(),
            config,
            local_data_bytes: 0,
            resolved_window: None,
            epoch_prefix: None,
            delegation_tools_schema: None,
            state: TowerStateSnapshot::default(),
        }
    }

    pub fn from_snapshot(config: ContextAssemblyConfig, state: TowerStateSnapshot) -> Self {
        Self { base_config: config.clone(), config, local_data_bytes: 0, resolved_window: None, state, epoch_prefix: None, delegation_tools_schema: None }
    }

    /// 每次路由后更新容量，离开 AGY 时恢复原配置 / Refresh after routing; restore base policy when leaving AGY.
    pub fn update_model_context(&mut self, window: Option<u64>, local_data_bytes: u64) {
        self.resolved_window = None;
        self.config = self.base_config.clone();
        self.local_data_bytes = 0;
        if let Some(window) = window.filter(|n| *n > 0) {
            self.config.model_window = window;
            self.config.limits.limit_tokens = window;
            self.config.limits.thresholds.hint = 0.50;
            self.config.limits.thresholds.urge = 0.65;
            self.config.limits.thresholds.force = 0.75;
            self.local_data_bytes = local_data_bytes;
        }
    }

    /// Unlike a raw model capacity, a registry window is already resolved against
    /// physical capacity and model/provider/global overrides (context.usage).
    pub(crate) fn update_routed_context(&mut self, window: Option<u64>, local_data_bytes: u64) {
        self.update_model_context(window, local_data_bytes);
        // Private delegations have no main-window meter and explicitly reserve
        // output space in their own rollover contract (including tiny windows).
        if self.delegation_tools_schema.is_none() {
            self.resolved_window = window.filter(|&n| n > 0);
        }
    }

    pub(crate) fn configure_delegation(&mut self, schema: serde_json::Value) {
        self.delegation_tools_schema = Some(schema);
    }

    pub fn config(&self) -> &ContextAssemblyConfig {
        &self.config
    }

    pub fn state(&self) -> &TowerStateSnapshot {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut TowerStateSnapshot {
        &mut self.state
    }

    /// 计算当前模型有效上限与 15k 抽骨预算 / Compute effective context limit and 15k tower budget.
    pub fn tower_budget(&self) -> TowerBudget {
        let effective_limit = effective_context_limit(
            &self.config.limits,
            self.config.model_window,
            self.config.max_output_reserve,
        );
        TowerBudget::for_effective_limit(effective_limit)
    }

    /// Upgrade compatibility: old epochs reuse their actual persisted prefix, never reconstructed literals.
    pub fn retain_legacy_prompt_from_canonical(&mut self,bytes:&[u8]) {
        if self.state.legacy_prompt_prefix.is_some(){return;}
        let Ok(value)=serde_json::from_slice::<serde_json::Value>(bytes) else{return;};
        if value["epoch_no"].as_u64()!=Some(self.state.epoch_no){return;}
        let Ok(layers)=serde_json::from_value::<Vec<String>>(value["system_layers"].clone()) else{return;};
        // Only freeze upgraded prefixes containing the prior contract. Fresh epochs use current text.
        if layers.iter().any(|s| {
            s.contains("已排除死胡同")
                || s.contains("decision|progress|constraint|reasoning")
                || s.contains("写清为什么执行这一步、已排除的方案和预期结果")
        }) || value["tools_schema"].to_string().contains("alternatives already ruled out") {
            self.state.legacy_prompt_prefix=Some((self.state.epoch_no,layers,value["tools_schema"].clone()));
        } else if value["tools_schema"].is_object() && self.epoch_prefix.is_none() {
            self.epoch_prefix = Some((self.state.epoch_no, layers, value["tools_schema"].clone()));
        }
    }

    /// 在请求组装时按 15k 预算锁定 Layer 3 并生成四层三明治（同 epoch 内前缀字节严格一致）。
    /// Assemble 4-layer sandwich request with epoch-locked 15k Layer 3 and byte-stable prefix.
    pub fn assemble_request(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: &[Message],
        prefetched_slices: &[PrefetchedSlice],
        user_steer_notes: &[String],
        is_first_turn_in_session: bool,
    ) -> AssembledContext {
        self.assemble_request_with_mcp(
            features,
            capabilities,
            window_messages,
            prefetched_slices,
            user_steer_notes,
            is_first_turn_in_session,
            &[],
            &[],
        )
    }

    pub fn assemble_request_with_mcp(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: &[Message],
        prefetched_slices: &[PrefetchedSlice],
        user_steer_notes: &[String],
        is_first_turn_in_session: bool,
        mcp_tools: &[serde_json::Value],
        mcp_skills: &[String],
    ) -> AssembledContext {
        let budget = self.tower_budget();

        // 若开启抽骨换窗且当前 epoch 尚未锁定 Layer 3，则在首次组装时按 15k 预算构建并锁定。
        // Lock Layer 3 on first assembly of the epoch so intra-epoch prefix bytes never drift.
        if features.enable_skeletal_handoff && self.state.sealed_layer3_text.is_none() {
            let tower_input = self.build_tower_input(budget, &[]);
            let tower = build_skeletal_tower(&tower_input, features);
            if tower.enabled && !tower.rendered_text.is_empty() {
                self.state.sealed_layer3_text = Some(tower.rendered_text);
            }
        }

        let tower_input = if !features.enable_skeletal_handoff {
            None
        } else if self.state.sealed_layer3_text.is_none() {
            Some(self.build_tower_input(budget, window_messages))
        } else {
            None
        };

        let input = SandwichInput {
            epoch_no: self.state.epoch_no,
            features: features.clone(),
            capabilities: capabilities.clone(),
            limits: self.config.limits.clone(),
            model_window: self.config.model_window,
            max_output_reserve: self.config.max_output_reserve,
            core_discipline: self.config.core_discipline.clone(),
            project_instructions: self.config.project_instructions.clone(),
            directory_tree: self.config.directory_tree.clone(),
            mcp_skills_index: {
                let mut merged = self.config.mcp_skills_index.clone();
                merged.extend(mcp_skills.iter().cloned());
                merged
            },
            available_tier_models: self.config.available_tier_models.clone(),
            sealed_layer3_text: if features.enable_skeletal_handoff {
                self.state.sealed_layer3_text.clone()
            } else {
                None
            },
            skeletal_tower: tower_input,
            window_messages: window_messages.to_vec(),
            prefetched_slices: prefetched_slices.to_vec(),
            user_steer_notes: user_steer_notes.to_vec(),
            is_first_turn_in_session,
            image_ttl_turns: self.config.image_ttl_turns,
            extra_tools: mcp_tools.to_vec(),
        };

        let mut assembled = assemble_sandwich(&input);
        if self.state.legacy_prompt_prefix.as_ref().is_some_and(|(epoch, _, _)| *epoch != self.state.epoch_no) {
            self.state.legacy_prompt_prefix = None;
        }
        if let Some((_, layers, schema)) = &self.state.legacy_prompt_prefix {
            harness_context::sandwich::retain_epoch_prefix(&mut assembled, layers.clone(), schema.clone());
        } else if let Some((_, layers, _)) = self.epoch_prefix.as_ref().filter(|p| p.0 == self.state.epoch_no) {
            // Layers stay byte-stable within an epoch; the tool catalog must follow live
            // MCP changes (reconnect adding a tool has to reach the model immediately).
            // A delegated child keeps its dispatch catalog: the session surface would drop
            // run_code and expose subagent/effort from the second step on.
            let schema = self.delegation_tools_schema.clone().unwrap_or_else(|| assembled.tools_schema.clone());
            harness_context::sandwich::retain_epoch_prefix(&mut assembled, layers.clone(), schema);
        } else if let Some(schema) = &self.delegation_tools_schema {
            let layers = assembled.system_layers.clone();
            harness_context::sandwich::retain_epoch_prefix(&mut assembled, layers, schema.clone());
        }
        if self.state.legacy_prompt_prefix.is_none() && self.epoch_prefix.as_ref().is_none_or(|p| p.0 != self.state.epoch_no) {
            self.epoch_prefix = Some((self.state.epoch_no, assembled.system_layers.clone(), assembled.tools_schema.clone()));
        }
        self.state.last_prefix_blake3 = Some(assembled.prefix_blob.blake3.clone());
        self.state.last_canonical_blake3 = Some(assembled.canonical_blob.blake3.clone());
        assembled
    }

    /// 评估当前用量是否达到 50% / 75% / 90% 或缓存过期换窗条件。
    /// Evaluate ratio-based skeletal handoff decision against effective limit & cache TTL.
    pub fn evaluate_handoff(
        &self,
        current_usage_tokens: u64,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        last_cache_write_elapsed_secs: Option<u64>,
    ) -> HandoffDecision {
        let limit = self.resolved_window.unwrap_or_else(|| effective_context_limit(
            &self.config.limits, self.config.model_window, self.config.max_output_reserve,
        ));
        let mut decision = evaluate_handoff_at_limit(
            &self.config.limits, capabilities, features, limit, current_usage_tokens,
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
        if matches!(decision.action, harness_context::HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold })
            && decision.current_usage_tokens < decision.effective_limit
            && self.local_data_bytes < 20 * 1024 * 1024
        {
            // The shared evaluator checks the token threshold before cache expiration. Re-evaluate
            // without the soft threshold so an expired cache at (say) 95% still triggers a switch.
            let mut limits = self.config.limits.clone();
            limits.thresholds.force = 1.0;
            return evaluate_handoff_at_limit(&limits, caps, features, decision.effective_limit,
                decision.current_usage_tokens, idle_secs.unwrap_or(0));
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
        for msg in self
            .state
            .recent_skeletal_history
            .iter()
            .chain(window_messages.iter())
        {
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

        // A root API continuation needs the live instruction and latest complete
        // tool exchange, including any harness notes following the results. Do
        // not permanently pin the instruction or replay the entire tool loop.
        let retained_messages = if live_briefs && self.delegation_tools_schema.is_none() {
            let user = window_messages.iter().rposition(Message::is_real_user_input);
            let exchange = window_messages.iter().rposition(|m| m.role == Role::Tool)
                .and_then(|i| i.checked_sub(1)).filter(|&i| window_messages[i].role == Role::Assistant);
            window_messages.iter().enumerate().filter(|(i, _)| {
                Some(*i) == user || exchange.is_some_and(|start| *i >= start)
            }).map(|(_, m)| m.clone()).collect()
        } else if self.delegation_tools_schema.is_some() {
            let recent_tool = combined_messages.iter().rposition(|m| m.role == harness_types::Role::Tool);
            let recent_assistant = recent_tool.and_then(|i| i.checked_sub(1)).filter(|&i| {
                combined_messages[i].role == harness_types::Role::Assistant
            });
            combined_messages.iter().enumerate().filter(|(i, m)| {
                m.is_pinned || Some(*i) == recent_tool || Some(*i) == recent_assistant
            }).map(|(_, m)| m.clone()).collect()
        } else {
            Vec::new()
        };
        let live_pins = retained_messages.iter().filter(|msg| {
            live_briefs && msg.is_pinned && msg.is_real_user_input()
                && msg.extracted_notes.is_empty()
                && msg.blocks.iter().all(|block| matches!(block, Block::Text { .. }))
        }).map(|msg| msg.id.clone()).collect();

        let budget = self.tower_budget();
        let initial_input = self.build_tower_input(budget, &combined_messages);
        let initial_tower = build_skeletal_tower_with_live_pins(&initial_input, features, &live_pins);

        let mut evicted_seqs: BTreeSet<u64> = initial_tower
            .chapter_compression_candidate_seqs
            .iter()
            .copied()
            .collect();
        let mut new_chapter_card = None;
        let mut tier3_retained: Vec<Message> = combined_messages
            .iter()
            .filter(|m| m.is_pinned || !evicted_seqs.contains(&m.seq))
            .cloned()
            .collect();

        let final_tower = if !evicted_seqs.is_empty() {
            let card_id = format!(
                "chap-ep{}-{}",
                previous_epoch_no,
                self.state.chapter_cards.len() + 1
            );
            let evicted_vec: Vec<u64> = evicted_seqs.iter().copied().collect();
            if let Some(card) =
                compress_messages_to_chapter_card(card_id.clone(), &combined_messages, &evicted_vec)
            {
                let already_exists = self
                    .state
                    .chapter_cards
                    .iter()
                    .any(|c| c.start_seq == card.start_seq && c.end_seq == card.end_seq);
                if !already_exists {
                    self.state.chapter_cards.push(card.clone());
                    new_chapter_card = Some(card);
                }
            }

            let mid_input = self.build_tower_input(budget, &tier3_retained);
            let mid_tower = build_skeletal_tower_with_live_pins(&mid_input, features, &live_pins);
            if !mid_tower.chapter_compression_candidate_seqs.is_empty() {
                evicted_seqs.extend(mid_tower.chapter_compression_candidate_seqs.iter().copied());
                tier3_retained = combined_messages
                    .iter()
                    .filter(|m| m.is_pinned || !evicted_seqs.contains(&m.seq))
                    .cloned()
                    .collect();
                let full_evicted: Vec<u64> = evicted_seqs.iter().copied().collect();
                if let Some(updated_card) = compress_messages_to_chapter_card(
                    card_id,
                    &combined_messages,
                    &full_evicted,
                ) {
                    if new_chapter_card.is_some() {
                        if let Some(last) = self.state.chapter_cards.last_mut() {
                            *last = updated_card.clone();
                        }
                        new_chapter_card = Some(updated_card);
                    }
                }
                let final_input = self.build_tower_input(budget, &tier3_retained);
                build_skeletal_tower_with_live_pins(&final_input, features, &live_pins)
            } else {
                mid_tower
            }
        } else {
            initial_tower
        };

        self.state.recent_skeletal_history = tier3_retained;

        let new_epoch_no = previous_epoch_no + 1;
        let new_epoch_id = EpochId(format!("epoch-{}", new_epoch_no));
        self.state.epoch_no = new_epoch_no;
        self.state.epoch_id = new_epoch_id.clone();
        self.state.handoff_advice_level=0;
        self.state.handoff_advice_prompt=None;
        self.state.sealed_layer3_text = if final_tower.rendered_text.is_empty() {
            None
        } else {
            Some(final_tower.rendered_text.clone())
        };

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

    /// 切换 Pin 永驻状态并按最新状态重新锁定 Layer 3（保证 Pin 永驻且后续回合前缀稳定）。
    /// Toggle permanent Pin status across Layer 3 state and re-seal Layer 3 deterministically.
    pub fn toggle_pin(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &mut [Message],
        target_kind: PinTargetKind,
        target_id: &str,
        pinned: bool,
    ) -> bool {
        let mut changed = false;
        match target_kind {
            PinTargetKind::Message => {
                // 同步更新当前窗口与已转入抽骨底座的历史消息，防止二次换窗时旧状态重钉或新 Pin 漏网。
                for msg in window_messages
                    .iter_mut()
                    .chain(self.state.recent_skeletal_history.iter_mut())
                {
                    if msg.id.0 == target_id && msg.is_pinned != pinned {
                        msg.is_pinned = pinned;
                        msg.canonical_bytes_ref = None;
                        changed = true;
                    }
                }
                if pinned {
                    if let Some(msg) = window_messages
                        .iter()
                        .chain(self.state.recent_skeletal_history.iter())
                        .find(|m| m.id.0 == target_id)
                        .cloned()
                    {
                        self.promote_pinned_message(&msg);
                        changed = true;
                    }
                } else {
                    let before = self.state.pinned_items.len();
                    self.state
                        .pinned_items
                        .retain(|p| !(p.kind == "message" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
            PinTargetKind::Note => {
                for note in &mut self.state.notes {
                    if note.id == target_id && note.is_pinned != pinned {
                        note.is_pinned = pinned;
                        changed = true;
                    }
                }
                if !pinned {
                    let before = self.state.pinned_items.len();
                    self.state
                        .pinned_items
                        .retain(|p| !(p.kind == "note" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
            PinTargetKind::FileSlice => {
                for hf in &mut self.state.hot_files {
                    if hf.path_display == target_id && hf.is_pinned != pinned {
                        hf.is_pinned = pinned;
                        changed = true;
                    }
                }
                if pinned {
                    if !self
                        .state
                        .pinned_items
                        .iter()
                        .any(|p| p.kind == "file_slice" && p.id == target_id)
                    {
                        self.state.pinned_items.push(PinnedItem {
                            id: target_id.to_string(),
                            kind: "file_slice".to_string(),
                            title: target_id.to_string(),
                            content: target_id.to_string(),
                            source_seq: None,
                        });
                        changed = true;
                    }
                } else {
                    let before = self.state.pinned_items.len();
                    self.state
                        .pinned_items
                        .retain(|p| !(p.kind == "file_slice" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
        }

        // 仅在当前 epoch 尚未锁定 Layer 3 时才构建；窗口期已锁定则保持静态前缀不被中途打破。
        // Preserve intra-epoch cache prefix stability: only build if Layer 3 is not yet sealed.
        if features.enable_skeletal_handoff && self.state.sealed_layer3_text.is_none() {
            self.rebuild_sealed_layer3(features, window_messages);
        }
        changed
    }

    /// 新增或更新账本笔记条目（按 id 幂等更新）。
    /// Insert or update a ledger note entry by id.
    pub fn upsert_note(&mut self, note: LedgerNoteEntry) {
        if let Some(existing) = self.state.notes.iter_mut().find(|n| n.id == note.id) {
            *existing = note;
        } else {
            self.state.notes.push(note);
        }
    }

    /// 在线合并逻辑：按规范化路径幂等更新并保留既有 Pin。这是热文件 Pin 的唯一合并点，
    /// 其返回值即为持久化与事件重放采用的权威载荷。
    /// Live merge helper preserving the existing Pin; its return value is the single source of truth
    /// that both the Store row and the event payload carry.
    pub fn merge_hot_file_entry(
        hot_files: &mut Vec<HotFileEntry>,
        mut file: HotFileEntry,
    ) -> HotFileEntry {
        let target_key = hot_file_path_key(&file.path_display);
        if let Some(existing) = hot_files
            .iter_mut()
            .find(|f| hot_file_path_key(&f.path_display) == target_key)
        {
            file.is_pinned = file.is_pinned || existing.is_pinned;
            *existing = file.clone();
            file
        } else {
            hot_files.push(file.clone());
            file
        }
    }

    /// 事件重放专用：按规范化路径原样写入事件载荷（含 is_pinned），不再与既有条目合并。
    /// Replay-only: adopt the event payload verbatim; the live actor already performed the merge.
    pub fn apply_hot_file_event(hot_files: &mut Vec<HotFileEntry>, file: HotFileEntry) {
        let target_key = hot_file_path_key(&file.path_display);
        if let Some(existing) = hot_files
            .iter_mut()
            .find(|f| hot_file_path_key(&f.path_display) == target_key)
        {
            *existing = file;
        } else {
            hot_files.push(file);
        }
    }

    /// 新增或更新热文件工作集条目（按 path_display 幂等更新，保留已有 is_pinned）。
    /// Insert or update a hot file workset entry by path_display, preserving existing Pin.
    pub fn upsert_hot_file(&mut self, file: HotFileEntry) {
        let _ = Self::merge_hot_file_entry(&mut self.state.hot_files, file);
    }

    /// 重新构建并锁定当前 epoch 的 Layer 3 抽骨文本（在 Pin 变更或回退后调用）。
    /// Rebuild and lock Layer 3 skeletal tower text for the current state.
    pub fn rebuild_sealed_layer3(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &[Message],
    ) -> SkeletalTower {
        if !features.enable_skeletal_handoff {
            self.state.sealed_layer3_text = None;
            return SkeletalTower::disabled();
        }
        let budget = self.tower_budget();
        let mut combined: Vec<Message> = Vec::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        for msg in self
            .state
            .recent_skeletal_history
            .iter()
            .chain(window_messages.iter())
        {
            if seen_ids.insert(msg.id.0.clone()) {
                combined.push(msg.clone());
            }
        }
        combined.sort_by_key(|m| m.seq);
        let tower_input = self.build_tower_input(budget, &combined);
        let tower = build_skeletal_tower(&tower_input, features);
        self.state.sealed_layer3_text = if tower.rendered_text.is_empty() {
            None
        } else {
            Some(tower.rendered_text.clone())
        };
        tower
    }

    /// 为当前上下文规范拼装结果计算一个独立于具体消息的上下文 Spec BlobRef。
    /// Compute deterministic BlobRef for serialized tower state snapshot.
    pub fn snapshot_blob(&self) -> BlobRef {
        let bytes = serde_json::to_vec(&self.state).unwrap_or_default();
        BlobRef::from_bytes(&bytes, "application/json")
    }

    fn build_tower_input(
        &self,
        budget: TowerBudget,
        window_messages: &[Message],
    ) -> SkeletalTowerInput {
        SkeletalTowerInput {
            budget,
            core_ledger_summary: self.state.core_ledger_summary.clone(),
            pinned_items: self.state.pinned_items.clone(),
            notes: self.state.notes.clone(),
            hot_files: self.state.hot_files.clone(),
            chapter_cards: self.state.chapter_cards.clone(),
            messages: window_messages.to_vec(),
            image_ttl_turns: self.config.image_ttl_turns,
        }
    }

    fn promote_pinned_message(&mut self, msg: &Message) {
        if self
            .state
            .pinned_items
            .iter()
            .any(|p| p.kind == "message" && p.id == msg.id.0)
        {
            return;
        }
        let mut text_parts = Vec::new();
        for b in &msg.blocks {
            match b {
                Block::Text { text } => {
                    let norm = normalize_newlines(text.trim());
                    if !norm.is_empty() {
                        text_parts.push(norm);
                    }
                }
                Block::SystemSquash { summary, .. } => {
                    let norm = normalize_newlines(summary.trim());
                    if !norm.is_empty() {
                        text_parts.push(norm);
                    }
                }
                Block::Image { blob, alt_text } => {
                    let alt = alt_text.as_deref().unwrap_or("已钉住图像");
                    text_parts.push(format!("[📌 图像 #{}: {}]", blob.rev_short, alt));
                }
                _ => {}
            }
        }
        let content = if text_parts.is_empty() {
            msg.skeletal_summary.clone()
        } else {
            text_parts.join(" ")
        };
        let role_tag = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool => "tool",
        };
        self.state.pinned_items.push(PinnedItem {
            id: msg.id.0.clone(),
            kind: "message".to_string(),
            title: format!("{} #{}", role_tag, msg.seq),
            content,
            source_seq: Some(msg.seq),
        });
    }
}
