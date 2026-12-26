//! The conversation as input items. The encrypted reasoning of the running turn goes back with it.

use harness_types::{Block, CallId, Message, NativeItem, PreparedRequest, ProviderError, Role, ToolImage};
use serde_json::{json, Value};

use crate::{prefetched_text, tool_images, ImageResolver};

/// The parts of an answer that were kept as they came.
fn native_items<'a>(msg: &'a Message, kind: &'a str) -> impl DoubleEndedIterator<Item = &'a NativeItem> {
    let native = |item: &&NativeItem| matches!(item.backend.as_str(), "responses" | "openai_responses");
    msg.native_items.iter().filter(native).filter(move |item| item.kind == kind)
}

/// The reasoning items of an answer as they came, to be sent back in front of it. A summary never becomes an item.
fn replayed_reasoning(msg: &Message) -> impl Iterator<Item = Value> + '_ {
    native_items(msg, "reasoning").map(|item| {
        let mut reasoning = item.payload.clone();
        if let Some(fields) = reasoning.as_object_mut() {
            fields.insert("type".to_owned(), json!("reasoning"));
        }
        reasoning
    })
}

fn answered_by(msg: &Message, provider_id: &str) -> bool {
    let answered_by = msg.native_items.iter().find(|item| item.kind == "request_backend");
    answered_by.is_none_or(|item| item.payload["provider_id"] == provider_id)
}

/// Whether the endpoint can go on from the reasoning of `msg`: it needs something behind it, and only the provider that
/// encrypted it can read it.
fn reasoning_continues(msg: &Message, provider_id: &str) -> bool {
    answered_by(msg, provider_id)
        && msg.blocks.iter().any(|block| matches!(block, Block::Text { .. } | Block::ToolUse { .. }))
}

/// Whether the text of an answer was a remark on the way or the final answer, for the provider that said so. Without it
/// the endpoint takes a remark for a final answer, and it drops thoughts that were written behind the remark.
fn phase<'a>(msg: &'a Message, provider_id: &str) -> Option<&'a str> {
    native_items(msg, "phase").next_back().filter(|_| answered_by(msg, provider_id))?.payload["phase"].as_str()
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
    images: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut input = Input { items: Vec::new(), vision, images };
    let running_turn = Message::active_user_turn_start(&req.messages);
    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => {}
            Role::User => input.push_user(msg)?,
            Role::Tool => input.push_tool_results(msg)?,
            Role::Assistant => {
                if !strip_historical_thinking {
                    input.items.extend(replayed_reasoning(msg));
                } else if index >= running_turn && reasoning_continues(msg, req.provider_id.as_str()) {
                    let encrypted =
                        |item: &Value| item["encrypted_content"].as_str().is_some_and(|text| !text.is_empty());
                    input.items.extend(replayed_reasoning(msg).filter(encrypted));
                }
                input.push_assistant(msg, phase(msg, req.provider_id.as_str()))?;
            }
        }
    }
    Ok(input.items)
}

/// The input while it is written. What a message says goes in as one item; calls and results are items of their own
/// between two of them.
struct Input<'a> {
    items: Vec<Value>,
    vision: bool,
    images: Option<&'a dyn ImageResolver>,
}

impl Input<'_> {
    /// Takes what was collected for a message of `role`, if there is any.
    fn push_message(&mut self, role: &str, content: &mut Vec<Value>) {
        if !content.is_empty() {
            self.items.push(json!({ "type": "message", "role": role, "content": std::mem::take(content) }));
        }
    }

    fn push_user(&mut self, msg: &Message) -> Result<(), ProviderError> {
        let mut content = Vec::new();
        for block in &msg.blocks {
            match block {
                Block::Text { text } | Block::SystemSquash { summary: text, .. } => content.push(input_text(text)),
                Block::PrefetchedContext { slices } => {
                    content.extend(slices.iter().map(|slice| input_text(&prefetched_text(slice))));
                }
                Block::HarnessNote { source, text } => {
                    content.push(input_text(&harness_types::format_harness_note(source, text)));
                }
                Block::Image { blob, .. } => content.push(tool_images::responses_image(self.images, blob)?),
                Block::ToolResult { call_id, content: output, images, .. } => {
                    self.push_message("user", &mut content);
                    self.push_tool_result(call_id, output, images)?;
                }
                Block::Reasoning { .. } | Block::ToolUse { .. } => {}
            }
        }
        self.push_message("user", &mut content);
        Ok(())
    }

    fn push_tool_results(&mut self, msg: &Message) -> Result<(), ProviderError> {
        for block in &msg.blocks {
            if let Block::ToolResult { call_id, content, images, .. } = block {
                self.push_tool_result(call_id, content, images)?;
            }
        }
        Ok(())
    }

    fn push_tool_result(&mut self, call_id: &CallId, output: &str, images: &[ToolImage]) -> Result<(), ProviderError> {
        self.items.push(json!({
            "type": "function_call_output",
            "call_id": call_id.as_str(),
            "output": tool_images::responses(output, images, self.vision, self.images)?,
        }));
        Ok(())
    }

    fn push_assistant(&mut self, msg: &Message, phase: Option<&str>) -> Result<(), ProviderError> {
        let begin = self.items.len();
        let mut content = Vec::new();
        for block in &msg.blocks {
            match block {
                Block::Text { text } => content.push(json!({ "type": "output_text", "text": text })),
                Block::ToolUse { call_id, name, input, .. } => {
                    self.push_message("assistant", &mut content);
                    let arguments = serde_json::to_string(input).map_err(|err| ProviderError::Protocol {
                        message: format!("failed to serialize tool arguments: {err}"),
                    })?;
                    self.items.push(json!({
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
        self.push_message("assistant", &mut content);
        if let Some(phase) = phase {
            for message in self.items[begin..].iter_mut().filter(|item| item["type"] == "message") {
                message["phase"] = json!(phase);
            }
        }
        Ok(())
    }
}

fn input_text(text: &str) -> Value {
    json!({ "type": "input_text", "text": text })
}
