//! The settings a session runs with, and their presets.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use self::limits::{
    ContextLimits, ContextLimitsError, ContextThresholds, HANDOFF_RESERVE_TOKENS, MAX_HANDOFF_FORCE_PERCENT,
    MAX_HANDOFF_SOFT_REMIND_PERCENT, MIN_HANDOFF_FORCE_PERCENT, MIN_HANDOFF_SOFT_REMIND_PERCENT,
};
pub use self::patch::HarnessFeaturesPatch;
// The server, the providers and the tools still use these by their old path.
pub use crate::tool_schema::{
    apply_rationale_schema, bridge_tool_definitions, deploy_hot_tool_schema, effort_tool_schema, readonly_tool_allowed,
    subagent_tool_schema, tool_surface, tool_surface_for_features, RUN_CODE_DESCRIPTION, RUN_CODE_HOST_NOTE,
};

mod limits;
mod patch;

/// Top-level tool surface mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSurfaceMode {
    /// Expose only run_code + effort.
    #[serde(rename = "compact_2")]
    Compact2,
    /// Classic tool surface.
    ClassicTools,
}

/// Feature flag preset names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeaturePreset {
    /// Context Saver preset.
    UltraSaver,
    /// Balanced preset.
    Balanced,
    /// Vanilla classic client parity preset.
    VanillaClassic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AntiSlumpMode {
    #[default]
    Subagent,
    Borrow,
}

/// How large texts are drawn for a model. In every style but `Condensed`, the ASCII marks and digits that are easy to
/// take for another one are 8 pixels wide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PictureStyle {
    /// The other ones are 7 pixels wide, and there is more room between the lines.
    Roomy,
    /// 7 pixels wide.
    Standard,
    /// As `Standard`, but each letter is as wide as its shape needs, except `I` and `l`.
    Proportional,
    /// As `Proportional`, but a start that lines in a row share is drawn only once.
    Ditto,
    /// Every ASCII character comes from a condensed font and is as wide as its shape needs, also `I`, `l`, digits and
    /// marks.
    Condensed,
    /// 6 pixels wide.
    Compact,
}

