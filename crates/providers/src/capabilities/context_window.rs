//! The model name and the context window that go out with a request.

use harness_types::ThinkingLevel;

use super::entry::ModelCapabilitySource;
use super::levels::split_effort_variant;
use super::CapabilityTable;

/// The window of an AGY model as long as nobody knows better.
pub(super) const AGY_CONTEXT_WINDOW: u64 = 256_000;

impl CapabilityTable {
    /// The name that goes out for a model at this level.
    pub fn expand_model(
        &self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        thinking: ThinkingLevel,
    ) -> String {
        if let Some(entry) = self.get(provider_id, model_id) {
            if !entry.effort_variants.is_empty() {
                // For non-AGY providers, old selections that already name a wire model
                // retain that exact ID. AGY has historically used the requested effort.
                if provider_kind != "agy" && entry.effort_variants.values().any(|id| id == model_id) {
                    return model_id.to_owned();
                }
                return entry
                    .effort_variants
                    .get(&thinking)
                    .or_else(|| match thinking {
                        ThinkingLevel::Max => [
                            ThinkingLevel::XHigh,
                            ThinkingLevel::High,
                            ThinkingLevel::Medium,
                            ThinkingLevel::Low,
                            ThinkingLevel::Off,
                        ]
                        .iter()
                        .find_map(|level| entry.effort_variants.get(level)),
                        ThinkingLevel::XHigh => entry.effort_variants.get(&ThinkingLevel::Max),
                        _ => None,
                    })
                    .or_else(|| entry.effort_variants.get(&entry.default_thinking))
                    .or_else(|| entry.effort_variants.values().next())
                    .expect("non-empty variants")
                    .clone();
            }
            if matches!(provider_kind, "claude" | "claude-bridge") {
                return entry.model_id.clone();
            }
        } else if matches!(provider_kind, "claude" | "claude-bridge") {
            return self.normalize_claude_model(model_id);
        }
        model_id.to_owned()
    }

    /// Retain the old AGY per-wire capacity setting without changing sibling variants.
    pub fn apply_wire_context_window(&mut self, provider: &str, wire: &str, window: u64) {
        if window == 0 {
            return;
        }
        if let Some(mut entry) = self.get(provider, wire).cloned() {
            if entry.model_id == wire {
                entry.context_window = window;
            } else {
                entry.variant_context_windows.insert(wire.to_owned(), window);
            }
            entry.source = ModelCapabilitySource::Override;
            self.register(entry);
        }
    }

    /// The window known for this very name, else that of the model.
    pub fn context_window_for(&self, provider_id: &str, provider_kind: &str, model_id: &str) -> Option<u64> {
        let entry = self.resolve(provider_id, provider_kind, model_id)?;
        if let Some(&vw) = entry.variant_context_windows.get(model_id) {
            return Some(vw);
        }
        if provider_kind == "agy" && entry.effort_variants.values().any(|wire| wire == model_id) {
            return Some(AGY_CONTEXT_WINDOW);
        }
        (entry.context_window > 0).then_some(entry.context_window)
    }

    /// The window of an AGY wire name. A level that nobody measured has the general one, not that of its siblings.
    pub fn agy_wire_context_window(&self, wire_model: &str) -> u64 {
        let Some(entry) = self.get("agy", wire_model) else {
            return AGY_CONTEXT_WINDOW;
        };
        match entry.variant_context_windows.get(wire_model) {
            Some(&window) => window,
            None if split_effort_variant(wire_model).is_none() => entry.context_window,
            None => AGY_CONTEXT_WINDOW,
        }
    }
}
