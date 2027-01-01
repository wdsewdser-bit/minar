//! Offline text token counts with explicit provenance. These do not count API
//! message framing, native tool schema transforms, images, or provider-added
//! tokens. A provider receipt always takes precedence over these estimates.

use sentencepiece_rs::SentencePieceProcessor;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    /// Model family has a mapping in OpenAI's published tiktoken model table.
    OpenAiMapped,
    /// Public o200k encoding, but no verified model-to-encoding mapping.
    OpenAiProxy,
    /// The model is listed in Google's official local tokenizer mapping.
    Gemma3Mapped,
    /// Public Gemma 3 tokenizer, but the Gemini model mapping is unverified.
    Gemma3Proxy,
    /// Unofficial ctok reconstruction, never a provider-exact token count.
    ClaudeReconstructed,
    /// Character heuristic; no accurate public offline tokenizer is available.
    Heuristic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenEstimate {
    pub count: u64,
    pub source: TokenSource,
}

/// Normalize provider-qualified model IDs without interpreting arbitrary suffixes
/// as a certified model mapping.
fn base_model(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

fn gemma3_mapped(model: &str) -> bool {
    // Source: Google python-genai's _local_tokenizer_loader.py. Gemma4 entries
    // are explicitly excluded because they use a different processor.
    matches!(
        model,
        "gemini-2.5-pro"
            | "gemini-2.5-flash"
            | "gemini-2.5-flash-lite"
            | "gemini-2.0-flash"
            | "gemini-2.0-flash-lite"
            | "gemini-2.5-pro-preview-06-05"
            | "gemini-2.5-pro-preview-05-06"
            | "gemini-2.5-pro-exp-03-25"
            | "gemini-live-2.5-flash"
            | "gemini-2.5-flash-preview-05-20"
            | "gemini-2.5-flash-preview-04-17"
            | "gemini-2.5-flash-lite-preview-06-17"
            | "gemini-2.0-flash-001"
            | "gemini-2.0-flash-lite-001"
            | "gemini-3-pro-preview"
            | "gemini-3-flash-preview"
    )
}

/// Map the known Claude registry releases to the ctok reconstruction families.
/// Anthropic does not publish a current vocabulary; do not infer future models.
fn claude_version(model: &str) -> Option<&'static str> {
    match model {
        "claude-opus-4-6" | "claude-sonnet-4-6" | "claude-haiku-4-5" => Some("3.0"),
        "claude-opus-4-7" => Some("4.7"),
        "claude-opus-4-8" | "claude-opus-5" | "claude-opus-5-5" | "claude-opus-5-6" | "claude-sonnet-5"
        | "claude-sonnet-5-5" | "claude-sonnet-5-6" | "claude-haiku-5-5" | "claude-fable-5" | "claude-fable-5-1"
        | "claude-fable-5-2" => Some("4.8"),
        _ => None,
    }
}

fn claude_text_count(version: &str, text: &str) -> Option<u64> {
    let framed = ctok_rs::token_count(text, version).ok()?;
    // ctok returns a single user message, including framing even for "".
    // Our API counts raw text, including when invoked once per content block.
    let frame = ctok_rs::token_count("", version).ok()?;
    Some(framed.saturating_sub(frame) as u64)
}

/// Local message framing allowance; Claude's reconstructed empty-message frame
/// is applied once, not once per block. This is still a prompt estimate.
pub fn message_frame_tokens(model: &str) -> u64 {
    claude_version(base_model(model)).and_then(|version| ctok_rs::token_count("", version).ok()).map_or(4, |n| n as u64)
}

fn gemma3_count(text: &str) -> Option<u64> {
    const MODEL: &[u8] = include_bytes!("../assets/tokenizers/gemma3_cleaned_262144_v2.spiece.model");
    static TOKENIZER: OnceLock<Option<SentencePieceProcessor>> = OnceLock::new();
    let tokenizer = TOKENIZER.get_or_init(|| SentencePieceProcessor::from_serialized_model(MODEL).ok()).as_ref()?;
    tokenizer.encode_to_ids(text).ok().map(|ids| ids.len() as u64)
}

