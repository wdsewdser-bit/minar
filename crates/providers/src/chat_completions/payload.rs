//! The body of a request.

use harness_types::{PreparedRequest, ProviderError, ThinkingLevel};
use serde_json::{json, Map, Value};

use super::messages::convert_chat_messages;
use super::{ChatCompletionsConfig, ChatCompletionsDialect};
use crate::capabilities::{
    is_gpt_model, resolve_openai_reasoning_effort, CapabilityTable, DeepSeekThinkingMode, ModelCapabilityEntry,
    OpenAiReasoningMode, ProviderThinkingMode,
};
use crate::{extract_tool_definitions, prompt_cache_key, ImageResolver};

pub fn build_chat_completions_payload_with_options(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    build_payload(req, config, table, image_resolver, true)
}

/// `tool_images`: whether a model that takes pictures gets those of tool results.
pub(super) fn build_payload(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
    tool_images: bool,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(req.model_id));
    let max_tokens_field = match config.dialect {
        ChatCompletionsDialect::OpenAi => "max_completion_tokens",
        ChatCompletionsDialect::DeepSeek => "max_tokens",
    };
    payload.insert(max_tokens_field.to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));
    if config.stream_include_usage {
        payload.insert("stream_options".to_owned(), json!({ "include_usage": true }));
    }

    apply_chat_thinking_config(&mut payload, req, config, table)?;

    let tools_arr: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            })
        })
        .collect();
    if !tools_arr.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools_arr));
    }

    if config.dialect == ChatCompletionsDialect::OpenAi
        && table
            .resolve(req.provider_id.as_str(), "openai", &req.model_id)
            .is_some_and(|entry| matches!(entry.thinking_mode, ProviderThinkingMode::OpenAi(_)))
    {
        payload.insert("prompt_cache_key".to_owned(), json!(prompt_cache_key(req.session_id.as_str())));
    }

    let shows_tool_images = tool_images
        && config.dialect == ChatCompletionsDialect::OpenAi
        && table.supports_vision(req.provider_id.as_str(), "openai", &req.model_id);
    let messages = convert_chat_messages(req, config, shows_tool_images, image_resolver)?;
    payload.insert("messages".to_owned(), Value::Array(messages));

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

/// How much the model thinks, in the words of the dialect.
fn apply_chat_thinking_config(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
) -> Result<(), ProviderError> {
    let (provider, model) = (req.provider_id.as_str(), req.model_id.as_str());
    let named_by_effort = |entry: &ModelCapabilityEntry| entry.effort_variants.values().any(|wire| wire == model);
    if table.get(provider, model).is_some_and(named_by_effort) {
        return Ok(());
    }
    match config.dialect {
        ChatCompletionsDialect::OpenAi => {
            if let Some(effort) = openai_effort(req, table.resolve(provider, "openai", model))? {
                payload.insert("reasoning_effort".to_owned(), json!(effort));
            }
            Ok(())
        }
        ChatCompletionsDialect::DeepSeek => {
            insert_deepseek_thinking(payload, req, table.resolve(provider, "deepseek", model))
        }
    }
}

fn openai_effort(
    req: &PreparedRequest,
    entry: Option<&ModelCapabilityEntry>,
) -> Result<Option<&'static str>, ProviderError> {
    let any_effort =
        OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: is_gpt_model(&req.model_id) };
    let (mode, level) = match entry.map(|entry| (entry, entry.thinking_mode)) {
        Some((entry, ProviderThinkingMode::OpenAi(mode))) => {
            let mode = entry.openai_reasoning_mode(mode);
            (mode, entry.openai_reasoning_level(mode, req.thinking))
        }
        // Other servers that speak the protocol get the effort as it was asked for.
        None | Some((_, ProviderThinkingMode::Fixed)) => (any_effort, req.thinking),
        Some((entry, ProviderThinkingMode::DeepSeek(_))) if entry.provider_id.as_str() != "deepseek" => {
            (any_effort, req.thinking)
        }
        Some(_) => return Err(unsupported(format!("non-OpenAI model {} on OpenAI Chat adapter", req.model_id))),
    };
    resolve_openai_reasoning_effort(&req.model_id, mode, level)
}

fn insert_deepseek_thinking(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    entry: Option<&ModelCapabilityEntry>,
) -> Result<(), ProviderError> {
    let mode = match entry.map(|entry| entry.thinking_mode) {
        Some(ProviderThinkingMode::DeepSeek(mode)) => mode,
        None => DeepSeekThinkingMode::Toggleable,
        Some(_) => return Err(unsupported(format!("non-DeepSeek model {} on DeepSeek Chat adapter", req.model_id))),
    };
    match (mode, req.thinking) {
        (_, ThinkingLevel::Persistent) => return Err(unsupported("native ChatGPT 6.3 Persistent".to_owned())),
        (DeepSeekThinkingMode::AlwaysOn, ThinkingLevel::Off) => {
            let message = format!("thinking=off is not supported by always-on DeepSeek model {}", req.model_id);
            return Err(unsupported(message));
        }
        (_, ThinkingLevel::Off) => {
            payload.insert("thinking".to_owned(), json!({ "type": "disabled" }));
        }
        (_, level) => {
            payload.insert("thinking".to_owned(), json!({ "type": "enabled" }));
            if mode == DeepSeekThinkingMode::Toggleable {
                payload.insert("reasoning_effort".to_owned(), json!(level));
            }
        }
    }
    Ok(())
}

fn unsupported(capability: String) -> ProviderError {
    ProviderError::CapabilityUnsupported { capability }
}