/// Modular feature flags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessFeatures {
    /// Browser tool availability is fixed when the session is created.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_browser: bool,
    /// `h.web_search` and `h.web_open`, on the ChatGPT subscription.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_web_search: bool,
    /// Chat image preview (UI only).
    #[serde(default = "default_chat_image_preview")]
    pub enable_chat_image_preview: bool,
    /// Persist account-level subscription quota readings for user turns.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_turn_quota: bool,
    /// Low-tier pre-turn source slice prefetching.
    pub enable_prefetch: bool,
    /// Session can dispatch subagents/teams. When false the `subagent` and `team` tools are absent
    /// from the tool surface and MCP catalog and are rejected at execution time.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_subagents: bool,
    /// Strip sealed historical thinking on supported backends.
    pub enable_rationale: bool,
    /// Checkpoint-based Rewind-Squash compaction.
    pub enable_rewind_squash: bool,
    /// Tail-strip assistant thinking in transcript at Idle boundary.
    pub enable_thinking_tail_strip: bool,
    /// Batch two-tier silent preflight gate.
    pub enable_silent_preflight: bool,
    /// 15k skeletal handoff and 3-level chapter tower.
    pub enable_skeletal_handoff: bool,
    /// Whether the window may change inside a turn, between two calls of tools. The old name is from the time when only
    /// Claude Code did that; settings and clients still have it.
    #[serde(default = "crate::browser::default_enabled", alias = "enable_claude_in_turn_handoff")]
    pub enable_in_turn_handoff: bool,
    /// Opt-in executor-written corrections for the same Claude SDK run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enable_mistake_notes: bool,
    /// Code-fence-aware inline <note> extraction.
    pub enable_inline_notes: bool,
    /// Anti-slump auto-escalation from low to med.
    pub enable_anti_slump: bool,
    #[serde(default)]
    pub anti_slump_mode: AntiSlumpMode,
    /// Silent folding of clean bash exit-0 output.
    pub enable_bash_compress: bool,
    /// Controlled post-write targeted verification (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_targeted_verify")]
    pub targeted_verify: bool,
    /// Automatic source context bundling for failure stack frames (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_trace_bundling")]
    pub trace_bundling: bool,
    /// Version-bound proof-carrying patch verification (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_proof_carrying_patch")]
    pub proof_carrying_patch: bool,
    /// Results of commands carry facts about what changed and what was verified (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_receipt_facts")]
    pub receipt_facts: bool,
    /// The gate that hints at, and once rejects, a call that gets nowhere (default on).
    #[serde(default = "crate::browser::default_enabled", alias = "enable_soft_gate")]
    pub soft_gate: bool,
    /// AGY background resident interactive mode (default on, falls back to -p).
    #[serde(default = "crate::browser::default_enabled", alias = "enable_agy_resident")]
    pub agy_resident: bool,
    /// AGY local Gemini native gateway mode (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_agy_gateway")]
    pub agy_gateway: bool,
    /// Shorter receipts for file writes; the stored change stays complete. Off by default: in a trial the model needed
    /// more turns with it (108 instead of 73) for the same result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_compact_edit_ack")]
    pub compact_edit_ack: bool,
    /// Tells the model when its script keeps printing `[object Object]`. Off by default: a trial showed no gain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_object_object_hint")]
    pub object_object_hint: bool,
    /// Keep window experience as numbered notes, word for word, instead of a work_style paragraph that the model
    /// rewrites (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_numbered_experience")]
    pub numbered_experience: bool,
    /// The models of `text_picture_models` get large results and the overview at the start of a window as pictures,
    /// which cost less (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_text_pictures")]
    pub text_pictures: bool,
    /// The models that get text as pictures. By default the ones that read them reliably: others copy the line
    /// beside the right one, or make up digits.
    #[serde(default = "default_text_picture_models")]
    pub text_picture_models: BTreeSet<String>,
    /// How the pictures are drawn for a model, where the user chose it. For any other model the server chooses.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub text_picture_styles: BTreeMap<String, PictureStyle>,
    /// With `text_pictures`, the long programs that the model wrote are shown to it as pictures with their results,
    /// before the next request reads them (experimental, default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_program_pictures")]
    pub program_pictures: bool,
    /// Optional hybrid handoff: preserve current task data as exact text; archive older material as pictures.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff_pictures: bool,
    /// Enable Tier 2 compile/typecheck silent preflight (requires enable_silent_preflight, default off).
    #[serde(default)]
    pub enable_tier2_preflight: bool,
    /// Non-pinned image retention turns on window transitions/compaction (default 3; never mutates active-window prefix).
    #[serde(default = "default_image_ttl_turns")]
    pub image_ttl_turns: u64,
    /// Optional soft-remind/urge handoff threshold percent (None = auto default; 10..=95 overrides urge ratio).
    #[serde(default)]
    pub handoff_soft_remind_percent: Option<u8>,
    /// Optional force handoff threshold percent (None = auto default; 15..=99 > soft_remind overrides force ratio).
    #[serde(default)]
    pub handoff_force_percent: Option<u8>,
    /// Exposed top-level tool surface mode.
    pub tool_surface_mode: ToolSurfaceMode,
}