/// Local text count. Model mapping is explicit, and unknown GPT-6/Astra or
/// Gemini releases never receive the same label as officially mapped models.
/// Claude's legacy official tokenizer is inaccurate for Claude 3+; known
/// families use a separately labelled, empirically tested unofficial ctok
/// reconstruction. Provider usage or count_tokens remains authoritative.
pub fn estimate_text_tokens(model: &str, text: &str) -> TokenEstimate {
    let model = base_model(model);
    let result = |count, source| TokenEstimate { count, source };
    let heuristic = || result(crate::estimate_tokens(text), TokenSource::Heuristic);
    if let Some(version) = claude_version(model) {
        return claude_text_count(version, text)
            .map_or_else(heuristic, |count| result(count, TokenSource::ClaudeReconstructed));
    }

    // Sources: https://github.com/openai/tiktoken/blob/main/tiktoken/model.py
    // and tiktoken-rs's bundled public encoding data. encode_ordinary treats
    // arbitrary text as text, including strings resembling special tokens.
    if model == "gpt-4o"
        || model.starts_with("gpt-4o-")
        || model == "gpt-4.1"
        || model.starts_with("gpt-4.1-")
        || model.starts_with("gpt-4.5-")
        || model.starts_with("gpt-5")
        || model == "o1"
        || model.starts_with("o1-")
        || model == "o3"
        || model.starts_with("o3-")
        || model == "o4-mini"
        || model.starts_with("o4-mini-")
        || model.starts_with("chatgpt-4o-")
    {
        return result(
            tiktoken_rs::o200k_base_singleton().encode_ordinary(text).len() as u64,
            TokenSource::OpenAiMapped,
        );
    }
    if model == "gpt-4"
        || model.starts_with("gpt-4-")
        || model == "gpt-3.5-turbo"
        || model.starts_with("gpt-3.5-turbo-")
        || model == "text-embedding-ada-002"
        || model == "text-embedding-3-small"
        || model == "text-embedding-3-large"
    {
        return result(
            tiktoken_rs::cl100k_base_singleton().encode_ordinary(text).len() as u64,
            TokenSource::OpenAiMapped,
        );
    }
    if model.starts_with("gpt-oss-") {
        return result(
            tiktoken_rs::o200k_harmony_singleton().encode_ordinary(text).len() as u64,
            TokenSource::OpenAiMapped,
        );
    }
    if model.starts_with("gpt-") || model.starts_with("codex-") {
        return result(
            tiktoken_rs::o200k_base_singleton().encode_ordinary(text).len() as u64,
            TokenSource::OpenAiProxy,
        );
    }
    if gemma3_mapped(model) {
        return gemma3_count(text).map_or_else(heuristic, |count| result(count, TokenSource::Gemma3Mapped));
    }
    // Only closely related versions may use Gemma 3 as a clearly labelled
    // proxy. Gemini 3.1/3.5 are known to use a different tokenizer; Gemini 4
    // variants have no public local mapping. Do not silently apply Gemma 3.
    if model.starts_with("gemini-2.0-")
        || model.starts_with("gemini-2.5-")
        || model == "gemma-3"
        || model.starts_with("gemma-3-")
    {
        return gemma3_count(text).map_or_else(heuristic, |count| result(count, TokenSource::Gemma3Proxy));
    }
    heuristic()
}

/// Estimate a visible message block using the local text tokenizer, while
/// retaining the legacy (conservative) image and block framing estimates. Reasoning
/// signatures remain estimates, not provider-confirmed token counts.
pub fn estimate_block_tokens_for_model(model: &str, block: &harness_types::message::Block) -> u64 {
    use harness_types::message::Block;
    let count = |text: &str| estimate_text_tokens(model, text).count;
    match block {
        Block::Text { text } => count(text),
        Block::Reasoning { text, signature } => count(text) + signature.as_deref().map(count).unwrap_or(0),
        Block::ToolUse { name, input, rationale, .. } => {
            count(name) + count(&input.to_string()) + rationale.as_deref().map(count).unwrap_or(0) + 8
        }
        Block::ToolResult { content, images, .. } => {
            count(content) + 6 + images.iter().map(|i| 1000 + (i.blob.bytes / 1024).min(600)).sum::<u64>()
        }
        Block::Image { blob, alt_text } => {
            1000 + (blob.bytes / 1024).min(600) + alt_text.as_deref().map(count).unwrap_or(0)
        }
        Block::PrefetchedContext { slices } => {
            slices.iter().map(|s| count(&s.path) + count(&s.verbatim_lines) + count(&s.reason) + 8).sum()
        }
        Block::SystemSquash { summary, .. } => count(summary) + 8,
        Block::HarnessNote { source, text } => count(source) + count(text) + 8,
    }
}

