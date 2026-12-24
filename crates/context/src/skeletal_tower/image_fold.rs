//! Replaces images that are too old to stay in the window by their description.

use harness_types::message::{BlobRef, Block, Message, Role};

use crate::normalize_message;

/// User turns an image stays in the window.
pub const DEFAULT_IMAGE_TTL_TURNS: u64 = 3;

/// Replaces every image that is at least `image_ttl_turns` user turns old by a line of text. Pinned messages keep
/// their images. A changed message loses `canonical_bytes_ref`, because it no longer matches those bytes.
pub fn fold_expired_images(messages: &[Message], image_ttl_turns: u64) -> Vec<Message> {
    if messages.is_empty() {
        return Vec::new();
    }

    let mut msg_turn_ordinals = Vec::with_capacity(messages.len());
    let mut user_turns: u64 = 0;
    for msg in messages {
        // HarnessNote-only / PrefetchedContext-only synthetic user messages do not represent a new user turn.
        let counts_as_user_turn = msg.role == Role::User
            && msg.blocks.iter().any(|b| !matches!(b, Block::HarnessNote { .. } | Block::PrefetchedContext { .. }));
        if counts_as_user_turn {
            user_turns += 1;
        }
        msg_turn_ordinals.push(user_turns.saturating_sub(1));
    }
    let latest_turn = user_turns.saturating_sub(1);

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            let mut cloned = msg.clone();
            normalize_message(&mut cloned);
            if cloned.is_pinned {
                return cloned;
            }
            let age = latest_turn.saturating_sub(msg_turn_ordinals[idx]);
            if age < image_ttl_turns {
                return cloned;
            }
            let mut folded_any = false;
            cloned.blocks = cloned
                .blocks
                .into_iter()
                .map(|b| match b {
                    Block::Image { blob, alt_text } => {
                        folded_any = true;
                        Block::Text { text: folded_image_text(&blob, alt_text.as_deref(), msg.seq) }
                    }
                    Block::ToolResult { call_id, mut content, is_error, artifact_ref, images }
                        if !images.is_empty() =>
                    {
                        folded_any = true;
                        for image in images {
                            content.push_str(&format!("\n[截图已归档] {}", image.placeholder()));
                        }
                        Block::ToolResult { call_id, content, is_error, artifact_ref, images: Vec::new() }
                    }
                    other => other,
                })
                .collect();
            if folded_any {
                cloned.canonical_bytes_ref = None;
            }
            cloned
        })
        .collect()
}

/// What stays of an image that left the window.
pub(super) fn folded_image_text(blob: &BlobRef, alt_text: Option<&str>, seq: u64) -> String {
    let summary = alt_text.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("已归档图像");
    format!("[图片附件 #{}: 已在第 #{} 轮识别 -> {}]", blob.rev_short, seq, summary)
}
