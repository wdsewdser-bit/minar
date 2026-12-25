//! Builds the messages and tools of one request.

use harness_context::{assemble_sandwich_with_prefix_and_patch, build_skeletal_tower, AssembledContext, SandwichInput};
use harness_types::message::PrefetchedSlice;
use harness_types::{HarnessFeatures, Message, RequestCapabilities};

use super::TowerEngine;

#[derive(Clone, Debug)]
pub(super) struct EpochPrefixCache {
    epoch_no: u64,
    features_hash: String,
    sealed_layer3_hash: Option<String>,
    system_layers: Vec<String>,
}

/// Normalize out UI/runtime-only feature fields that do not affect Layer 1/2/3 or tools_schema,
/// so tuning settings like handoff thresholds, image_ttl_turns, or Tier 2 preflight mid-session
/// never invalidates the live KV-cache epoch prefix.
pub(crate) fn hash_features_for_prefix(features: &HarnessFeatures) -> String {
    let mut prefix_only = features.clone();
    prefix_only.enable_chat_image_preview = true;
    prefix_only.enable_turn_quota = true;
    prefix_only.enable_tier2_preflight = false;
    prefix_only.image_ttl_turns = harness_types::features::DEFAULT_IMAGE_TTL_TURNS;
    prefix_only.handoff_soft_remind_percent = None;
    prefix_only.handoff_force_percent = None;
    let bytes = serde_json::to_vec(&prefix_only).unwrap_or_default();
    blake3::hash(&bytes).to_hex().to_string()
}

fn hash_sealed_layer3(features: &HarnessFeatures, sealed_layer3: Option<&str>) -> Option<String> {
    if !features.enable_skeletal_handoff {
        return None;
    }
    sealed_layer3.map(|s| blake3::hash(s.as_bytes()).to_hex().to_string())
}

impl TowerEngine {
    /// Drop the cached epoch prefix, so that the next request builds its standing layers from current state.
    pub fn invalidate_epoch_prefix(&mut self) {
        self.epoch_prefix = None;
        self.state.inherited_prompt_prefix = None;
    }

    /// Assemble 4-layer sandwich request with epoch-locked 15k Layer 3 and byte-stable prefix.
    pub fn assemble_request(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: &[Message],
        prefetched_slices: &[PrefetchedSlice],
        is_first_turn_in_session: bool,
    ) -> AssembledContext {
        self.assemble_request_with_mcp(
            features,
            capabilities,
            window_messages,
            prefetched_slices,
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
        is_first_turn_in_session: bool,
        mcp_tools: &[serde_json::Value],
        mcp_skills: &[String],
    ) -> AssembledContext {
        self.assemble_request_with_mcp_and_tools_patch(
            features,
            capabilities,
            window_messages.to_vec(),
            prefetched_slices,
            is_first_turn_in_session,
            mcp_tools,
            mcp_skills,
            |_| {},
        )
    }

    /// Like [`Self::assemble_request_with_mcp`], but takes the window by value because the request keeps it,
    /// and lets the caller change a tool catalog of its own (`deploy_hot`) before it is measured and hashed.
    pub(crate) fn assemble_request_with_mcp_and_tools_patch<F>(
        &mut self,
        features: &HarnessFeatures,
        capabilities: &RequestCapabilities,
        window_messages: Vec<Message>,
        prefetched_slices: &[PrefetchedSlice],
        is_first_turn_in_session: bool,
        mcp_tools: &[serde_json::Value],
        mcp_skills: &[String],
        patch_tools: F,
    ) -> AssembledContext
    where
        F: FnOnce(&mut serde_json::Value),
    {
        let budget = self.tower_budget();

        // Lock Layer 3 on first assembly of the epoch so intra-epoch prefix bytes never drift.
        let image_ttl_turns = features.effective_image_ttl_turns(self.config.image_ttl_turns);
        if features.enable_skeletal_handoff && self.state.sealed_layer3_text.is_none() {
            let tower_input = self.build_tower_input(budget, &[], image_ttl_turns);
            let tower = build_skeletal_tower(&tower_input, features);
            if tower.enabled && !tower.rendered_text.is_empty() {
                self.state.sealed_layer3_text = Some(tower.rendered_text);
            }
        }

        let tower_input = if !features.enable_skeletal_handoff {
            None
        } else if self.state.sealed_layer3_text.is_none() {
            Some(self.build_tower_input(budget, &window_messages, image_ttl_turns))
        } else {
            None
        };

        let input = SandwichInput {
            epoch_no: self.state.epoch_no,
            features: features.clone(),
            capabilities: capabilities.clone(),
            limits: self.effective_limits_for_features(features),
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
            window_messages,
            prefetched_slices: prefetched_slices.to_vec(),
            user_steer_notes: Vec::new(),
            is_first_turn_in_session,
            image_ttl_turns,
            extra_tools: mcp_tools.to_vec(),
        };

        if self.state.inherited_prompt_prefix.as_ref().is_some_and(|(epoch, _, _)| *epoch != self.state.epoch_no) {
            self.state.inherited_prompt_prefix = None;
        }

        let features_hash = hash_features_for_prefix(features);
        let sealed_layer3_hash = hash_sealed_layer3(features, self.state.sealed_layer3_text.as_deref());
        let cached = self.epoch_prefix.as_ref().filter(|p| {
            p.epoch_no == self.state.epoch_no
                && p.features_hash == features_hash
                && p.sealed_layer3_hash == sealed_layer3_hash
        });
        let (layers, schema) = match (&self.state.inherited_prompt_prefix, cached) {
            (Some((_, layers, schema)), _) => (Some(layers.clone()), Some(schema.clone())),
            // Layers stay byte-stable within an epoch; the tool catalog must follow live
            // MCP changes (reconnect adding a tool has to reach the model immediately).
            // A delegated child keeps its dispatch catalog: the session surface would drop
            // run_code and expose subagent/effort from the second step on.
            (None, cached) => (cached.map(|p| p.system_layers.clone()), self.delegation_tools_schema.clone()),
        };
        let is_new_prefix = layers.is_none();
        // A fork sends the list of its parent word for word, or it would not share the cache of the parent. The runner of
        // the tools refuses a call of one that is for the parent only.
        let inherited = self.state.inherited_prompt_prefix.is_some();
        let patch_tools = |schema: &mut serde_json::Value| {
            if !inherited {
                patch_tools(schema);
            }
        };

        let assembled = assemble_sandwich_with_prefix_and_patch(input, layers, schema, patch_tools);

        if is_new_prefix {
            self.epoch_prefix = Some(EpochPrefixCache {
                epoch_no: self.state.epoch_no,
                features_hash,
                sealed_layer3_hash,
                system_layers: assembled.system_layers.clone(),
            });
        }
        self.state.last_prefix_blake3 = Some(assembled.prefix_blob.blake3.clone());
        self.state.last_canonical_blake3 = Some(assembled.canonical_blob.blake3.clone());
        assembled
    }
}
