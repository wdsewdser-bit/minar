//! Partial changes to the settings, as the clients send them.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{AntiSlumpMode, HarnessFeatures, PictureStyle, ToolSurfaceMode};

impl HarnessFeatures {
    /// Apply a partial feature patch.
    pub fn apply_patch(&mut self, patch: &HarnessFeaturesPatch) {
        if let Some(v) = patch.enable_browser {
            self.enable_browser = v;
        }
        if let Some(v) = patch.enable_web_search {
            self.enable_web_search = v;
        }
        if let Some(v) = patch.enable_chat_image_preview {
            self.enable_chat_image_preview = v;
        }
        if let Some(v) = patch.enable_turn_quota {
            self.enable_turn_quota = v;
        }
        if let Some(v) = patch.enable_prefetch {
            self.enable_prefetch = v;
        }
        if let Some(v) = patch.enable_subagents {
            self.enable_subagents = v;
        }
        if let Some(v) = patch.enable_mistake_notes {
            self.enable_mistake_notes = v;
        }
        if let Some(v) = patch.enable_rationale {
            self.enable_rationale = v;
        }
        if let Some(v) = patch.enable_rewind_squash {
            self.enable_rewind_squash = v;
        }
        if let Some(v) = patch.enable_thinking_tail_strip {
            self.enable_thinking_tail_strip = v;
        }
        if let Some(v) = patch.enable_silent_preflight {
            self.enable_silent_preflight = v;
        }
        if let Some(v) = patch.enable_skeletal_handoff {
            self.enable_skeletal_handoff = v;
        }
        if let Some(v) = patch.enable_in_turn_handoff {
            self.enable_in_turn_handoff = v;
        }
        if let Some(v) = patch.enable_inline_notes {
            self.enable_inline_notes = v;
        }
        if let Some(v) = patch.enable_anti_slump {
            self.enable_anti_slump = v;
        }
        if let Some(v) = patch.anti_slump_mode {
            self.anti_slump_mode = v;
        }
        if let Some(v) = patch.enable_bash_compress {
            self.enable_bash_compress = v;
        }
        if let Some(v) = patch.targeted_verify {
            self.targeted_verify = v;
        }
        if let Some(v) = patch.trace_bundling {
            self.trace_bundling = v;
        }
        if let Some(v) = patch.proof_carrying_patch {
            self.proof_carrying_patch = v;
        }
        if let Some(v) = patch.receipt_facts {
            self.receipt_facts = v;
        }
        if let Some(v) = patch.soft_gate {
            self.soft_gate = v;
        }
        if let Some(v) = patch.agy_resident {
            self.agy_resident = v;
        }
        if let Some(v) = patch.agy_gateway {
            self.agy_gateway = v;
        }
        if let Some(v) = patch.compact_edit_ack {
            self.compact_edit_ack = v;
        }
        if let Some(v) = patch.object_object_hint {
            self.object_object_hint = v;
        }
        if let Some(v) = patch.numbered_experience {
            self.numbered_experience = v;
        }
        if let Some(v) = patch.text_pictures {
            self.text_pictures = v;
        }
        if let Some(v) = &patch.text_picture_models {
            self.text_picture_models = v.clone();
        }
        if let Some(v) = &patch.text_picture_styles {
            self.text_picture_styles = v.clone();
        }
        if let Some(v) = patch.program_pictures {
            self.program_pictures = v;
        }
        if let Some(v) = patch.handoff_pictures {
            self.handoff_pictures = v;
        }
        if let Some(v) = patch.enable_tier2_preflight {
            self.enable_tier2_preflight = v;
        }
        if let Some(v) = patch.image_ttl_turns {
            self.image_ttl_turns = v;
        }
        if let Some(v) = patch.handoff_soft_remind_percent {
            self.handoff_soft_remind_percent = v;
        }
        if let Some(v) = patch.handoff_force_percent {
            self.handoff_force_percent = v;
        }
        if let Some(v) = patch.tool_surface_mode {
            self.tool_surface_mode = v;
        }
    }
}

