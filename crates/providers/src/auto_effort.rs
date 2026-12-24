//! Map abstract effort only to levels actually supported by the registered wire protocol.
use crate::capabilities::*;
use harness_types::ThinkingLevel as E;
pub fn map_effort(kind: &str, model: &str, effort: E) -> Option<E> {
    let table = CapabilityTable::shared();
    let entry = table.get_by_model_id(model)?;
    match (kind, entry.thinking_mode) {
        ("claude" | "claude-bridge" | "anthropic", ProviderThinkingMode::Anthropic(mode)) => match mode {
            AnthropicThinkingMode::None => Some(E::Off),
            AnthropicThinkingMode::Budgeted { allow_disabled } => Some(if effort == E::Off && !allow_disabled {
                E::Low
            } else if effort == E::Max {
                E::XHigh
            } else {
                effort
            }),
            AnthropicThinkingMode::Adaptive { off_behavior, max_effort } => Some(match effort {
                E::Off if off_behavior == AnthropicOffBehavior::Unsupported => E::Low,
                E::XHigh | E::Max => anthropic_upper_effort(max_effort, effort),
                e => e,
            }),
        },
        ("chatgpt" | "responses" | "chat_completions", ProviderThinkingMode::OpenAi(mode)) => match mode {
            OpenAiReasoningMode::None => Some(E::Off),
            OpenAiReasoningMode::Efforts { allow_none, allow_xhigh, allow_max } => Some(match effort {
                E::Off if !allow_none => E::Low,
                E::Max if !allow_max => {
                    if allow_xhigh {
                        E::XHigh
                    } else {
                        E::High
                    }
                }
                E::XHigh if !allow_xhigh => {
                    if allow_max {
                        E::Max
                    } else {
                        E::High
                    }
                }
                e => e,
            }),
        },
        ("deepseek" | "chat_completions" | "anthropic" | "responses", ProviderThinkingMode::DeepSeek(mode)) => {
            Some(match (mode, effort) {
                (DeepSeekThinkingMode::AlwaysOn, _) => E::High,
                (_, E::XHigh) => E::Max,
                (_, E::Persistent) => return None,
                _ => effort,
            })
        }
        ("gemini" | "gemini_native" | "agy_gateway" | "agy", ProviderThinkingMode::Agy) => Some(match effort {
            E::Off => E::Low,
            E::XHigh | E::Max => E::High,
            E::Persistent => return None,
            e => e,
        }),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn supported_mapping_and_unknown_fallback() {
        assert_eq!(map_effort("claude-bridge", "claude-haiku-5-5", E::XHigh), Some(E::High));
        assert_eq!(map_effort("claude-bridge", "claude-opus-5-5", E::XHigh), Some(E::XHigh));
        assert_eq!(map_effort("deepseek", "ds4.1f", E::Medium), Some(E::Medium));
        assert_eq!(map_effort("deepseek", "ds4.1f", E::Off), Some(E::Off));
        assert_eq!(map_effort("agy", "4h", E::High), None);
        assert_eq!(map_effort("gemini", "gemini-4-hydrogen", E::XHigh), Some(E::High));
        assert_eq!(map_effort("agy", "gemini-4-carbon", E::Medium), Some(E::Medium));
        assert_eq!(map_effort("agy_gateway", "gemini-4-neon", E::Off), Some(E::Low));
        assert_eq!(map_effort("gemini", "gemini-4-neon", E::Persistent), None);
        assert_eq!(map_effort("custom", "unknown", E::High), None);
    }
}