impl HarnessFeatures {
    /// Context Saver preset: ultra_saver.
    pub fn ultra_saver() -> Self {
        Self {
            enable_browser: true,
            enable_web_search: true,
            enable_chat_image_preview: true,
            enable_turn_quota: true,
            enable_prefetch: false,
            enable_subagents: true,
            enable_rationale: true,
            enable_rewind_squash: true,
            enable_thinking_tail_strip: true,
            enable_silent_preflight: true,
            enable_skeletal_handoff: true,
            enable_mistake_notes: false,
            enable_in_turn_handoff: true,
            enable_inline_notes: true,
            enable_anti_slump: true,
            anti_slump_mode: AntiSlumpMode::Subagent,
            enable_bash_compress: true,
            targeted_verify: false,
            trace_bundling: false,
            proof_carrying_patch: false,
            receipt_facts: false,
            soft_gate: true,
            agy_resident: true,
            agy_gateway: false,
            compact_edit_ack: false,
            object_object_hint: false,
            numbered_experience: false,
            text_pictures: false,
            text_picture_models: default_text_picture_models(),
            text_picture_styles: BTreeMap::new(),
            program_pictures: false,
            handoff_pictures: false,
            enable_tier2_preflight: false,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            handoff_soft_remind_percent: None,
            handoff_force_percent: None,
            tool_surface_mode: ToolSurfaceMode::Compact2,
        }
    }

    /// Preset: balanced.
    pub fn balanced() -> Self {
        Self {
            enable_browser: true,
            enable_web_search: true,
            enable_chat_image_preview: true,
            enable_turn_quota: true,
            enable_prefetch: false,
            enable_subagents: true,
            enable_rationale: false,
            enable_rewind_squash: true,
            enable_thinking_tail_strip: true,
            enable_silent_preflight: true,
            enable_skeletal_handoff: true,
            enable_mistake_notes: false,
            enable_in_turn_handoff: true,
            enable_inline_notes: true,
            enable_anti_slump: true,
            anti_slump_mode: AntiSlumpMode::Subagent,
            enable_bash_compress: true,
            targeted_verify: false,
            trace_bundling: false,
            proof_carrying_patch: false,
            receipt_facts: false,
            soft_gate: false,
            agy_resident: true,
            agy_gateway: false,
            compact_edit_ack: false,
            object_object_hint: false,
            numbered_experience: false,
            text_pictures: false,
            text_picture_models: default_text_picture_models(),
            text_picture_styles: BTreeMap::new(),
            program_pictures: false,
            handoff_pictures: false,
            enable_tier2_preflight: false,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            handoff_soft_remind_percent: None,
            handoff_force_percent: None,
            tool_surface_mode: ToolSurfaceMode::ClassicTools,
        }
    }

    /// Preset: vanilla_classic.
    pub fn vanilla_classic() -> Self {
        Self {
            enable_browser: true,
            enable_web_search: true,
            enable_chat_image_preview: true,
            enable_turn_quota: true,
            enable_prefetch: false,
            enable_subagents: true,
            enable_rationale: false,
            enable_rewind_squash: false,
            enable_thinking_tail_strip: false,
            enable_silent_preflight: false,
            enable_skeletal_handoff: false,
            enable_mistake_notes: false,
            enable_in_turn_handoff: true,
            enable_inline_notes: false,
            enable_anti_slump: false,
            anti_slump_mode: AntiSlumpMode::Subagent,
            enable_bash_compress: false,
            targeted_verify: false,
            trace_bundling: false,
            proof_carrying_patch: false,
            receipt_facts: false,
            soft_gate: false,
            agy_resident: false,
            agy_gateway: false,
            compact_edit_ack: false,
            object_object_hint: false,
            numbered_experience: false,
            text_pictures: false,
            text_picture_models: default_text_picture_models(),
            text_picture_styles: BTreeMap::new(),
            program_pictures: false,
            handoff_pictures: false,
            enable_tier2_preflight: false,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            handoff_soft_remind_percent: None,
            handoff_force_percent: None,
            tool_surface_mode: ToolSurfaceMode::ClassicTools,
        }
    }

    /// Construct from a FeaturePreset.
    pub fn from_preset(preset: FeaturePreset) -> Self {
        match preset {
            FeaturePreset::UltraSaver => Self::ultra_saver(),
            FeaturePreset::Balanced => Self::balanced(),
            FeaturePreset::VanillaClassic => Self::vanilla_classic(),
        }
    }

