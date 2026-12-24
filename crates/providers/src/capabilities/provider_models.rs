//! The models of a configured provider: what it reports, what the user overrides, and names that only differ in the level.

use std::collections::BTreeMap;

use harness_types::{ProviderId, ThinkingLevel};

use super::builtin::default_entry_for_kind;
use super::claude_models::CLAUDE_KNOWN_AVAILABLE;
use super::entry::{DynamicModelCapabilities, ModelCapabilityOverride, ModelCapabilitySource};
use super::levels::{dedupe_sorted_levels, default_thinking_for, should_fold_variants, split_effort_variant};
use super::CapabilityTable;

impl CapabilityTable {
    /// 返回指定供应商登记的线上传输模型列表（AGY 会展开变体；Claude 排除仅补充的已知模型）。
    pub fn provider_wire_models(&self, provider_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        for entry in self.entries.iter().filter(|e| e.provider_id.as_str() == provider_id) {
            if provider_id == "claude-bridge" && CLAUDE_KNOWN_AVAILABLE.contains(&entry.model_id.as_str()) {
                continue;
            }
            if provider_id == "agy" && entry.model_id == "gemini-4-carbon" {
                continue;
            }
            if provider_id == "deepseek"
                && matches!(entry.model_id.as_str(), "ds4.1f" | "ds4.1-flash" | "deepseek-chat" | "deepseek-reasoner")
            {
                continue;
            }
            if !entry.effort_variants.is_empty() {
                for wire in entry.effort_variants.values() {
                    if !out.contains(wire) {
                        out.push(wire.clone());
                    }
                }
            } else if !out.contains(&entry.model_id) {
                out.push(entry.model_id.clone());
            }
        }
        out
    }

