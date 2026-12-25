//! The conversation as messages. Thinking goes back as it was signed.

use harness_types::{Block, Message, ProviderError, Role};
use serde_json::{json, Value};

use crate::{prefetched_text, resolve_image_base64, ImageResolver};

pub(super) fn convert_anthropic_messages(
    messages: &[Message],
    active_turn_start: usize,
    strip_client_before_active: bool,
    vision: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut wire: Vec<Value> = Vec::new();

    for (msg_idx, msg) in messages.iter().enumerate() {
        let wire_role = match msg.role {
            Role::System => continue,
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
        };
        let is_real_user = msg.starts_user_turn();

        // Thinking of the active turn and its tool loop (msg_idx >= active_turn_start) stays, whatever msg.complete
        // says.
        let strip_this_msg = strip_client_before_active && msg_idx < active_turn_start && msg.complete;

        let mut blocks_out = Vec::new();

        if wire_role == "assistant" && !strip_this_msg {
            // Replay the captured native_items unchanged: thinking needs its signature, redacted_thinking goes as it
            // is.
            let mut replayed_native_thinking = false;
            for item in &msg.native_items {
                if item.backend != "anthropic" {
                    continue;
                }
                match item.kind.as_str() {
                    "thinking" => {
                        let has_sig =
                            item.payload.get("signature").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
                        if has_sig {
                            let mut obj = item.payload.clone();
                            if let Some(m) = obj.as_object_mut() {
                                m.insert("type".to_owned(), json!("thinking"));
                            }
                            blocks_out.push(obj);
                            replayed_native_thinking = true;
                        }
                    }
                    "redacted_thinking" if item.payload.get("data").and_then(Value::as_str).is_some() => {
                        let mut obj = item.payload.clone();
                        if let Some(m) = obj.as_object_mut() {
                            m.insert("type".to_owned(), json!("redacted_thinking"));
                        }
                        blocks_out.push(obj);
                        replayed_native_thinking = true;
                    }
                    _ => {}
                }
            }
            // Without them a Block::Reasoning is replayed only with a real signature; thinking without one is never
            // made up.
            if !replayed_native_thinking {
                for block in &msg.blocks {
                    if let Block::Reasoning { text, signature } = block {
                        if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                            blocks_out.push(json!({
                                "type": "thinking",
                                "thinking": text,
                                "signature": sig,
                            }));
                        }
                    }
                }
            }
        }

        for block in &msg.blocks {
            match block {
                Block::Text { text } => {
                    blocks_out.push(json!({ "type": "text", "text": text }));
                }
                Block::Reasoning { .. } => {}
                Block::ToolUse { call_id, name, input, .. } => {
                    blocks_out.push(json!({
                        "type": "tool_use",
                        "id": call_id.as_str(),
                        "name": name,
                        "input": input,
                    }));
                }
                Block::ToolResult { call_id, content, is_error, images, .. } => {
                    blocks_out.push(json!({
                        "type": "tool_result",
                        "tool_use_id": call_id.as_str(),
                        "content": crate::tool_images::anthropic(content, images, vision, image_resolver)?,
                        "is_error": is_error,
                    }));
                }
                Block::Image { blob, .. } => {
                    let b64 = resolve_image_base64(image_resolver, blob)?;
                    blocks_out.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": blob.media_type,
                            "data": b64,
                        }
                    }));
                }
                Block::PrefetchedContext { slices } => {
                    let texts = slices.iter().map(prefetched_text);
                    blocks_out.extend(texts.map(|text| json!({ "type": "text", "text": text })));
                }
                Block::SystemSquash { summary, .. } => {
                    blocks_out.push(json!({ "type": "text", "text": summary }));
                }
                Block::HarnessNote { source, text } => {
                    blocks_out.push(json!({
                        "type": "text",
                        "text": harness_types::format_harness_note(source, text),
                    }));
                }
            }
        }

        if blocks_out.is_empty() {
            continue;
        }

        // Neighbours of the same role become one message (tool results), but every real user message stays on its own.
        let can_merge =
            wire.last().and_then(|prev| prev.get("role").and_then(Value::as_str)) == Some(wire_role) && !is_real_user;
        if can_merge {
            if let Some(prev_content) =
                wire.last_mut().and_then(|prev| prev.get_mut("content")).and_then(Value::as_array_mut)
            {
                prev_content.extend(blocks_out);
                continue;
            }
        }

        wire.push(json!({
            "role": wire_role,
            "content": blocks_out,
        }));
    }

    Ok(wire)
}
