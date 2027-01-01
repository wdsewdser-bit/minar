//! The body of a request.

use harness_types::backend::StableDeveloperPrefix;
use harness_types::{Block, PreparedRequest, ProviderError, Role, ThinkingLevel};
use serde_json::{json, Map, Value};

use super::input::convert_responses_messages;
use super::ResponsesConfig;
use crate::capabilities::{
    advertised_upper_effort, is_gpt_model, resolve_openai_reasoning_effort, supports_openai_responses_developer_prefix,
    CapabilityTable, ModelCapabilityEntry, OpenAiReasoningMode, ProviderThinkingMode,
};
use crate::{extract_tool_definitions, prompt_cache_key, ImageResolver};

pub(super) fn build_responses_payload_inner(
    req: &PreparedRequest,
    config: &ResponsesConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
    stable_prefix: Option<&StableDeveloperPrefix>,
) -> Result<Value, ProviderError> {
    let (provider, model) = (req.provider_id.as_str(), req.model_id.as_str());
    let chatgpt = provider == "chatgpt";
    let entry = table.resolve(provider, "responses", model);
    // A model family is not a wire protocol: a compatible endpoint may know the effort, but not the summaries, the
    // encrypted reasoning or the cache key of OpenAI.
    let openai = entry.is_none_or(|entry| matches!(entry.thinking_mode, ProviderThinkingMode::OpenAi(_)));

    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(model));
    payload.insert("max_output_tokens".to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));

    let (standing, remaining) = stable_prefix
        .filter(|_| {
            config.stable_prefix_enabled() && !chatgpt && supports_openai_responses_developer_prefix(&req.model_id)
        })
        .and_then(|prefix| prefix.split_verified(&req.system_layers))
        .unwrap_or((&[], &req.system_layers));
    if let Some(instructions) = instructions(req, remaining) {
        payload.insert("instructions".to_owned(), json!(instructions));
    }

    // The name of a folded model says how much it thinks: never a second time in the payload.
    let named_by_effort = |entry: &ModelCapabilityEntry| entry.effort_variants.values().any(|wire| wire == model);
    if req.thinking == ThinkingLevel::Persistent && !chatgpt && model == crate::chatgpt::persistent::MODEL {
        if req.quota_bucket_id.0 == "prefetch" {
            return Err(ProviderError::CapabilityUnsupported {
                capability: "Persistent Responses effort requires explicit GPT-6.3 Astra".into(),
            });
        }
        // Third-party Responses services accept the selected effort directly.
        // Do not send any subscription-specific headers or native account state.
        let mut reasoning = json!({"effort":"persistent"});
        if openai {
            if let Some(summary) = config.reasoning_summary.as_deref().filter(|summary| !summary.is_empty()) {
                reasoning["summary"] = json!(summary);
            }
            payload.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
        }
        payload.insert("reasoning".to_owned(), reasoning);
    } else if !table.get(provider, model).is_some_and(named_by_effort) {
        insert_reasoning(&mut payload, req, config, entry, openai)?;
    }

    let tools: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                // Left out, OpenAI makes the optional parameters required ones, and the model has to invent a value for
                // each: a program was then sent to the background after one second.
                "strict": false,
            })
        })
        .collect();
    if !tools.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools));
    }

    let vision = table.supports_vision(provider, "responses", model);
    let mut input = convert_responses_messages(req, config.strip_historical_thinking, vision, image_resolver)?;
    if !standing.is_empty() {
        let text = nonempty_layers(standing).collect::<Vec<_>>().join("\n\n");
        // On these models OpenAI puts top-level guidance behind the input: what changes from turn to turn stays there,
        // and nothing else has to move or to change its role.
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

    // Behind several machines there is no cache hit without this key. The ChatGPT adapter writes its own.
    if openai && !chatgpt {
        payload.insert("prompt_cache_key".to_owned(), json!(prompt_cache_key(req.session_id.as_str())));
    }

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    if req.thinking == ThinkingLevel::Persistent
        && !chatgpt
        && model == crate::chatgpt::persistent::MODEL
        && payload["reasoning"]["effort"] != "persistent"
    {
        return Err(ProviderError::CapabilityUnsupported {
            capability: "Custom Responses body overrides the explicit Persistent effort".into(),
        });
    }
    Ok(payload)
}

/// The system layers, and behind them what system messages say.
fn instructions(req: &PreparedRequest, layers: &[String]) -> Option<String> {
    let messages = req.messages.iter().filter(|msg| msg.role == Role::System);
    let said = messages.flat_map(|msg| &msg.blocks).filter_map(|block| match block {
        Block::SystemSquash { summary: text, .. } | Block::Text { text } => Some(text.as_str()),
        _ => None,
    });
    let parts: Vec<&str> = nonempty_layers(layers).chain(said).collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Off goes out as "none". With reasoning on, OpenAI is asked for the encrypted reasoning and the summary.
fn insert_reasoning(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    config: &ResponsesConfig,
    entry: Option<&ModelCapabilityEntry>,
    openai: bool,
) -> Result<(), ProviderError> {
    let mut level = req.thinking;
    let every_effort = |allow_max| OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max };
    let mode = match entry {
        Some(entry) => match entry.thinking_mode {
            ProviderThinkingMode::OpenAi(mode) => {
                let mode = entry.openai_reasoning_mode(mode);
                level = entry.openai_reasoning_level(mode, level);
                mode
            }
            _ => {
                let levels = &entry.supported_thinking_levels;
                if !levels.contains(&level) {
                    level = advertised_upper_effort(levels, level)
                        .or_else(|| levels.iter().copied().filter(|known| *known < level).max())
                        .unwrap_or(ThinkingLevel::Off);
                }
                entry.openai_reasoning_mode(every_effort(true))
            }
        },
        None => every_effort(is_gpt_model(&req.model_id)),
    };

    let effort = resolve_openai_reasoning_effort(&req.model_id, mode, level);
    let effort = if openai { effort? } else { effort.unwrap_or(None) };
    let Some(effort) = effort else { return Ok(()) };
    let mut reasoning = Map::new();
    reasoning.insert("effort".to_owned(), json!(effort));
    if openai && effort != "none" {
        if let Some(summary) = config.reasoning_summary.as_deref().filter(|summary| !summary.is_empty()) {
            reasoning.insert("summary".to_owned(), json!(summary));
        }
        payload.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
    }
    payload.insert("reasoning".to_owned(), Value::Object(reasoning));
    Ok(())
}

fn nonempty_layers(layers: &[String]) -> impl Iterator<Item = &str> {
    layers.iter().map(String::as_str).filter(|layer| !layer.is_empty())
}