    /// 折叠并合并供应商的模型列表与动态拉取能力（`Dynamic` 层覆盖 `Builtin`）。
    /// Fold `-off/-low/-medium/-high/-xhigh` variants and merge dynamic provider discovery data.
    pub fn register_or_fold_provider_models(
        &mut self,
        provider_id: &str,
        provider_kind: &str,
        models: &[String],
        dynamic_caps: &BTreeMap<String, DynamicModelCapabilities>,
        channel_ttl_override: Option<u64>,
    ) {
        #[derive(Default)]
        struct Grouped {
            variants: BTreeMap<ThinkingLevel, String>,
            raw_ids: Vec<String>,
        }
        let mut candidate_groups: BTreeMap<String, Grouped> = BTreeMap::new();
        let mut plain_ids: Vec<String> = Vec::new();
        for raw in models {
            if raw.trim().is_empty() {
                continue;
            }
            if let Some((base, level)) = split_effort_variant(raw) {
                let g = candidate_groups.entry(base.to_owned()).or_default();
                g.variants.insert(level, raw.clone());
                g.raw_ids.push(raw.clone());
            } else if !plain_ids.contains(raw) {
                plain_ids.push(raw.clone());
            }
        }
        for raw in dynamic_caps.keys() {
            if raw.trim().is_empty() {
                continue;
            }
            if let Some((base, level)) = split_effort_variant(raw) {
                let g = candidate_groups.entry(base.to_owned()).or_default();
                g.variants.entry(level).or_insert_with(|| raw.clone());
                if !g.raw_ids.contains(raw) {
                    g.raw_ids.push(raw.clone());
                }
            } else if !plain_ids.contains(raw) {
                plain_ids.push(raw.clone());
            }
        }
        let mut grouped: BTreeMap<String, Grouped> = BTreeMap::new();
        for id in plain_ids {
            grouped.entry(id.clone()).or_default().raw_ids.push(id);
        }
        for (base, g) in candidate_groups {
            if should_fold_variants(provider_kind, &g.variants) {
                let target = grouped.entry(base).or_default();
                target.variants.extend(g.variants);
                for raw in g.raw_ids {
                    if !target.raw_ids.contains(&raw) {
                        target.raw_ids.push(raw);
                    }
                }
            } else {
                for raw in g.raw_ids {
                    grouped.entry(raw.clone()).or_default().raw_ids.push(raw);
                }
            }
        }

        for (base_id, group) in grouped {
            // 优先查找已有的同 provider/model，否则按协议族克隆默认模板或新建动态条目
            let mut output_defaulted = false;
            let mut entry = if let Some(existing) =
                self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == base_id).cloned()
            {
                output_defaulted = self.output_defaults.defaulted.contains(&(provider_id.to_owned(), base_id.clone()));
                existing
            } else if let Some(template) = self.resolve(provider_id, provider_kind, &base_id).cloned() {
                let mut cloned = template;
                cloned.provider_id = ProviderId::new(provider_id);
                cloned.model_id = base_id.clone();
                cloned.alias = format!("{provider_id}/{base_id}");
                cloned.source = ModelCapabilitySource::Builtin;
                // Metadata can be inherited across providers; advertised wire IDs cannot.
                cloned.effort_variants.clear();
                cloned.variant_context_windows.clear();
                cloned
            } else {
                output_defaulted = true;
                default_entry_for_kind(
                    provider_id,
                    provider_kind,
                    &base_id,
                    channel_ttl_override,
                    self.default_max_output_tokens(),
                )
            };

            // 合并变体折叠结果
            if !group.variants.is_empty() {
                // 若动态发现了变体，以发现到的变体集合为准（但保留已有的非空扩展信息）
                let mut levels = dedupe_sorted_levels(group.variants.keys().copied());
                if levels.is_empty() {
                    levels = entry.supported_thinking_levels.clone();
                }
                entry.effort_variants = group.variants.clone();
                entry.supported_thinking_levels = levels;
                entry.default_thinking = default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
            }

            for wire in entry.effort_variants.values() {
                if let Some(window) = dynamic_caps.get(wire).and_then(|cap| cap.context_window).filter(|&n| n > 0) {
                    entry.variant_context_windows.insert(wire.clone(), window);
                }
            }

            // 查找针对 base_id 或任一原始变体 ID 的动态元数据
            let dyn_patch = dynamic_caps
                .get(&base_id)
                .cloned()
                .or_else(|| group.raw_ids.iter().find_map(|r| dynamic_caps.get(r).cloned()));
            if let Some(patch) = dyn_patch {
                let mut touched = false;
                if let Some(name) = patch.display_name.filter(|s| !s.trim().is_empty()) {
                    entry.display_name = name;
                    touched = true;
                }
                if let Some(cw) = patch.context_window.filter(|&w| w > 0) {
                    entry.context_window = cw;
                    touched = true;
                }
                if let Some(mot) = patch.max_output_tokens.filter(|&m| m > 0) {
                    entry.max_output_tokens = mot;
                    output_defaulted = false;
                    touched = true;
                }
                if let Some(levels) = patch.supported_thinking_levels.filter(|l| !l.is_empty()) {
                    let levels = entry.routable_levels(levels);
                    if !levels.is_empty() {
                        entry.supported_thinking_levels = levels;
                    }
                    entry.default_thinking =
                        default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
                    touched = true;
                }
                if let Some(dt) = patch.default_thinking {
                    if entry.supported_thinking_levels.contains(&dt) {
                        entry.default_thinking = dt;
                    }
                    touched = true;
                }
                if let Some(vis) = patch.supports_vision {
                    entry.capabilities.supports_vision = vis;
                    touched = true;
                }
                if let Some(prices) = patch.prices.filter(|p| p.valid()) {
                    entry.prices = Some(prices);
                    touched = true;
                }
                if let Some(ttl) = patch.default_cache_ttl_secs {
                    entry.capabilities.cache_ttl_secs = ttl;
                    touched = true;
                }
                if touched && entry.source == ModelCapabilitySource::Builtin {
                    entry.source = ModelCapabilitySource::Dynamic;
                }
            } else if self.entries.iter().all(|e| !(e.provider_id.as_str() == provider_id && e.model_id == base_id)) {
                entry.source = ModelCapabilitySource::Dynamic;
            }

            if let Some(ttl) = channel_ttl_override {
                entry.capabilities.cache_ttl_secs = ttl;
            }
            let key = (provider_id.to_owned(), entry.model_id.clone());
            if output_defaulted {
                self.output_defaults.defaulted.insert(key);
            } else {
                self.output_defaults.defaulted.remove(&key);
            }
            self.register(entry);
        }
    }

    /// 应用本地覆盖（优先级最高：Override > Dynamic > Builtin）。
    pub fn apply_override(
        &mut self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        patch: &ModelCapabilityOverride,
    ) {
        let base_id = self.get(provider_id, model_id).map_or_else(|| model_id.to_owned(), |e| e.model_id.clone());
        let base_id = base_id.as_str();
        let mut output_defaulted =
            self.output_defaults.defaulted.contains(&(provider_id.to_owned(), base_id.to_owned()));
        let mut entry = if let Some(existing) =
            self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == base_id).cloned()
        {
            existing
        } else if let Some(template) = self.resolve(provider_id, provider_kind, base_id).cloned() {
            let mut cloned = template;
            cloned.provider_id = ProviderId::new(provider_id);
            cloned.model_id = base_id.to_owned();
            cloned.alias = format!("{provider_id}/{base_id}");
            cloned.effort_variants.clear();
            cloned.variant_context_windows.clear();
            cloned
        } else {
            output_defaulted = true;
            default_entry_for_kind(provider_id, provider_kind, base_id, None, self.default_max_output_tokens())
        };

        if let Some(name) = patch.display_name.as_ref().filter(|s| !s.trim().is_empty()) {
            entry.display_name = name.clone();
        }
        if let Some(cw) = patch.context_window.filter(|&w| w > 0) {
            entry.context_window = cw;
            for wire in entry.effort_variants.values() {
                entry.variant_context_windows.insert(wire.clone(), cw);
            }
        }
        if let Some(mot) = patch.max_output_tokens.filter(|&m| m > 0) {
            entry.max_output_tokens = mot;
            output_defaulted = false;
        }
        if let Some(levels) = patch.supported_thinking_levels.as_ref().filter(|l| !l.is_empty()) {
            let levels = entry.routable_levels(levels.iter().copied());
            if !levels.is_empty() {
                entry.supported_thinking_levels = levels;
            }
            entry.default_thinking = default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
        }
        if let Some(dt) = patch.default_thinking.filter(|dt| entry.supported_thinking_levels.contains(dt)) {
            entry.default_thinking = dt;
        }
        if let Some(vis) = patch.supports_vision {
            entry.capabilities.supports_vision = vis;
        }
        if let Some(prices) = patch.prices.as_ref().filter(|p| p.valid()) {
            entry.prices = Some(prices.clone());
        }
        if let Some(ttl) = patch.default_cache_ttl_secs {
            entry.capabilities.cache_ttl_secs = ttl;
        }
        entry.source = ModelCapabilitySource::Override;
        let key = (provider_id.to_owned(), entry.model_id.clone());
        if output_defaulted {
            self.output_defaults.defaulted.insert(key);
        } else {
            self.output_defaults.defaulted.remove(&key);
        }
        self.register(entry);
    }
}
