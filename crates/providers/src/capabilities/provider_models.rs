//! The models of a configured provider: what it reports, what the user overrides, and names that only differ in the
//! level.

use std::collections::BTreeMap;

use harness_types::{ProviderId, ThinkingLevel};

use super::builtin::default_entry_for_kind;
use super::claude_models::CLAUDE_KNOWN_AVAILABLE;
use super::entry::{ModelCapabilityEntry, ModelCapabilityPatch, ModelCapabilitySource};
use super::levels::{dedupe_sorted_levels, default_thinking_for, should_fold_variants, split_effort_variant};
use super::CapabilityTable;

/// Names of a provider that belong to one model.
#[derive(Default)]
struct Group {
    /// The wire name of each level, when the levels have names of their own.
    variants: BTreeMap<ThinkingLevel, String>,
    names: Vec<String>,
}

impl Group {
    fn add(&mut self, name: &str) {
        if !self.names.iter().any(|known| known == name) {
            self.names.push(name.to_owned());
        }
    }
}

/// Puts `x-low` and `x-high` together as levels of `x`, if this provider names its levels like that.
fn group_by_model(
    provider_kind: &str,
    models: &[String],
    reported: &BTreeMap<String, ModelCapabilityPatch>,
) -> BTreeMap<String, Group> {
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let mut candidates: BTreeMap<&str, Group> = BTreeMap::new();
    for name in models.iter().chain(reported.keys()).filter(|name| !name.trim().is_empty()) {
        let Some((model, level)) = split_effort_variant(name) else {
            groups.entry(name.clone()).or_default().add(name);
            continue;
        };
        let group = candidates.entry(model).or_default();
        group.add(name);
        group.variants.insert(level, name.clone());
    }
    for (model, candidate) in candidates {
        if should_fold_variants(provider_kind, &candidate.variants) {
            let group = groups.entry(model.to_owned()).or_default();
            candidate.names.iter().for_each(|name| group.add(name));
            group.variants.extend(candidate.variants);
        } else {
            for name in candidate.names {
                groups.entry(name.clone()).or_default().add(&name);
            }
        }
    }
    groups
}

/// An entry before it goes into the table.
struct Draft {
    entry: ModelCapabilityEntry,
    /// The output limit is only the general default, which the user can change later.
    output_defaulted: bool,
}

impl Draft {
    /// The provider offers these levels, each under a name of its own.
    fn take_variants(
        &mut self,
        variants: &BTreeMap<ThinkingLevel, String>,
        reported: &BTreeMap<String, ModelCapabilityPatch>,
    ) {
        let entry = &mut self.entry;
        if !variants.is_empty() {
            entry.effort_variants = variants.clone();
            entry.supported_thinking_levels = dedupe_sorted_levels(variants.keys().copied());
            entry.default_thinking = default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
        }
        for wire in entry.effort_variants.values() {
            if let Some(window) = reported.get(wire).and_then(|patch| patch.context_window).filter(|&n| n > 0) {
                entry.variant_context_windows.insert(wire.clone(), window);
            }
        }
    }

    fn apply(&mut self, patch: ModelCapabilityPatch) {
        let entry = &mut self.entry;
        if let Some(name) = patch.display_name {
            entry.display_name = name;
        }
        if let Some(window) = patch.context_window {
            entry.context_window = window;
        }
        if let Some(limit) = patch.max_output_tokens {
            entry.max_output_tokens = limit;
            self.output_defaulted = false;
        }
        if let Some(levels) = patch.supported_thinking_levels {
            let levels = entry.routable_levels(levels);
            if !levels.is_empty() {
                entry.supported_thinking_levels = levels;
            }
            entry.default_thinking = default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
        }
        if let Some(level) = patch.default_thinking.filter(|level| entry.supported_thinking_levels.contains(level)) {
            entry.default_thinking = level;
        }
        if let Some(vision) = patch.supports_vision {
            entry.capabilities.supports_vision = vision;
        }
        if let Some(prices) = patch.prices {
            entry.prices = Some(prices);
        }
        if let Some(ttl) = patch.default_cache_ttl_secs {
            entry.capabilities.cache_ttl_secs = ttl;
        }
    }
}