    /// Match against known presets if exact.
    pub fn matching_preset(&self) -> Option<FeaturePreset> {
        if *self == Self::ultra_saver() {
            Some(FeaturePreset::UltraSaver)
        } else if *self == Self::balanced() {
            Some(FeaturePreset::Balanced)
        } else if *self == Self::vanilla_classic() {
            Some(FeaturePreset::VanillaClassic)
        } else {
            None
        }
    }

    /// Follow a saved machine-level change: only fields that changed, and only where the session still has the old value.
    pub fn follow_machine(&mut self, old: &Self, new: &Self) {
        let fields = |features: &Self| match serde_json::to_value(features) {
            Ok(Value::Object(map)) => map,
            _ => unreachable!("features serialize to an object"),
        };
        let (mut mine, old, new) = (fields(self), fields(old), fields(new));
        for key in old.keys().chain(new.keys()) {
            let fixed = matches!(key.as_str(), "enable_browser" | "enable_turn_quota");
            if fixed || old.get(key) == new.get(key) || mine.get(key) != old.get(key) {
                continue;
            }
            match new.get(key) {
                Some(value) => mine.insert(key.clone(), value.clone()),
                None => mine.remove(key),
            };
        }
        *self = serde_json::from_value(Value::Object(mine)).expect("merged features stay valid");
    }

    /// Whether a model gets large texts as pictures. The names of a model with a larger window (`[1m]`) and of a dated
    /// release are names of the same model.
    pub fn sends_pictures_to(&self, model: &str) -> bool {
        self.text_pictures && self.picture_model_selected(model)
    }

    /// The selected models can use the independent handoff picture option.
    pub fn sends_handoff_pictures_to(&self, model: &str) -> bool {
        self.handoff_pictures && self.picture_model_selected(model)
    }

    /// Selection without any individual picture feature switch.
    pub fn picture_model_selected(&self, model: &str) -> bool {
        self.text_picture_models.iter().any(|chosen| base_model(chosen) == base_model(model))
    }

    /// The style that the user chose for the pictures of a model.
    pub fn picture_style(&self, model: &str) -> Option<PictureStyle> {
        let mut styles = self.text_picture_styles.iter();
        styles.find(|(chosen, _)| base_model(chosen) == base_model(model)).map(|(_, style)| *style)
    }

    /// Whether the window of a running turn may change. Otherwise the next window begins with the next turn.
    pub fn changes_window_in_turn(&self) -> bool {
        self.enable_skeletal_handoff && self.enable_in_turn_handoff
    }

    /// Resolve effective image TTL turns.
    pub fn effective_image_ttl_turns(&self, config_ttl: u64) -> u64 {
        if self.image_ttl_turns != DEFAULT_IMAGE_TTL_TURNS {
            self.image_ttl_turns
        } else {
            config_ttl
        }
    }
}

impl Default for HarnessFeatures {
    fn default() -> Self {
        Self::ultra_saver()
    }
}

pub fn default_text_picture_models() -> BTreeSet<String> {
    ["claude-opus-5-6", "claude-sonnet-5-6"].map(String::from).into()
}

fn base_model(id: &str) -> &str {
    let id = id.split('[').next().unwrap_or(id);
    match id.rsplit_once('-') {
        Some((base, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => id,
    }
}

/// Default image retention turns on window transitions.
pub const DEFAULT_IMAGE_TTL_TURNS: u64 = 3;
pub fn default_image_ttl_turns() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

pub fn default_chat_image_preview() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_json_without_the_field_keeps_subagents_enabled() {
        let mut v = serde_json::to_value(HarnessFeatures::ultra_saver()).unwrap();
        v.as_object_mut().unwrap().remove("enable_subagents");
        assert!(serde_json::from_value::<HarnessFeatures>(v).unwrap().enable_subagents);
    }
}
