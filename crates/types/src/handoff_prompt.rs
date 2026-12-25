//! Fixed text of the prompt that opens a fresh context window.
//!
//! `handoff_prompt.json` is the only copy. The live prompt, the offline replay, the tests and
//! `scripts/bench/continuation-eval.mjs` all read it, so a new wording cannot leave one of them behind.

use serde::Deserialize;
use std::sync::LazyLock;

/// The introduction and the section labels in prompt order. A label includes its line breaks.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffPrompt {
    pub intro: String,
    pub request: String,
    pub tower: String,
    pub ledger: String,
    pub anchors: String,
    pub actions: String,
    /// Only a resumed subagent has this section.
    pub resume_history: String,
}

pub static HANDOFF_PROMPT: LazyLock<HandoffPrompt> =
    LazyLock::new(|| serde_json::from_str(include_str!("handoff_prompt.json")).expect("bundled handoff_prompt.json"));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_label_opens_its_own_paragraph() {
        let text = &*HANDOFF_PROMPT;
        assert!(text.intro.starts_with("[Harness context handoff: continue the current task]\n"));
        for label in [&text.request, &text.tower, &text.ledger, &text.anchors, &text.actions, &text.resume_history] {
            assert!(label.starts_with("\n\n") && label.ends_with(":\n"), "{label:?}");
        }
    }
}