/// Partial feature flags patch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessFeaturesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_browser: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_web_search: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_chat_image_preview: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_turn_quota: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_prefetch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_subagents: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_rationale: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_rewind_squash: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_thinking_tail_strip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_silent_preflight: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_skeletal_handoff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_claude_in_turn_handoff")]
    pub enable_in_turn_handoff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_mistake_notes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_inline_notes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_anti_slump: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anti_slump_mode: Option<AntiSlumpMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_bash_compress: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_targeted_verify")]
    pub targeted_verify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_trace_bundling")]
    pub trace_bundling: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_proof_carrying_patch")]
    pub proof_carrying_patch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_receipt_facts")]
    pub receipt_facts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_soft_gate")]
    pub soft_gate: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_agy_resident")]
    pub agy_resident: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_agy_gateway")]
    pub agy_gateway: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_compact_edit_ack")]
    pub compact_edit_ack: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_object_object_hint")]
    pub object_object_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_numbered_experience")]
    pub numbered_experience: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_text_pictures")]
    pub text_pictures: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_picture_models: Option<BTreeSet<String>>,
    /// Takes the place of all styles that were chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_picture_styles: Option<BTreeMap<String, PictureStyle>>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_program_pictures")]
    pub program_pictures: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_pictures: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_tier2_preflight: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_ttl_turns: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_nullable_u8", skip_serializing_if = "Option::is_none")]
    pub handoff_soft_remind_percent: Option<Option<u8>>,
    #[serde(default, deserialize_with = "deserialize_nullable_u8", skip_serializing_if = "Option::is_none")]
    pub handoff_force_percent: Option<Option<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_surface_mode: Option<ToolSurfaceMode>,
}

