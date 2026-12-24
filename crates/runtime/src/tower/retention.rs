//! Picks the messages that stay word for word in the next window.

use std::collections::BTreeSet;

use harness_context::skeletal_tower::has_skeleton;
use harness_types::message::Block;
use harness_types::{Message, MessageId, Provenance, Role};

fn is_job_notification_message(msg: &Message) -> bool {
    msg.role == Role::User
        && msg.native_items.iter().any(|item| item.backend == "harness" && item.kind == "job_notification")
}

/// 骨架历史只留能渲染进塔的消息。工具原始输出没有骨架，永远不会被淘汰，却会让之后每回合的快照都再存一份。
/// Keep only what the tower can render: raw tool output has no skeleton, so nothing would ever
/// evict it and every later snapshot would store it again.
pub(super) fn stays_in_skeletal_history(msg: &Message) -> bool {
    msg.is_pinned || has_skeleton(msg)
}

pub(super) fn is_active_turn_trigger(msg: &Message) -> bool {
    msg.is_real_user_input()
        || is_job_notification_message(msg)
        || (msg.role == Role::User
            && matches!(msg.source, Provenance::CoreSynthetic)
            && msg.blocks.iter().any(|b| matches!(b, Block::Text { .. } | Block::Image { .. })))
}

/// 回合中途换窗保留的触发请求上的说明：请求已在前面窗口处理过，防止模型把它当新请求重做。
/// Note on a turn trigger kept across an in-turn rollover so the model resumes instead of restarting.
pub(crate) const RESUMED_TURN_TRIGGER_NOTE: &str = "[Harness 换窗说明] 上面是本回合开始时的请求，不是新消息。前面的窗口已经处理过它并执行了若干步骤（已执行步骤见上下文中的「已执行」列表，最后一步及其结果在下方）。不要从头重做、不要重读已读过的文件，从最后一步之后接着做。";

/// Annotate the kept turn trigger when earlier steps of the same turn were dropped from the window.
pub(super) fn mark_resumed_turn_trigger(source: &[Message], retained: &mut [Message]) {
    let kept: BTreeSet<&str> = retained.iter().map(|m| m.id.0.as_str()).collect();
    // Only the current turn's trigger; an older kept (pinned) request was answered in its own turn.
    let Some(t_idx) = source.iter().rposition(is_active_turn_trigger) else {
        return;
    };
    if !kept.contains(source[t_idx].id.0.as_str()) {
        return;
    }
    let dropped_steps = source[t_idx + 1..]
        .iter()
        .any(|m| matches!(m.role, Role::Assistant | Role::Tool) && !kept.contains(m.id.0.as_str()));
    if !dropped_steps {
        return;
    }
    let trigger_id = source[t_idx].id.clone();
    if let Some(msg) = retained.iter_mut().find(|m| m.id == trigger_id) {
        let already = msg.blocks.iter().any(|b| matches!(b, Block::Text { text } if text == RESUMED_TURN_TRIGGER_NOTE));
        if !already {
            msg.blocks.push(Block::Text { text: RESUMED_TURN_TRIGGER_NOTE.to_string() });
        }
    }
}

/// Close retained indices over `call_id` pairs, strip any still-unmatched ToolUse/ToolResult blocks,
/// and ensure the retained window never begins with `Role::Assistant` or `Role::Tool`.
pub(super) fn finalize_handoff_retained(source: &[Message], mut keep: Vec<bool>) -> Vec<Message> {
    if source.is_empty() || !keep.iter().any(|&k| k) {
        return Vec::new();
    }

    // Fixed-point closure on call_id across source messages so paired ToolUse/ToolResult travel together.
    loop {
        let mut kept_uses: BTreeSet<String> = BTreeSet::new();
        let mut kept_results: BTreeSet<String> = BTreeSet::new();
        for (idx, msg) in source.iter().enumerate() {
            if !keep[idx] {
                continue;
            }
            for block in &msg.blocks {
                match block {
                    Block::ToolUse { call_id, .. } => {
                        kept_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        kept_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }
        let unmatched: BTreeSet<String> = kept_uses.symmetric_difference(&kept_results).cloned().collect();
        if unmatched.is_empty() {
            break;
        }
        let mut added = false;
        for (idx, msg) in source.iter().enumerate() {
            if keep[idx] {
                continue;
            }
            if msg.blocks.iter().any(|b| match b {
                Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => unmatched.contains(&call_id.0),
                _ => false,
            }) {
                keep[idx] = true;
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    // Compute exact matched call_ids so any dangling ToolUse/ToolResult in source can never leak as an orphan.
    let mut all_uses: BTreeSet<String> = BTreeSet::new();
    let mut all_results: BTreeSet<String> = BTreeSet::new();
    for (idx, msg) in source.iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        for block in &msg.blocks {
            match block {
                Block::ToolUse { call_id, .. } => {
                    all_uses.insert(call_id.0.clone());
                }
                Block::ToolResult { call_id, .. } => {
                    all_results.insert(call_id.0.clone());
                }
                _ => {}
            }
        }
    }
    let matched_calls: BTreeSet<String> = all_uses.intersection(&all_results).cloned().collect();

    // Ensure the first kept message is never Role::Assistant or Role::Tool by pulling the closest preceding Role::User.
    if let Some(first_kept) = keep.iter().position(|&k| k) {
        if matches!(source[first_kept].role, Role::Assistant | Role::Tool) {
            if let Some(prev_user) = source[..first_kept]
                .iter()
                .rposition(is_active_turn_trigger)
                .or_else(|| source[..first_kept].iter().rposition(|m| m.role == Role::User))
            {
                keep[prev_user] = true;
            }
        }
    }

    let mut out: Vec<Message> = Vec::new();
    for (idx, msg) in source.iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        let mut cloned = msg.clone();
        let before = cloned.blocks.len();
        cloned.blocks.retain(|b| match b {
            Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => matched_calls.contains(&call_id.0),
            _ => true,
        });
        if cloned.blocks.len() != before {
            cloned.canonical_bytes_ref = None;
        }
        if !cloned.blocks.is_empty() {
            out.push(cloned);
        }
    }

    // Final safety net: if retained still starts with Assistant or Tool (no User message existed in source),
    // prepend a minimal synthetic User continuation anchor so providers never reject an Assistant-first window.
    if let Some(first) = out.first() {
        if matches!(first.role, Role::Assistant | Role::Tool) {
            let anchor_seq = first.seq.saturating_sub(1);
            out.insert(
                0,
                Message {
                    id: MessageId(format!("handoff-continuation-anchor-{anchor_seq}")),
                    seq: anchor_seq,
                    role: Role::User,
                    blocks: vec![Block::Text { text: "[Continuation after context handoff]".to_string() }],
                    extracted_notes: Vec::new(),
                    skeletal_summary: String::new(),
                    canonical_bytes_ref: None,
                    source: Provenance::CoreSynthetic,
                    is_pinned: false,
                    complete: true,
                    native_items: Vec::new(),
                },
            );
        }
    }

    out
}
