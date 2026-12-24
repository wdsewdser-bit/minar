//! Thinking levels: the closest one a model has, their order, and the suffix that stands for them in a model name.

use std::collections::BTreeMap;

use harness_types::{ProviderError, ThinkingLevel};

use super::entry::{
    AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode, DeepSeekThinkingMode, OpenAiReasoningMode,
    ProviderThinkingMode,
};

/// 将思考档位后缀从模型 ID 中拆分 / Split `-off/-low/-medium/-high/-xhigh` variant suffix.
pub fn split_effort_variant(model_id: &str) -> Option<(&str, ThinkingLevel)> {
    let (base, suffix) = model_id.rsplit_once('-')?;
    if base.is_empty() {
        return None;
    }
    let level = match suffix {
        "off" => ThinkingLevel::Off,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::XHigh,
        "max" => ThinkingLevel::Max,
        _ => return None,
    };
    Some((base, level))
}

/// 判断一组候选项是否应按档位变体折叠为单一基础模型。
pub fn should_fold_variants(provider_kind: &str, variants: &BTreeMap<ThinkingLevel, String>) -> bool {
    if variants.is_empty() {
        return false;
    }
    if provider_kind == "agy" {
        return true;
    }
    variants.len() >= 2
        && (variants.contains_key(&ThinkingLevel::Medium) || variants.contains_key(&ThinkingLevel::High))
}

/// 折叠模型名（去除末尾 `-off/-low/-medium/-high/-xhigh`）/ Fold variant suffix to base model ID.
pub fn fold_model_id(model_id: &str) -> &str {
    split_effort_variant(model_id).map(|(base, _)| base).unwrap_or(model_id)
}

/// 思考档位标准后缀字符串 / Canonical suffix string for a `ThinkingLevel`.
pub fn thinking_level_suffix(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Persistent => "persistent",
    }
}

/// 按规范化规则生成默认显示名 / Derive a clean human-readable display name for a model ID.
pub fn derive_display_name(model_id: &str) -> String {
    let trimmed = model_id.trim();
    if let Some(rest) = trimmed.strip_prefix("claude-") {
        let mut parts = rest.split('-');
        if let (Some(family), Some(major), Some(minor)) = (parts.next(), parts.next(), parts.next()) {
            if major.chars().all(|c| c.is_ascii_digit()) && minor.chars().all(|c| c.is_ascii_digit()) {
                let mut chars = family.chars();
                if let Some(first) = chars.next() {
                    let cap: String = first.to_uppercase().collect::<String>() + chars.as_str();
                    return format!("{cap} {major}.{minor} ({trimmed})");
                }
            }
        }
    }
    trimmed.to_owned()
}

/// 从 `ProviderThinkingMode` 推导支持的思考档位列表 / Derive supported levels from protocol mode.
pub fn levels_from_thinking_mode(mode: ProviderThinkingMode) -> Vec<ThinkingLevel> {
    match mode {
        ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Adaptive { off_behavior, max_effort }) => {
            let mut v = Vec::new();
            if off_behavior != AnthropicOffBehavior::Unsupported {
                v.push(ThinkingLevel::Off);
            }
            v.push(ThinkingLevel::Low);
            v.push(ThinkingLevel::Medium);
            v.push(ThinkingLevel::High);
            if matches!(max_effort, AnthropicMaxEffort::XHigh | AnthropicMaxEffort::Max) {
                v.push(ThinkingLevel::XHigh);
            }
            if matches!(max_effort, AnthropicMaxEffort::MaxOnly | AnthropicMaxEffort::Max) {
                v.push(ThinkingLevel::Max);
            }
            v
        }
        ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Budgeted { allow_disabled }) => {
            let mut v = Vec::new();
            if allow_disabled {
                v.push(ThinkingLevel::Off);
            }
            v.extend([
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ]);
            v
        }
        ProviderThinkingMode::Anthropic(AnthropicThinkingMode::None) => vec![ThinkingLevel::Off],
        ProviderThinkingMode::OpenAi(OpenAiReasoningMode::Efforts { allow_none, allow_xhigh, allow_max }) => {
            let mut v = Vec::new();
            if allow_none {
                v.push(ThinkingLevel::Off);
            }
            v.push(ThinkingLevel::Low);
            v.push(ThinkingLevel::Medium);
            v.push(ThinkingLevel::High);
            if allow_xhigh {
                v.push(ThinkingLevel::XHigh);
            }
            if allow_max {
                v.push(ThinkingLevel::Max);
            }
            v
        }
        ProviderThinkingMode::OpenAi(OpenAiReasoningMode::None) => vec![ThinkingLevel::Off],
        ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::Toggleable) => {
            vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High, ThinkingLevel::Max]
        }
        ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::AlwaysOn) => vec![ThinkingLevel::High],
        ProviderThinkingMode::Agy => vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
        ProviderThinkingMode::Fixed => vec![ThinkingLevel::Off],
    }
}

