//! The body of a request.

use harness_types::{Block, Message, PreparedRequest, ProviderError, Role, ThinkingLevel};
use serde_json::{json, Map, Value};

use super::cache::inject_anthropic_cache_breakpoints;
use super::messages::convert_anthropic_messages;
use super::AnthropicConfig;
use crate::capabilities::{
    claude_thinking_budget, thinking_level_suffix, AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode,
    CapabilityTable, ProviderThinkingMode,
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

    // clear_thinking_20251015 only when stripping is asked for, because the cache ends at the first cleared block, and
    // only while thinking is on: with thinking off Anthropic refuses the edit, and the history is stripped here
    // instead.
    let thinking_active = matches!(
        payload.get("thinking").and_then(|t| t.get("type")).and_then(Value::as_str),
        Some("adaptive" | "enabled")
    );
    let use_server_clear_thinking =
        config.strip_historical_thinking && config.emit_clear_thinking_edit && thinking_active;
    if use_server_clear_thinking {
        payload.insert(
            "context_management".to_owned(),
            json!({
                "edits": [{
                    "type": "clear_thinking_20251015",
                    "keep": {
                        "type": "thinking_turns",
                        "value": 1
                    }
                }]
            }),
        );
    }
    let strip_client_before_active = config.strip_historical_thinking && !use_server_clear_thinking;

    // System & handoff layers.
    let mut system_blocks: Vec<Value> =
        req.system_layers.iter().filter(|s| !s.is_empty()).map(|s| json!({ "type": "text", "text": s })).collect();

    let stable_system_len = system_blocks.len();

    // Preserve native system squashes before role filtering.
    system_blocks.extend(
        req.messages
            .iter()
            .filter(|m| m.role == Role::System)
            .flat_map(|m| {
                m.blocks.iter().filter_map(|b| match b {
                    Block::Text { text } => Some(text),
                    Block::SystemSquash { summary, .. } => Some(summary),
                    _ => None,
                })
            })
            .map(|text| json!({"type":"text","text":text})),
    );

    // Tool definitions.
    let mut tools_arr: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            })
        })
        .collect();

    let active_turn_start = Message::active_user_turn_start(&req.messages);
    let vision = table.supports_vision(req.provider_id.as_str(), "anthropic", &req.model_id);
    let mut wire_messages = convert_anthropic_messages(
        &req.messages,
        active_turn_start,
        strip_client_before_active,
        vision,
        image_resolver,
    )?;

    // At most 4 breakpoints at the borders of the stable layers, never on a thinking block, the last one at the end of
    // the request. 3600 s needs ttl "1h".
    inject_anthropic_cache_breakpoints(
        &mut tools_arr,
        &mut system_blocks,
        stable_system_len,
        &mut wire_messages,
        config.max_cache_breakpoints,
        config.cache_ttl_secs,
    );

    if !system_blocks.is_empty() {
        payload.insert("system".to_owned(), Value::Array(system_blocks));
    }
    if !tools_arr.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools_arr));
    }
    payload.insert("messages".to_owned(), Value::Array(wire_messages));

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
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
    // Newer models hide what they think unless they are asked for a summary.
    let thinking = match mode {
        AnthropicThinkingMode::None => return Ok(()),
        _ if level == ThinkingLevel::Off => json!({ "type": off_type(mode) }),
        AnthropicThinkingMode::Adaptive { .. } => {
            payload.insert("output_config".to_owned(), json!({ "effort": thinking_level_suffix(level) }));
            json!({ "type": "adaptive", "display": "summarized" })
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

fn off_type(mode: AnthropicThinkingMode) -> &'static str {
    match mode {
        AnthropicThinkingMode::Adaptive { off_behavior: AnthropicOffBehavior::BetweenTools, .. } => "between_tools",
        _ => "disabled",
    }
}
