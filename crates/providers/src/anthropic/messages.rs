//! The conversation as messages.

use harness_types::{Block, Message, PreparedRequest, ProviderError, Role};
use serde_json::{json, Value};

use crate::{prefetched_text, resolve_image_base64, tool_images, ImageResolver};

pub(super) fn convert_anthropic_messages(
    req: &PreparedRequest,
    active_turn_start: usize,
    strip_client_before_active: bool,
    vision: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut wire: Vec<(&str, Vec<Value>)> = Vec::new();
    for (index, msg) in req.messages.iter().enumerate() {
        let mut content = Vec::new();
        let role = match msg.role {
            Role::System => continue,
            Role::User | Role::Tool => "user",
            Role::Assistant => {
                // The thinking of the running turn always stays.
                let strip = strip_client_before_active && index < active_turn_start && msg.complete;
                if !strip {
                    content.extend(replayed_thinking(msg, answered_by(msg, req)));
                }
                "assistant"
            }
        };
        for block in &msg.blocks {
            push_block(&mut content, block, vision, image_resolver)?;
        }
        if content.is_empty() {
            continue;
        }
        // Neighbours of the same role become one message (tool results), but every real user message stays on its own.
        match wire.last_mut() {
            Some((last, blocks)) if *last == role && !msg.starts_user_turn() => blocks.extend(content),
            _ => wire.push((role, content)),
        }
    }
    Ok(wire.into_iter().map(|(role, content)| json!({ "role": role, "content": content })).collect())
}

/// Whether the model that is asked now wrote this answer. `source` would not tell: it keeps the first choice when a
/// fallback answers.
fn answered_by(msg: &Message, req: &PreparedRequest) -> bool {
    msg.native_items.iter().any(|item| {
        item.kind == "request_backend"
            && item.payload["provider_id"] == req.provider_id.as_str()
            && item.payload["effective_model_id"] == req.model_id.as_str()
    })
}

/// The thinking of an answer as the API signed it: what was captured, or else the blocks. It is never made up. A server
/// that does not sign names an empty signature, and only the model that wrote such thinking (`own`) gets it back.
fn replayed_thinking(msg: &Message, own: bool) -> Vec<Value> {
    let captured = msg.native_items.iter().filter(|item| {
        item.backend == "anthropic"
            && match item.kind.as_str() {
                "thinking" => item.payload["signature"].as_str().is_some_and(|signature| own || !signature.is_empty()),
                "redacted_thinking" => item.payload["data"].is_string(),
                _ => false,
            }
    });
    let mut thinking: Vec<Value> = captured
        .map(|item| {
            let mut block = item.payload.clone();
            block["type"] = json!(item.kind);
            block
        })
        .collect();
    if thinking.is_empty() {
        thinking.extend(msg.blocks.iter().filter_map(|block| match block {
            Block::Reasoning { text, signature: Some(signature) } if !signature.is_empty() => {
                Some(json!({ "type": "thinking", "thinking": text, "signature": signature }))
            }
            _ => None,
        }));
    }
    thinking
}

/// Thinking is not among them: it goes in front of the message.
fn push_block(
    content: &mut Vec<Value>,
    block: &Block,
    vision: bool,
    images: Option<&dyn ImageResolver>,
) -> Result<(), ProviderError> {
    let text = |text: &str| json!({ "type": "text", "text": text });
    match block {
        Block::Reasoning { .. } => {}
        Block::Text { text: said } | Block::SystemSquash { summary: said, .. } => content.push(text(said)),
        Block::PrefetchedContext { slices } => {
            content.extend(slices.iter().map(|slice| text(&prefetched_text(slice))));
        }
        Block::HarnessNote { source, text: note } => {
            content.push(text(&harness_types::format_harness_note(source, note)));
        }
        Block::ToolUse { call_id, name, input, .. } => content.push(json!({
            "type": "tool_use",
            "id": call_id.as_str(),
            "name": name,
            "input": input,
        })),
        Block::ToolResult { call_id, content: output, is_error, images: shown, .. } => content.push(json!({
            "type": "tool_result",
            "tool_use_id": call_id.as_str(),
            "content": tool_images::anthropic(output, shown, vision, images)?,
            "is_error": is_error,
        })),
        Block::Image { blob, .. } => content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": blob.media_type,
                "data": resolve_image_base64(images, blob)?,
            }
        })),
    }
    Ok(())
}
