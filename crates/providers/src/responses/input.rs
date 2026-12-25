//! The conversation as input items. The encrypted reasoning of the running turn goes back with it.

use harness_types::{Block, Message, NativeItem, PreparedRequest, ProviderError, Role};
use serde_json::{json, Value};

use crate::{prefetched_text, ImageResolver};

/// The reasoning items of an answer as they came, to be sent back in front of it. A summary never becomes an item.
fn replayed_reasoning(msg: &Message) -> impl Iterator<Item = Value> + '_ {
    let native = |item: &&NativeItem| matches!(item.backend.as_str(), "responses" | "openai_responses");
    msg.native_items.iter().filter(native).filter(|item| item.kind == "reasoning").map(|item| {
        let mut reasoning = item.payload.clone();
        if let Some(fields) = reasoning.as_object_mut() {
            fields.insert("type".to_owned(), json!("reasoning"));
        }
        reasoning
    })
}

/// Whether the endpoint can go on from the reasoning of `msg`: it needs something behind it, and only the provider that
/// encrypted it can read it.
fn reasoning_continues(msg: &Message, provider_id: &str) -> bool {
    let answered_by = msg.native_items.iter().find(|item| item.kind == "request_backend");
    answered_by.is_none_or(|item| item.payload["provider_id"] == provider_id)
        && msg.blocks.iter().any(|block| matches!(block, Block::Text { .. } | Block::ToolUse { .. }))
}

/// Whether there was any.
pub(super) fn remove_reasoning(body: &mut Value) -> bool {
    let Some(input) = body["input"].as_array_mut() else { return false };
    let before = input.len();
    input.retain(|item| item["type"] != "reasoning");
    input.len() != before
}

/// Upstreams name the item (`rs_…`), its encrypted content, or the place in the input where an item of this type is
/// not known.
pub(super) fn refuses_reasoning(error: &ProviderError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    let says = |part: &str| text.contains(part);
    says("encrypted_content")
        || says("encrypted content")
        || says("item rs_")
        || says("'rs_")
        || says("input[") && says("'reasoning'")
}

pub(super) fn convert_responses_messages(
    req: &PreparedRequest,
    strip_historical_thinking: bool,
    vision: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut items = Vec::new();
    let running_turn = Message::active_user_turn_start(&req.messages);

    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => continue,
            Role::User => {
                let mut content = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            content.push(json!({ "type": "input_text", "text": text }));
                        }
                        Block::Image { blob, .. } => {
                            content.push(crate::tool_images::responses_image(image_resolver, blob)?);
                        }
                        Block::PrefetchedContext { slices } => {
                            let texts = slices.iter().map(prefetched_text);
                            content.extend(texts.map(|text| json!({ "type": "input_text", "text": text })));
                        }
                        Block::SystemSquash { summary, .. } => {
                            content.push(json!({ "type": "input_text", "text": summary }));
                        }
                        Block::HarnessNote { source, text } => {
                            content.push(json!({
                                "type": "input_text",
                                "text": harness_types::format_harness_note(source, text),
                            }));
                        }
                        Block::ToolResult { call_id, content: out, images, .. } => {
                            if !content.is_empty() {
                                items.push(json!({
                                    "type": "message",
                                    "role": "user",
                                    "content": std::mem::take(&mut content),
                                }));
                            }
                            items.push(json!({
                                "type": "function_call_output",
                                "call_id": call_id.as_str(),
                                "output": crate::tool_images::responses(out, images, vision, image_resolver)?,
                            }));
                        }
                        Block::Reasoning { .. } | Block::ToolUse { .. } => {}
                    }
                }
                if !content.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                }
            }
            Role::Tool => {
                for block in &msg.blocks {
                    if let Block::ToolResult { call_id, content, images, .. } = block {
                        items.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id.as_str(),
                            "output": crate::tool_images::responses(content, images, vision, image_resolver)?,
                        }));
                    }
                }
            }
            Role::Assistant => {
                if !strip_historical_thinking {
                    items.extend(replayed_reasoning(msg));
                } else if index >= running_turn && reasoning_continues(msg, req.provider_id.as_str()) {
                    let encrypted =
                        |item: &Value| item["encrypted_content"].as_str().is_some_and(|text| !text.is_empty());
                    items.extend(replayed_reasoning(msg).filter(encrypted));
                }

                let mut assistant_content = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            assistant_content.push(json!({
                                "type": "output_text",
                                "text": text,
                            }));
                        }
                        Block::ToolUse { call_id, name, input, .. } => {
                            if !assistant_content.is_empty() {
                                items.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": std::mem::take(&mut assistant_content),
                                }));
                            }
                            let arguments = serde_json::to_string(input).map_err(|err| ProviderError::Protocol {
                                message: format!("failed to serialize tool arguments: {err}"),
                            })?;
                            items.push(json!({
                                "type": "function_call",
                                "call_id": call_id.as_str(),
                                "name": name,
                                "arguments": arguments,
                            }));
                        }
                        Block::Reasoning { .. }
                        | Block::ToolResult { .. }
                        | Block::Image { .. }
                        | Block::PrefetchedContext { .. }
                        | Block::SystemSquash { .. }
                        | Block::HarnessNote { .. } => {}
                    }
                }
                if !assistant_content.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": assistant_content,
                    }));
                }
            }
        }
    }

    Ok(items)
}
