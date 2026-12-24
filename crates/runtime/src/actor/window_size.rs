//! Estimates how much a request takes, in bytes and tokens, without building it.

use super::*;

pub(super) struct CountingWriter(u64);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Approximate JSON length of `value`, without formatting numbers or escapes.
fn rough_json_len(value: &Value) -> u64 {
    match value {
        Value::Null | Value::Bool(_) => 5,
        Value::Number(_) => 8,
        Value::String(text) => 2 + text.len() as u64,
        Value::Array(items) => 2 + items.iter().map(|item| 1 + rough_json_len(item)).sum::<u64>(),
        Value::Object(fields) => {
            2 + fields.iter().map(|(key, field)| 4 + key.len() as u64 + rough_json_len(field)).sum::<u64>()
        }
    }
}

/// Fast zero-allocation window JSON byte estimator; only runs a zero-alloc streaming JSON count
/// when the rough size approaches the 20 MiB byte cap (>= 3 MiB), eliminating per-step `to_vec`.
pub(super) fn estimate_serialized_window_bytes(messages: &[Message]) -> u64 {
    const EXACT_COUNT_THRESHOLD: u64 = 3 * 1024 * 1024;
    let mut rough: u64 = 2;
    for msg in messages {
        rough = rough
            .saturating_add(256)
            .saturating_add(msg.id.0.len() as u64)
            .saturating_add(msg.skeletal_summary.len() as u64);
        for block in &msg.blocks {
            rough = rough.saturating_add(match block {
                Block::Text { text } => 32 + text.len() as u64,
                Block::Reasoning { text, signature } => {
                    48 + text.len() as u64 + signature.as_deref().map_or(0, |s| s.len() as u64)
                }
                Block::ToolUse { call_id, name, input, rationale, .. } => {
                    128 + call_id.0.len() as u64
                        + name.len() as u64
                        + rough_json_len(input)
                        + rationale.as_deref().map_or(0, |r| r.len() as u64)
                }
                Block::ToolResult { call_id, content, images, .. } => {
                    64 + call_id.0.len() as u64 + content.len() as u64 + (images.len() as u64) * 192
                }
                Block::Image { alt_text, .. } => 160 + alt_text.as_deref().map_or(0, |a| a.len() as u64),
                Block::PrefetchedContext { slices } => slices
                    .iter()
                    .map(|s| 64 + s.path.len() as u64 + s.verbatim_lines.len() as u64 + s.reason.len() as u64)
                    .sum(),
                Block::SystemSquash { summary, .. } => 48 + summary.len() as u64,
                Block::HarnessNote { source, text } => 48 + source.len() as u64 + text.len() as u64,
            });
        }
        for item in &msg.native_items {
            rough = rough.saturating_add(
                64 + item.backend.len() as u64 + item.kind.len() as u64 + rough_json_len(&item.payload),
            );
        }
        for note in &msg.extracted_notes {
            rough = rough.saturating_add(64 + note.content.len() as u64);
        }
    }
    if rough < EXACT_COUNT_THRESHOLD {
        return rough;
    }
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, messages).map(|()| counter.0).unwrap_or(u64::MAX)
}

pub(super) fn estimate_local_window_tokens(engine: Option<&TowerEngine>, window_messages: &[Message]) -> u64 {
    // A restart may not know the final provider prefix, but known message
    // blocks must have the same weights as assembly (including image refs).
    let msg_tokens: u64 = window_messages.iter().map(harness_context::estimate_message_tokens).sum();
    let layer3_tokens = engine.and_then(|e| e.state().sealed_layer3_text.as_deref()).map(estimate_tokens).unwrap_or(0);
    msg_tokens.saturating_add(layer3_tokens)
}

#[cfg(test)]
mod tests {
    use harness_types::NativeItem;

    use super::*;

    fn assistant_message(blocks: Vec<Block>, native_items: Vec<NativeItem>) -> Message {
        Message {
            id: MessageId::new("m1"),
            seq: 1,
            role: Role::Assistant,
            blocks,
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete: true,
            native_items,
        }
    }

    #[test]
    fn window_size_includes_tool_inputs_and_native_payloads() {
        // Above the size from which the window is counted exactly.
        let large = json!({"text": "x".repeat(4 * 1024 * 1024)});
        let call =
            Block::ToolUse { call_id: CallId::new("c1"), name: "write".into(), input: large.clone(), rationale: None };
        let native = NativeItem { backend: "claude-bridge".into(), kind: "message".into(), payload: large };
        for window in [vec![assistant_message(vec![call], vec![])], vec![assistant_message(vec![], vec![native])]] {
            let exact = serde_json::to_vec(&window).unwrap().len() as u64;
            assert_eq!(estimate_serialized_window_bytes(&window), exact);
        }
    }
}