/// Local message-body estimate. The message framing allowance is not a
/// substitute for an API prompt serialization or actual usage receipt.
pub fn estimate_message_tokens_for_model(model: &str, message: &harness_types::message::Message) -> u64 {
    message_frame_tokens(model)
        + message.blocks.iter().map(|block| estimate_block_tokens_for_model(model, block)).sum::<u64>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_published_encodings_are_used_without_network() {
        let text = "antidisestablishmentarianism";
        assert_eq!(
            estimate_text_tokens("openai/gpt-4o", text),
            TokenEstimate { count: 6, source: TokenSource::OpenAiMapped }
        );
        assert_eq!(estimate_text_tokens("openai/gpt-4", "hello world").count, 2);
        let unknown = estimate_text_tokens("chatgpt/gpt-6.3-astra", text);
        assert_eq!(unknown.source, TokenSource::OpenAiProxy);
        assert_eq!(unknown.count, 6);
        assert_eq!(estimate_text_tokens("gpt-6.2-astra", text).source, TokenSource::OpenAiProxy);
        assert_eq!(estimate_text_tokens("gpt-6.2-sol", text).source, TokenSource::OpenAiProxy);
        assert!(estimate_text_tokens("gpt-5", "<|endoftext|>").count > 1);
    }

    #[test]
    fn google_official_vocab_is_local_and_mapping_is_explicit() {
        let known = estimate_text_tokens("google/gemini-2.5-pro", "What is your name?");
        assert_eq!(known, TokenEstimate { count: 5, source: TokenSource::Gemma3Mapped });
        for model in ["gemini-4-hydrogen", "agy/gemini-4-carbon", "gemini-4-neon", "gemini-4-argon-high"] {
            assert_eq!(estimate_text_tokens(model, "What is your name?").source, TokenSource::Heuristic);
        }
        assert_eq!(estimate_text_tokens("gemini-3.5-flash", "What is your name?").source, TokenSource::Heuristic);
    }

    #[test]
    fn unknown_models_never_claim_a_tokenizer_mapping() {
        for model in ["claude-opus-99-9", "anthropic/unknown-claude", "other-model"] {
            let estimate = estimate_text_tokens(model, "hello world");
            assert_eq!(estimate.source, TokenSource::Heuristic);
            assert_eq!(estimate.count, crate::estimate_tokens("hello world"));
        }
    }

    #[test]
    fn blank_text_and_multilingual_input() {
        for model in ["gpt-4o", "gemini-2.0-flash", "claude-opus-5-6"] {
            assert_eq!(estimate_text_tokens(model, "").count, 0);
            assert!(estimate_text_tokens(model, "a = 3;\n\u{4e2d}\u{6587}\n").count > 0);
        }
    }
    #[test]
    fn source_serialization_and_model_aware_block_estimate() {
        use harness_types::message::Block;
        assert_eq!(serde_json::to_value(TokenSource::OpenAiProxy).unwrap(), "open_ai_proxy");
        let text = "antidisestablishmentarianism";
        let block = Block::Text { text: text.to_string() };
        assert_eq!(estimate_block_tokens_for_model("gpt-4o", &block), 6);
        assert_eq!(
            estimate_block_tokens_for_model("claude-opus-5-6", &block),
            estimate_text_tokens("claude-opus-5-6", text).count
        );
        assert_ne!(estimate_block_tokens_for_model("gpt-4o", &block), crate::estimate_tokens(text));
    }
    #[test]
    fn ctok_reconstruction_subtracts_empty_frame_once() {
        for model in ["claude-opus-5-6", "anthropic/claude-sonnet-5-6", "claude-haiku-5-5"] {
            assert_eq!(
                estimate_text_tokens(model, ""),
                TokenEstimate { count: 0, source: TokenSource::ClaudeReconstructed }
            );
            assert_eq!(
                estimate_text_tokens(model, "hello, world"),
                TokenEstimate { count: 4, source: TokenSource::ClaudeReconstructed }
            );
            assert_eq!(message_frame_tokens(model), 6);
        }
        assert_eq!(serde_json::to_value(TokenSource::ClaudeReconstructed).unwrap(), "claude_reconstructed");
    }

    #[test]
    fn ctok_documented_family_differences() {
        assert_eq!(
            estimate_text_tokens("claude-opus-4-7", "hello, world").count,
            (ctok_rs::token_count("hello, world", "4.7").unwrap() - ctok_rs::token_count("", "4.7").unwrap()) as u64
        );
        assert_eq!(
            estimate_text_tokens("claude-opus-4-6", "hello, world").count,
            (ctok_rs::token_count("hello, world", "3.0").unwrap() - ctok_rs::token_count("", "3.0").unwrap()) as u64
        );
        assert_eq!(message_frame_tokens("other-model"), 4);
    }
}
