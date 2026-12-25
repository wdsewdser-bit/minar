//! The body of a request.

use harness_types::{PreparedRequest, ProviderError, ThinkingLevel};
use serde_json::{json, Map, Value};

use super::messages::convert_chat_messages;
use super::{ChatCompletionsConfig, ChatCompletionsDialect};
use crate::capabilities::{
    resolve_openai_reasoning_effort, CapabilityTable, DeepSeekThinkingMode, OpenAiReasoningMode, ProviderThinkingMode,
};
use crate::{extract_tool_definitions, prompt_cache_key, ImageResolver};

pub fn build_chat_completions_payload_with_options(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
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

    let shows_tool_images = config.dialect == ChatCompletionsDialect::OpenAi
        && table.supports_vision(req.provider_id.as_str(), "openai", &req.model_id);
    let messages = convert_chat_messages(req, config, shows_tool_images, image_resolver)?;
    payload.insert("messages".to_owned(), Value::Array(messages));

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

fn apply_chat_thinking_config(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
) -> Result<(), ProviderError> {
    if table
        .get(req.provider_id.as_str(), &req.model_id)
        .is_some_and(|entry| entry.effort_variants.values().any(|wire| wire == &req.model_id))
    {
        return Ok(());
    }
    match config.dialect {
        ChatCompletionsDialect::OpenAi => {
            let mut level = req.thinking;
            let mode = match table.resolve(req.provider_id.as_str(), "openai", &req.model_id) {
                Some(entry) => match entry.thinking_mode {
                    ProviderThinkingMode::OpenAi(m) => {
                        let mode = entry.openai_reasoning_mode(m);
                        level = entry.openai_reasoning_level(mode, level);
                        mode
                    }
                    // Generic OpenAI-compatible gateways historically pass effort through.
                    ProviderThinkingMode::Fixed => OpenAiReasoningMode::Efforts {
                        allow_none: true,
                        allow_xhigh: true,
                        allow_max: crate::capabilities::is_gpt_model(&req.model_id),
                    },
                    ProviderThinkingMode::DeepSeek(_) if entry.provider_id.as_str() != "deepseek" => {
                        OpenAiReasoningMode::Efforts {
                            allow_none: true,
                            allow_xhigh: true,
                            allow_max: crate::capabilities::is_gpt_model(&req.model_id),
                        }
                    }
                    _ => {
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!("non-OpenAI model {} on OpenAI Chat adapter", req.model_id),
                        });
                    }
                },
                None => OpenAiReasoningMode::Efforts {
                    allow_none: true,
                    allow_xhigh: true,
                    allow_max: crate::capabilities::is_gpt_model(&req.model_id),
                },
            };
            if let Some(effort) = resolve_openai_reasoning_effort(&req.model_id, mode, level)? {
                payload.insert("reasoning_effort".to_owned(), json!(effort));
            }
        }
        ChatCompletionsDialect::DeepSeek => {
            let ds_mode = match table.resolve(req.provider_id.as_str(), "deepseek", &req.model_id) {
                Some(entry) => match entry.thinking_mode {
                    ProviderThinkingMode::DeepSeek(m) => m,
                    _ => {
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!("non-DeepSeek model {} on DeepSeek Chat adapter", req.model_id),
                        });
                    }
                },
                None => DeepSeekThinkingMode::Toggleable,
            };
            match (ds_mode, req.thinking) {
                (_, ThinkingLevel::Persistent) => {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "native ChatGPT 6.3 Persistent".into(),
                    });
                }
                (DeepSeekThinkingMode::AlwaysOn, ThinkingLevel::Off) => {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!(
                            "thinking=off is not supported by always-on DeepSeek model {}",
                            req.model_id
                        ),
                    });
                }
                (_, ThinkingLevel::Off) => {
                    payload.insert("thinking".to_owned(), json!({ "type": "disabled" }));
                }
                (_, level) => {
                    payload.insert("thinking".to_owned(), json!({ "type": "enabled" }));
                    if ds_mode == DeepSeekThinkingMode::Toggleable {
                        payload.insert("reasoning_effort".to_owned(), json!(level));
                    }
                }
            }
        }
    }
    Ok(())
}
