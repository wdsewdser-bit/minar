//! The body of a request.

use harness_types::backend::StableDeveloperPrefix;
use harness_types::{Block, PreparedRequest, ProviderError, Role};
use serde_json::{json, Map, Value};

use super::input::convert_responses_messages;
use super::ResponsesConfig;
use crate::capabilities::{
    resolve_openai_reasoning_effort, CapabilityTable, OpenAiReasoningMode, ProviderThinkingMode,
};
use crate::{extract_tool_definitions, prompt_cache_key, ImageResolver};

pub(super) fn build_responses_payload_inner(
    req: &PreparedRequest,
    config: &ResponsesConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
    stable_prefix: Option<&StableDeveloperPrefix>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(req.model_id));
    payload.insert("max_output_tokens".to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));

    let (standing, remaining) = stable_prefix
        .filter(|_| {
            config.stable_prefix_enabled()
                && req.provider_id.as_str() != "chatgpt"
                && crate::capabilities::supports_openai_responses_developer_prefix(&req.model_id)
        })
        .and_then(|prefix| prefix.split_verified(&req.system_layers))
        .unwrap_or((&[], &req.system_layers));
    let mut instructions: Vec<&str> = nonempty_layers(remaining).collect();
    // Retain existing top-level placement for system squash and other system message text.
    instructions.extend(req.messages.iter().filter(|m| m.role == Role::System).flat_map(|m| {
        m.blocks.iter().filter_map(|b| match b {
            Block::SystemSquash { summary, .. } => Some(summary.as_str()),
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
    }));
    if !instructions.is_empty() {
        payload.insert("instructions".to_owned(), json!(instructions.join("\n\n")));
    }

    // Off goes out as "none". With reasoning on, ask for encrypted_content and the summary.
    // Folded models express thinking in the advertised wire ID, never a second time in the payload.
    if !table
        .get(req.provider_id.as_str(), &req.model_id)
        .is_some_and(|entry| entry.effort_variants.values().any(|wire| wire == &req.model_id))
    {
        let mut level = req.thinking;
        let mut openai_extensions = true;
        let reasoning_mode = match table.resolve(req.provider_id.as_str(), "responses", &req.model_id) {
            Some(entry) => match entry.thinking_mode {
                ProviderThinkingMode::OpenAi(m) => {
                    let mode = entry.openai_reasoning_mode(m);
                    level = entry.openai_reasoning_level(mode, level);
                    mode
                }
                _ => {
                    // A model family is not a wire protocol. Compatible endpoints may
                    // implement effort but not OpenAI summaries/encrypted reasoning.
                    openai_extensions = false;
                    let levels = &entry.supported_thinking_levels;
                    if !levels.contains(&level) {
                        level = crate::capabilities::advertised_upper_effort(levels, level)
                            .or_else(|| levels.iter().copied().filter(|l| *l < level).max())
                            .unwrap_or(harness_types::ThinkingLevel::Off);
                    }
                    entry.openai_reasoning_mode(OpenAiReasoningMode::Efforts {
                        allow_none: true,
                        allow_xhigh: true,
                        allow_max: true,
                    })
                }
            },
            None => OpenAiReasoningMode::Efforts {
                allow_none: true,
                allow_xhigh: true,
                allow_max: crate::capabilities::is_gpt_model(&req.model_id),
            },
        };

        let effort = resolve_openai_reasoning_effort(&req.model_id, reasoning_mode, level);
        let effort = if openai_extensions { effort? } else { effort.unwrap_or(None) };
        if let Some(effort) = effort {
            let mut reasoning_obj = Map::new();
            reasoning_obj.insert("effort".to_owned(), json!(effort));
            if openai_extensions && effort != "none" {
                if let Some(summary) = config.reasoning_summary.as_deref().filter(|s| !s.is_empty()) {
                    reasoning_obj.insert("summary".to_owned(), json!(summary));
                }
                payload.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
            }
            payload.insert("reasoning".to_owned(), Value::Object(reasoning_obj));
        }
    }

    let tools_arr: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    if !tools_arr.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools_arr));
    }

    let vision = table.supports_vision(req.provider_id.as_str(), "responses", &req.model_id);
    let mut input = convert_responses_messages(req, config.strip_historical_thinking, vision, image_resolver)?;
    if !standing.is_empty() {
        let text = nonempty_layers(standing).collect::<Vec<_>>().join("\n\n");
        // On these models OpenAI renders top-level developer guidance after
        // input. Keeping the suffix there avoids moving turn-specific guidance
        // or changing the role/order of user, assistant and tool items.
        input.insert(
            0,
            json!({
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": text }],
            }),
        );
    }
    payload.insert("input".to_owned(), Value::Array(input));

    // Behind several machines there is no cache hit without this key. ChatGPT gets its own key in its adapter;
    // endpoints resolved to a non-OpenAI thinking mode (same signal as openai_extensions above) are compatible-only
    // and may reject it.
    let openai_semantics = req.provider_id.as_str() != "chatgpt"
        && !matches!(
            table.resolve(req.provider_id.as_str(), "responses", &req.model_id)
                .map(|e| e.thinking_mode),
            Some(t) if !matches!(t, ProviderThinkingMode::OpenAi(_))
        );
    if openai_semantics {
        payload.insert("prompt_cache_key".to_owned(), json!(prompt_cache_key(req.session_id.as_str())));
    }

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

fn nonempty_layers(layers: &[String]) -> impl Iterator<Item = &str> {
    layers.iter().map(String::as_str).filter(|layer| !layer.is_empty())
}
