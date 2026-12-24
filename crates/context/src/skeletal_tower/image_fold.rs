//! Replaces images that are too old to stay in the window by their description.

use harness_types::message::{Block, Message, Role};

use crate::normalize_message;

/// 默认图片活跃窗口保留轮数（DESIGN 5.x：保留 3 轮后自动折叠）。
/// Default active-window retention turns for images before TTL folding.
pub const DEFAULT_IMAGE_TTL_TURNS: u64 = 3;

/// 图片 TTL 折叠（纯函数）：截图在活跃窗口保留 `image_ttl_turns`（默认 3）轮后，
/// 自动替换为 `[图片附件 #rev_short: 已在第 #seq 轮识别 -> 摘要]`；
/// `is_pinned == true` 的消息永不折叠图片，且折叠后同步清理失效的 `canonical_bytes_ref`。
///
/// Pure image TTL folding: images aged >= `image_ttl_turns` user turns on non-pinned messages
/// are replaced with `[图片附件 #rev_short: 已在第 #seq 轮识别 -> summary]` and clear `canonical_bytes_ref`.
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
                        let summary =
                            alt_text.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("已归档图像");
                        Block::Text {
                            text: format!("[图片附件 #{}: 已在第 #{} 轮识别 -> {}]", blob.rev_short, msg.seq, summary),
                        }
                    }
                    Block::ToolResult { call_id, content, is_error, artifact_ref, images } if !images.is_empty() => {
                        folded_any = true;
                        Block::ToolResult {
                            call_id,
                            content: crate::tool_images::folded(content, images),
                            is_error,
                            artifact_ref,
                            images: Vec::new(),
                        }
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