impl CapabilityTable {
    /// All names on the wire of a provider: one per level where levels have names, and without the Claude models that
    /// are only known to work.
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

    fn own_entry(&self, provider_id: &str, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == model_id)
    }

    /// What a new entry starts from: the one that is there, else what is known about the same model at
    /// another provider, else the defaults of the protocol.
    fn draft(&self, provider_id: &str, provider_kind: &str, model_id: &str, ttl: Option<u64>) -> Draft {
        if let Some(entry) = self.own_entry(provider_id, model_id) {
            let output_defaulted =
                self.output_defaults.defaulted.contains(&(provider_id.to_owned(), model_id.to_owned()));
            return Draft { entry: entry.clone(), output_defaulted };
        }
        let Some(known) = self.resolve(provider_id, provider_kind, model_id) else {
            let limit = self.default_max_output_tokens();
            let entry = default_entry_for_kind(provider_id, provider_kind, model_id, ttl, limit);
            return Draft { entry, output_defaulted: true };
        };
        let entry = ModelCapabilityEntry {
            provider_id: ProviderId::new(provider_id),
            model_id: model_id.to_owned(),
            alias: format!("{provider_id}/{model_id}"),
            source: ModelCapabilitySource::Builtin,
            // What is known about a model holds at every provider, the names on the wire do not.
            effort_variants: BTreeMap::new(),
            variant_context_windows: BTreeMap::new(),
            ..known.clone()
        };
        Draft { entry, output_defaulted: false }
    }

    fn put(&mut self, Draft { entry, output_defaulted }: Draft) {
        let key = (entry.provider_id.as_str().to_owned(), entry.model_id.clone());
        if output_defaulted {
            self.output_defaults.defaulted.insert(key);
        } else {
            self.output_defaults.defaulted.remove(&key);
        }
        self.register(entry);
    }

    /// Adds the models of a provider, with what it reported about them. Names that only differ in the
    /// level become one model.
    pub fn register_or_fold_provider_models(
        &mut self,
        provider_id: &str,
        provider_kind: &str,
        models: &[String],
        dynamic_caps: &BTreeMap<String, ModelCapabilityPatch>,
        channel_ttl_override: Option<u64>,
    ) {
        for (model_id, group) in group_by_model(provider_kind, models, dynamic_caps) {
            let is_new = self.own_entry(provider_id, &model_id).is_none();
            let mut draft = self.draft(provider_id, provider_kind, &model_id, channel_ttl_override);
            draft.take_variants(&group.variants, dynamic_caps);
            let reported = std::iter::once(&model_id).chain(&group.names).find_map(|name| dynamic_caps.get(name));
            match reported.map(ModelCapabilityPatch::meaningful) {
                Some(patch) => {
                    let says_something = patch != ModelCapabilityPatch::default();
                    if says_something && draft.entry.source == ModelCapabilitySource::Builtin {
                        draft.entry.source = ModelCapabilitySource::Dynamic;
                    }
                    draft.apply(patch);
                }
                None if is_new => draft.entry.source = ModelCapabilitySource::Dynamic,
                None => {}
            }
            if let Some(ttl) = channel_ttl_override {
                draft.entry.capabilities.cache_ttl_secs = ttl;
            }
            self.put(draft);
        }
    }

    /// What the user sets wins over everything that is known or reported.
    pub fn apply_override(
        &mut self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        patch: &ModelCapabilityPatch,
    ) {
        let model_id = self.get(provider_id, model_id).map_or_else(|| model_id.to_owned(), |e| e.model_id.clone());
        let mut draft = self.draft(provider_id, provider_kind, &model_id, None);
        let patch = patch.meaningful();
        if let Some(window) = patch.context_window {
            let wires = draft.entry.effort_variants.values().cloned();
            draft.entry.variant_context_windows.extend(wires.map(|wire| (wire, window)));
        }
        draft.apply(patch);
        draft.entry.source = ModelCapabilitySource::Override;
        self.put(draft);
    }
}