pub(super) fn dedupe_sorted_levels(levels: impl IntoIterator<Item = ThinkingLevel>) -> Vec<ThinkingLevel> {
    let mut set = std::collections::BTreeSet::new();
    for lvl in levels {
        set.insert(lvl);
    }
    set.into_iter().collect()
}

pub(super) fn default_thinking_for(levels: &[ThinkingLevel], preferred: ThinkingLevel) -> ThinkingLevel {
    if levels.contains(&preferred) {
        preferred
    } else if levels.contains(&ThinkingLevel::Medium) {
        ThinkingLevel::Medium
    } else {
        levels.first().copied().unwrap_or(ThinkingLevel::Off)
    }
}

/// 校验并返回 OpenAI 模型的 `reasoning.effort` / `reasoning_effort` 字符串值。
/// Validate and map OpenAI `ThinkingLevel` according to `OpenAiReasoningMode`.
pub fn resolve_openai_reasoning_effort(
    model_id: &str,
    mode: OpenAiReasoningMode,
    level: ThinkingLevel,
) -> Result<Option<&'static str>, ProviderError> {
    match mode {
        OpenAiReasoningMode::None => match level {
            ThinkingLevel::Off | ThinkingLevel::Max => Ok(None),
            other => Err(ProviderError::CapabilityUnsupported {
                capability: format!("reasoning={other:?} on non-reasoning model {model_id}"),
            }),
        },
        OpenAiReasoningMode::Efforts { allow_none, allow_xhigh, allow_max } => match level {
            ThinkingLevel::Off => {
                if allow_none {
                    Ok(Some("none"))
                } else {
                    Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=off on reasoning-only model {model_id}"),
                    })
                }
            }
            ThinkingLevel::Low => Ok(Some("low")),
            ThinkingLevel::Medium => Ok(Some("medium")),
            ThinkingLevel::High => Ok(Some("high")),
            ThinkingLevel::Persistent => Err(ProviderError::CapabilityUnsupported {
                capability: "native ChatGPT 6.3 Persistent is not a standard effort".into(),
            }),
            ThinkingLevel::Max => Ok(Some(if allow_max {
                "max"
            } else if allow_xhigh {
                "xhigh"
            } else {
                "high"
            })),
            ThinkingLevel::XHigh => {
                if allow_xhigh {
                    Ok(Some("xhigh"))
                } else if allow_max {
                    Ok(Some("max"))
                } else {
                    Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=xhigh on model {model_id}"),
                    })
                }
            }
        },
    }
}

/// Map Max to the highest advertised level, preserving the old XHigh spelling for
/// providers that previously exposed a wire-only Max as XHigh.
pub fn advertised_upper_effort(levels: &[ThinkingLevel], requested: ThinkingLevel) -> Option<ThinkingLevel> {
    matches!(requested, ThinkingLevel::XHigh | ThinkingLevel::Max).then(|| closest_level(levels, requested)).flatten()
}

/// The level out of `levels` that comes closest to `requested`: a lower one before a higher one, and no thinking only
/// when nothing else is left. The two highest levels stand for each other.
pub(super) fn closest_level(levels: &[ThinkingLevel], requested: ThinkingLevel) -> Option<ThinkingLevel> {
    use ThinkingLevel::{High, Low, Max, Medium, Off, Persistent, XHigh};
    let candidates = match requested {
        Off => [Off, Low, Medium, High, XHigh, Max],
        Low => [Low, Medium, High, XHigh, Max, Off],
        Medium => [Medium, Low, High, XHigh, Max, Off],
        High => [High, Medium, Low, XHigh, Max, Off],
        XHigh => [XHigh, Max, High, Medium, Low, Off],
        Max | Persistent => [Max, XHigh, High, Medium, Low, Off],
    };
    candidates.into_iter().find(|level| levels.contains(level))
}

/// Thinking tokens per level, for Claude models that think on a budget instead of an effort.
pub(crate) fn claude_thinking_budget(level: ThinkingLevel) -> u64 {
    match level {
        ThinkingLevel::Off => 0,
        ThinkingLevel::Low => 1_024,
        ThinkingLevel::Medium => 4_096,
        ThinkingLevel::High => 8_192,
        ThinkingLevel::XHigh | ThinkingLevel::Max | ThinkingLevel::Persistent => 16_384,
    }
}
