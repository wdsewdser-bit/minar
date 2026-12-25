//! The body of a request.

use harness_types::{Block, Message, PreparedRequest, ProviderError, Role, ThinkingLevel};
use serde_json::{json, Map, Value};

use super::cache::inject_anthropic_cache_breakpoints;
use super::messages::convert_anthropic_messages;
use super::AnthropicConfig;
use crate::capabilities::{
    claude_thinking_budget, AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode, CapabilityTable,
    ProviderThinkingMode,
};
use crate::{extract_tool_definitions, ImageResolver};

pub fn build_anthropic_payload_with_options(
    req: &PreparedRequest,
    config: &AnthropicConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(req.model_id));
    payload.insert("max_tokens".to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));
    apply_anthropic_thinking_config(&mut payload, req, table)?;

    // Only when stripping is asked for, because the cache ends at the first cleared block, and only while thinking is
    // on: with thinking off Anthropic refuses the edit, and the history is stripped here instead.
    let kind = payload.get("thinking").and_then(|thinking| thinking["type"].as_str());
    let thinks = matches!(kind, Some("adaptive" | "enabled"));
    let api_strips = config.strip_historical_thinking && config.emit_clear_thinking_edit && thinks;
    if api_strips {
        let keep = json!({ "type": "thinking_turns", "value": 1 });
        let edit = json!({ "type": "clear_thinking_20251015", "keep": keep });
        payload.insert("context_management".to_owned(), json!({ "edits": [edit] }));
    }

    let mut layers = text_blocks(req.system_layers.iter().filter(|layer| !layer.is_empty()));
    let stable_layers = layers.len();
    layers.extend(text_blocks(system_messages(&req.messages)));
    let mut tools: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            })
        })
        .collect();
    let mut messages = convert_anthropic_messages(
        &req.messages,
        Message::active_user_turn_start(&req.messages),
        config.strip_historical_thinking && !api_strips,
        table.supports_vision(req.provider_id.as_str(), "anthropic", &req.model_id),
        image_resolver,
    )?;
    inject_anthropic_cache_breakpoints(
        &mut tools,
        &mut layers,
        stable_layers,
        &mut messages,
        config.max_cache_breakpoints,
        config.cache_ttl_secs,
    );

    if !layers.is_empty() {
        payload.insert("system".to_owned(), Value::Array(layers));
    }
    if !tools.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools));
    }
    payload.insert("messages".to_owned(), Value::Array(messages));

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

/// What system messages say, for example the summary of a squash.
fn system_messages(messages: &[Message]) -> impl Iterator<Item = &String> {
    let blocks = messages.iter().filter(|msg| msg.role == Role::System).flat_map(|msg| &msg.blocks);
    blocks.filter_map(|block| match block {
        Block::Text { text } | Block::SystemSquash { summary: text, .. } => Some(text),
        _ => None,
    })
}

fn text_blocks<'a>(texts: impl Iterator<Item = &'a String>) -> Vec<Value> {
    texts.map(|text| json!({ "type": "text", "text": text })).collect()
}

fn apply_anthropic_thinking_config(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    table: &CapabilityTable,
) -> Result<(), ProviderError> {
    let (provider_id, model_id) = (req.provider_id.as_str(), req.model_id.as_str());
    let names_its_effort =
        table.get(provider_id, model_id).is_some_and(|model| model.effort_variants.values().any(|id| id == model_id));
    if names_its_effort {
        return Ok(());
    }
    let mode = match table.resolve(provider_id, "anthropic", model_id).map(|model| model.thinking_mode) {
        Some(ProviderThinkingMode::Anthropic(mode)) => mode,
        Some(ProviderThinkingMode::DeepSeek(_)) | None => AnthropicThinkingMode::Adaptive {
            off_behavior: AnthropicOffBehavior::Disabled,
            max_effort: AnthropicMaxEffort::Max,
        },
        Some(_) => {
            return Err(ProviderError::CapabilityUnsupported {
                capability: format!("non-Anthropic model {model_id} on Anthropic adapter"),
            });
        }
    };
    let level = table.claude_level(provider_id, "anthropic", model_id, req.thinking);
    // Newer models hide what they think unless they are asked for a part of it.
    let thinking = match mode {
        AnthropicThinkingMode::None => return Ok(()),
        _ if level == ThinkingLevel::Off => json!({ "type": off_type(mode) }),
        AnthropicThinkingMode::Adaptive { .. } => {
            payload.insert("output_config".to_owned(), json!({ "effort": level.as_str() }));
            json!({ "type": "adaptive", "display": display(model_id) })
        }
        AnthropicThinkingMode::Budgeted { allow_disabled } => {
            // The budget is a part of the output limit, and the smallest one is 1024.
            let budget = claude_thinking_budget(level).min(req.max_output_tokens.saturating_sub(1));
            if budget >= 1024 {
                json!({ "type": "enabled", "budget_tokens": budget, "display": "summarized" })
            } else if allow_disabled {
                json!({ "type": "disabled" })
            } else {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: format!(
                        "max_output_tokens ({}) must exceed minimum thinking budget (1024) for model {model_id}",
                        req.max_output_tokens
                    ),
                });
            }
        }
    };
    payload.insert("thinking".to_owned(), thinking);
    Ok(())
}

/// These models send the summary of a thought only when it is over. Titles come while they think.
fn display(model_id: &str) -> &'static str {
    let titles = ["claude-opus-5-6", "claude-sonnet-5-6"].iter().any(|id| model_id.starts_with(id));
    if titles {
        "titles"
    } else {
        "summarized"
    }
}

pub(super) fn asks_for_titles(body: &Value) -> bool {
    body["thinking"]["display"] == "titles"
}

/// Turns a request for titles into one for summaries, and tells whether it was one.
pub(super) fn ask_for_summaries(body: &mut Value) -> bool {
    let titles = asks_for_titles(body);
    if titles {
        body["thinking"]["display"] = json!("summarized");
    }
    titles
}

/// Titles are a beta that some organizations and platforms do not have. What they answer names no fixed reason.
pub(super) fn may_refuse_titles(error: &ProviderError) -> bool {
    matches!(error, ProviderError::Protocol { message } if message.starts_with("HTTP 400"))
}

fn off_type(mode: AnthropicThinkingMode) -> &'static str {
    match mode {
        AnthropicThinkingMode::Adaptive { off_behavior: AnthropicOffBehavior::BetweenTools, .. } => "between_tools",
        _ => "disabled",
    }
}
