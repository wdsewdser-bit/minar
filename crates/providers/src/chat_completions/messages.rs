//! The conversation as messages.

use harness_types::{Block, CallId, Message, PreparedRequest, ProviderError, Role, ThinkingLevel, ToolImage};
use serde_json::{json, Value};

use super::{ChatCompletionsConfig, ChatCompletionsDialect};
use crate::{prefetched_text, tool_images, ImageResolver};

/// The messages of a request in order. A tool message is text only, so the pictures of tool results follow in a user
/// message. It waits for the last result of the batch, because nothing may stand between calls and their results.
struct ChatMessages<'a> {
    out: Vec<Value>,
    waiting: Vec<&'a ToolImage>,
    shows_tool_images: bool,
    image_resolver: Option<&'a dyn ImageResolver>,
}

impl<'a> ChatMessages<'a> {
    fn push(&mut self, message: Value) -> Result<(), ProviderError> {
        self.show_waiting()?;
        self.out.push(message);
        Ok(())
    }

    fn push_tool_result(&mut self, call_id: &CallId, content: &str, images: &'a [ToolImage]) {
        let text = if self.shows_tool_images {
            self.waiting.extend(images);
            tool_images::chat_result(content, images)
        } else {
            tool_images::fallback(content, images)
        };
        self.out.push(json!({ "role": "tool", "tool_call_id": call_id.as_str(), "content": text }));
    }

    fn show_waiting(&mut self) -> Result<(), ProviderError> {
        if !self.waiting.is_empty() {
            self.out.push(tool_images::chat_message(&std::mem::take(&mut self.waiting), self.image_resolver)?);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Value>, ProviderError> {
        self.show_waiting()?;
        Ok(self.out)
    }
}

pub(super) fn convert_chat_messages(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    shows_tool_images: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut messages = ChatMessages { out: Vec::new(), waiting: Vec::new(), shows_tool_images, image_resolver };
    let layers: Vec<&str> = req.system_layers.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
    if !layers.is_empty() {
        messages.push(json!({ "role": "system", "content": layers.join("\n\n") }))?;
    }

    // A real user message ends the tool loop; user-role ToolResult blocks do not.
    let deepseek_thinking = config.dialect == ChatCompletionsDialect::DeepSeek && req.thinking != ThinkingLevel::Off;
    let turn_start = Message::active_user_turn_start(&req.messages);
    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => {
                let text = msg.blocks.iter().filter_map(|b| match b {
                    Block::Text { text } => Some(text.as_str()),
                    Block::SystemSquash { summary, .. } => Some(summary.as_str()),
                    _ => None,
                });
                let text: Vec<&str> = text.collect();
                if !text.is_empty() {
                    messages.push(json!({ "role": "system", "content": text.join("\n") }))?;
                }
            }
            Role::User | Role::Tool => {
                for block in &msg.blocks {
                    if let Block::ToolResult { call_id, content, images, .. } = block {
                        messages.push_tool_result(call_id, content, images);
                    }
                }
                if let Some(content) = chat_user_content(msg, config.dialect, image_resolver)? {
                    messages.push(json!({ "role": "user", "content": content }))?;
                }
            }
            Role::Assistant => {
                let calls_tools = msg.blocks.iter().any(|b| matches!(b, Block::ToolUse { .. }));
                let replay_reasoning =
                    deepseek_thinking && (!config.strip_historical_thinking || (index >= turn_start && calls_tools));
                if let Some(message) = chat_assistant_message(msg, replay_reasoning)? {
                    messages.push(message)?;
                }
            }
        }
    }
    messages.finish()
}

/// What a message says besides its tool results: plain text, or a list of parts when there are pictures.
fn chat_user_content(
    msg: &Message,
    dialect: ChatCompletionsDialect,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Option<Value>, ProviderError> {
    let mut parts: Vec<Value> = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text } => parts.push(json!({ "type": "text", "text": text })),
            Block::Image { blob, .. } => {
                if dialect == ChatCompletionsDialect::DeepSeek {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!(
                            "vision image blob {} is not supported by DeepSeek Chat Completions",
                            blob.rev_short
                        ),
                    });
                }
                parts.push(tool_images::chat_image(image_resolver, blob)?);
            }
            Block::PrefetchedContext { slices } => {
                let texts = slices.iter().map(prefetched_text);
                parts.extend(texts.map(|text| json!({ "type": "text", "text": text })));
            }
            Block::SystemSquash { summary, .. } => parts.push(json!({ "type": "text", "text": summary })),
            Block::HarnessNote { source, text } => {
                parts.push(json!({ "type": "text", "text": harness_types::format_harness_note(source, text) }));
            }
            Block::Reasoning { .. } | Block::ToolUse { .. } | Block::ToolResult { .. } => {}
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let texts: Option<Vec<&str>> = parts.iter().map(|part| part["text"].as_str()).collect();
    Ok(Some(match texts {
        Some(texts) => json!(texts.join("\n")),
        None => Value::Array(parts),
    }))
}

fn chat_assistant_message(msg: &Message, replay_reasoning: bool) -> Result<Option<Value>, ProviderError> {
    let mut text = String::new();
    let mut has_text = false;
    let mut reasoning = None::<String>;
    let mut tool_calls: Vec<Value> = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text: part } => {
                has_text = true;
                text.push_str(part);
            }
            Block::Reasoning { text, .. } if replay_reasoning => {
                reasoning.get_or_insert_default().push_str(text);
            }
            Block::ToolUse { call_id, name, input, .. } => {
                let arguments = serde_json::to_string(input).map_err(|err| ProviderError::Protocol {
                    message: format!("failed to serialize chat tool arguments: {err}"),
                })?;
                let function = json!({ "name": name, "arguments": arguments });
                tool_calls.push(json!({ "id": call_id.as_str(), "type": "function", "function": function }));
            }
            _ => {}
        }
    }
    if !has_text && tool_calls.is_empty() && reasoning.is_none() {
        return Ok(None);
    }
    let content = if has_text || tool_calls.is_empty() { json!(text) } else { Value::Null };
    let mut message = json!({ "role": "assistant", "content": content });
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    if let Some(reasoning) = reasoning {
        message["reasoning_content"] = json!(reasoning);
    }
    Ok(Some(message))
}