fn deserialize_nullable_u8<'de, D>(deserializer: D) -> Result<Option<Option<u8>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<u8>::deserialize(deserializer)?))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Fails when a new switch is missing in `apply_patch`.
    #[test]
    fn every_bool_field_is_applied_by_patch() {
        // Debug prints every field, also those serde leaves out while they are off.
        let shown = format!("{:?}", HarnessFeatures::default());
        let names: Vec<&str> = shown
            .trim_start_matches("HarnessFeatures { ")
            .split(", ")
            .filter_map(|field| field.strip_suffix(": true").or_else(|| field.strip_suffix(": false")))
            .collect();
        assert!(names.len() >= 15, "found too few bool fields: {names:?}");
        for base in [HarnessFeatures::vanilla_classic(), HarnessFeatures::ultra_saver()] {
            let before = serde_json::to_value(&base).unwrap();
            for name in &names {
                let cur = before.get(*name).and_then(|v| v.as_bool()).unwrap_or(false);
                let patch: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({ *name: !cur })).unwrap();
                let mut f = base.clone();
                f.apply_patch(&patch);
                let after = serde_json::to_value(&f).unwrap();
                let now = after.get(*name).and_then(|v| v.as_bool()).unwrap_or(false);
                assert_eq!(now, !cur, "patch field {name} is not applied by apply_patch");
            }
        }
    }

    #[test]
    fn removed_features_are_ignored_in_settings_and_patches() {
        let obsolete = json!({
            "delta_read": true,
            "run_code_desc_v2": true,
            "failed_bash_fold": true,
            "compact_grep_view": true,
            "pytest_summary": true,
        });
        let baseline = HarnessFeatures::default();
        let mut settings = serde_json::to_value(&baseline).unwrap();
        settings.as_object_mut().unwrap().extend(obsolete.as_object().unwrap().clone());
        let loaded: HarnessFeatures = serde_json::from_value(settings).unwrap();
        assert_eq!(loaded, baseline);

        let mut patch = obsolete;
        patch["enable_prefetch"] = json!(!baseline.enable_prefetch);
        let loaded: HarnessFeaturesPatch = serde_json::from_value(patch).unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            json!({
                "enable_prefetch": !baseline.enable_prefetch,
            })
        );
    }

    #[test]
    fn the_switch_for_windows_inside_a_turn_is_read_by_its_old_name() {
        let old = "enable_claude_in_turn_handoff";
        let mut stored = serde_json::to_value(HarnessFeatures::default()).unwrap();
        let fields = stored.as_object_mut().unwrap();
        assert_eq!(fields.remove("enable_in_turn_handoff"), Some(json!(true)));
        fields.insert(old.into(), json!(false));
        let mut features: HarnessFeatures = serde_json::from_value(stored).unwrap();
        assert!(!features.enable_in_turn_handoff);
        assert!(serde_json::to_value(&features).unwrap().get(old).is_none(), "written by its new name only");
        features.apply_patch(&serde_json::from_value(json!({ old: true })).unwrap());
        assert!(features.enable_in_turn_handoff);
    }

    #[test]
    fn programs_as_pictures_are_off_until_chosen() {
        assert!(!HarnessFeatures::ultra_saver().program_pictures);
        assert!(!HarnessFeatures::balanced().program_pictures);
        let stored = serde_json::to_value(HarnessFeatures::default()).unwrap();
        assert!(stored.get("program_pictures").is_none(), "settings without it are read as off");
        let mut features: HarnessFeatures = serde_json::from_value(stored).unwrap();
        features.apply_patch(&serde_json::from_value(json!({"program_pictures": true})).unwrap());
        assert!(features.program_pictures);
    }

    #[test]
    fn handoff_pictures_are_independent_and_off_by_default() {
        let mut features = HarnessFeatures::default();
        assert!(!features.handoff_pictures);
        assert!(serde_json::to_value(&features).unwrap().get("handoff_pictures").is_none());
        features.apply_patch(
            &serde_json::from_value(json!({"handoff_pictures": true, "text_picture_models": ["gpt-6.3-astra"]}))
                .unwrap(),
        );
        assert!(features.sends_handoff_pictures_to("gpt-6.3-astra"));
        assert!(!features.sends_pictures_to("gpt-6.3-astra"));
        assert!(!features.sends_handoff_pictures_to("unsupported"));
    }

    #[test]
    fn only_the_chosen_models_get_pictures() {
        let mut stored = serde_json::to_value(HarnessFeatures::default()).unwrap();
        stored.as_object_mut().unwrap().remove("text_picture_models");
        let mut features: HarnessFeatures = serde_json::from_value(stored).unwrap();
        assert_eq!(features, HarnessFeatures::default(), "settings from before the choice of models");
        assert!(!features.sends_pictures_to("claude-opus-5-6"), "off by default");

        let patch = |value| serde_json::from_value::<HarnessFeaturesPatch>(value).unwrap();
        features.apply_patch(&patch(json!({"text_pictures": true})));
        for (model, gets) in [
            ("claude-opus-5-6", true),
            ("claude-opus-5-6[1m]", true),
            ("claude-sonnet-5-6-20261130", true),
            ("claude-opus-5", false),
            ("claude-haiku-5-5", false),
        ] {
            assert_eq!(features.sends_pictures_to(model), gets, "{model}");
        }

        features.apply_patch(&patch(json!({"text_picture_models": ["claude-haiku-5-5"]})));
        assert!(features.sends_pictures_to("claude-haiku-5-5-20260901"));
        assert!(!features.sends_pictures_to("claude-opus-5-6"));
        features.apply_patch(&patch(json!({"text_picture_models": []})));
        assert!(!features.sends_pictures_to("claude-haiku-5-5"));
    }

    #[test]
    fn a_model_can_have_a_picture_style_of_its_own() {
        let mut features = HarnessFeatures::default();
        let stored = serde_json::to_value(&features).unwrap();
        assert!(stored.get("text_picture_styles").is_none(), "settings without it are read as no choice");
        assert_eq!(features.picture_style("gpt-6.3-astra"), None);

        let patch = |value| serde_json::from_value::<HarnessFeaturesPatch>(value);
        let styles = json!({"text_picture_styles": {"gpt-6.3-astra": "roomy", "claude-opus-5-6": "compact"}});
        features.apply_patch(&patch(styles).unwrap());
        assert_eq!(features.picture_style("gpt-6.3-astra"), Some(PictureStyle::Roomy));
        assert_eq!(features.picture_style("claude-opus-5-6[1m]"), Some(PictureStyle::Compact));
        assert_eq!(features.picture_style("claude-sonnet-5-6"), None);
        features.apply_patch(&patch(json!({"text_picture_styles": {}})).unwrap());
        assert_eq!(features, HarnessFeatures::default());
        assert!(patch(json!({"text_picture_styles": {"claude-opus-5-6": "tiny"}})).is_err());
    }

    #[test]
    fn output_features_default_off_and_allow_explicit_toggle() {
        let default = HarnessFeatures::default();
        let mut legacy = serde_json::to_value(default).unwrap();
        legacy.as_object_mut().unwrap().remove("compact_edit_ack");
        legacy.as_object_mut().unwrap().remove("object_object_hint");
        let mut features: HarnessFeatures = serde_json::from_value(legacy).unwrap();
        assert!(!features.compact_edit_ack && !features.object_object_hint);
        let patch: HarnessFeaturesPatch = serde_json::from_value(json!({
            "enable_compact_edit_ack": true, "enable_object_object_hint": true,
        }))
        .unwrap();
        features.apply_patch(&patch);
        assert!(features.compact_edit_ack && features.object_object_hint);
        assert_eq!(
            serde_json::from_value::<HarnessFeatures>(serde_json::to_value(&features).unwrap()).unwrap(),
            features
        );
        let vanilla = HarnessFeatures::vanilla_classic();
        assert!(!vanilla.compact_edit_ack && !vanilla.object_object_hint);
    }

    #[test]
    fn patch_and_presets_handle_agy_resident_default_true() {
        assert!(HarnessFeatures::default().agy_resident);
        assert!(HarnessFeatures::ultra_saver().agy_resident);
        assert!(HarnessFeatures::balanced().agy_resident);
        assert!(!HarnessFeatures::vanilla_classic().agy_resident);
        let patch: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({"agy_resident": false})).unwrap();
        let mut f = HarnessFeatures::default();
        f.apply_patch(&patch);
        assert!(!f.agy_resident);
        // An explicit off must round-trip.
        let back: HarnessFeatures = serde_json::from_value(serde_json::to_value(&f).unwrap()).unwrap();
        assert!(!back.agy_resident);
        let alias: HarnessFeaturesPatch =
            serde_json::from_value(serde_json::json!({"enable_agy_resident": true})).unwrap();
        assert_eq!(alias.agy_resident, Some(true));
    }

    #[test]
    fn patch_and_presets_handle_agy_gateway_default_false_and_backward_compat() {
        assert!(!HarnessFeatures::default().agy_gateway);
        assert!(!HarnessFeatures::ultra_saver().agy_gateway);
        assert!(!HarnessFeatures::balanced().agy_gateway);
        assert!(!HarnessFeatures::vanilla_classic().agy_gateway);

        // skip_serializing_if omits agy_gateway when false, preserving preset JSON compat
        let default_json = serde_json::to_value(HarnessFeatures::default()).unwrap();
        assert!(default_json.get("agy_gateway").is_none());
        let roundtrip: HarnessFeatures = serde_json::from_value(default_json.clone()).unwrap();
        assert!(!roundtrip.agy_gateway);

        // alias enable_agy_gateway works on both full struct and patch
        let mut aliased_json = default_json;
        aliased_json["enable_agy_gateway"] = serde_json::json!(true);
        let from_alias: HarnessFeatures = serde_json::from_value(aliased_json).unwrap();
        assert!(from_alias.agy_gateway);

        let patch: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({"agy_gateway": true})).unwrap();
        let mut f = HarnessFeatures::default();
        f.apply_patch(&patch);
        assert!(f.agy_gateway);
        let serialized_true = serde_json::to_value(&f).unwrap();
        assert_eq!(serialized_true.get("agy_gateway"), Some(&serde_json::json!(true)));

        let alias_patch: HarnessFeaturesPatch =
            serde_json::from_value(serde_json::json!({"enable_agy_gateway": true})).unwrap();
        assert_eq!(alias_patch.agy_gateway, Some(true));
    }
}
