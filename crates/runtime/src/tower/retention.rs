//! Picks the messages that stay word for word in the next window.

use std::collections::BTreeSet;

use harness_context::skeletal_tower::has_skeleton;
use harness_types::message::Block;
use harness_types::{Message, MessageId, Provenance, Role};

fn is_job_notification_message(msg: &Message) -> bool {
    msg.role == Role::User
        && msg.native_items.iter().any(|item| item.backend == "harness" && item.kind == "job_notification")
}

/// Keep only the latest background notices: replies and the ledger already state what came of older ones.
const RECENT_NOTICES: usize = 5;

pub(super) fn without_old_notices(messages: &[Message]) -> Vec<Message> {
    let mut left = RECENT_NOTICES;
    let mut kept: Vec<Message> = messages
        .iter()
        .rev()
        .filter(|msg| {
            if msg.is_pinned || !is_job_notification_message(msg) {
                return true;
            }
            let keep = left > 0;
            left = left.saturating_sub(1);
            keep
        })
        .cloned()
        .collect();
    kept.reverse();
    kept
}

/// Keep only what the tower can render: raw tool output has no skeleton, so nothing would ever
/// evict it and every later snapshot would store it again.
pub(super) fn stays_in_skeletal_history(msg: &Message) -> bool {
    msg.is_pinned || has_skeleton(msg)
}

fn is_active_turn_trigger(msg: &Message) -> bool {
    msg.is_real_user_input()
        || is_job_notification_message(msg)
        || (msg.role == Role::User
            && matches!(msg.source, Provenance::CoreSynthetic)
            && msg.blocks.iter().any(|b| matches!(b, Block::Text { .. } | Block::Image { .. })))
}

/// Note on a turn trigger kept across an in-turn rollover so the model resumes instead of restarting.
pub(crate) const RESUMED_TURN_TRIGGER_NOTE: &str = "[Harness 换窗说明] 上面是本回合开始时的请求，不是新消息。前面的窗口已经处理过它并执行了若干步骤（做过什么见上下文里的任务账本，最后一步及其结果在下方）。不要从头重做、不要重读已读过的文件，从最后一步之后接着做。";

/// Annotate the kept turn trigger when earlier steps of the same turn were dropped from the window.
fn mark_resumed_turn_trigger(source: &[Message], retained: &mut [Message]) {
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
        // An earlier version worded the note differently.
        let already =
            msg.blocks.iter().any(|b| matches!(b, Block::Text { text } if text.starts_with("[Harness 换窗说明]")));
        if !already {
            msg.blocks.push(Block::Text { text: RESUMED_TURN_TRIGGER_NOTE.to_string() });
        }
    }
}

/// What an API conversation goes on with after a handoff: the message that started the active turn (the user's, a job
/// notification or a synthetic continuation) and the last tool exchange of that turn. Never an old question that was
/// already answered, a tool result without its call, or an assistant message first.
pub(super) fn retain_for_api(window: &[Message]) -> Vec<Message> {
    let mut keep = vec![false; window.len()];
    let last_user = |from: usize| window[from..].iter().rposition(|m| m.role == Role::User).map(|idx| from + idx);
    let trigger = window.iter().rposition(is_active_turn_trigger).or_else(|| last_user(0));
    if let Some(trigger) = trigger {
        keep[trigger] = true;
    }
    let from = trigger.unwrap_or(0);
    if !keep_last_tool_exchange(window, from, &mut keep) {
        // No tool has run yet, but notes for the model may have arrived behind the trigger.
        if let Some(note) = last_user(from).filter(|&note| Some(note) != trigger) {
            keep[note..].fill(true);
        }
    }
    finish_retained(window, keep)
}

/// What a delegation session goes on with: every pinned brief and the last tool exchange.
pub(super) fn retain_for_delegation(history: &[Message]) -> Vec<Message> {
    let mut keep: Vec<bool> = history.iter().map(|msg| msg.is_pinned).collect();
    keep_last_tool_exchange(history, 0, &mut keep);
    finish_retained(history, keep)
}

/// Keeps the last tool result behind `from` with the results of the same parallel batch and everything after it.
fn keep_last_tool_exchange(messages: &[Message], from: usize, keep: &mut [bool]) -> bool {
    let Some(last) = messages[from..].iter().rposition(|m| m.role == Role::Tool) else {
        return false;
    };
    let mut first = from + last;
    while first > from && messages[first - 1].role == Role::Tool {
        first -= 1;
    }
    keep[first..].fill(true);
    true
}

/// Turns a choice of messages into a valid start of a window: a tool call and its result stay together or go together,
/// and the first message is a user message.
fn finish_retained(source: &[Message], mut keep: Vec<bool>) -> Vec<Message> {
    let matched = keep_tool_partners(source, &mut keep);
    let needs_user = |msg: &Message| matches!(msg.role, Role::Assistant | Role::Tool);
    if let Some(first) = keep.iter().position(|&kept| kept).filter(|&first| needs_user(&source[first])) {
        let before = &source[..first];
        let user = before
            .iter()
            .rposition(is_active_turn_trigger)
            .or_else(|| before.iter().rposition(|m| m.role == Role::User));
        if let Some(user) = user {
            keep[user] = true;
        }
    }

    let mut retained: Vec<Message> = source
        .iter()
        .zip(&keep)
        .filter(|(_, kept)| **kept)
        .filter_map(|(msg, _)| without_unmatched_calls(msg, &matched))
        .collect();
    // Providers refuse a window that starts with the assistant.
    if let Some(first) = retained.first().filter(|first| needs_user(first)) {
        retained.insert(0, continuation_anchor(first.seq.saturating_sub(1)));
    }
    mark_resumed_turn_trigger(source, &mut retained);
    retained
}

fn call_id(block: &Block) -> Option<&str> {
    match block {
        Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => Some(&call_id.0),
        _ => None,
    }
}

/// Keeps the other half of every kept call and result as well. Returns the ids of the complete exchanges.
fn keep_tool_partners<'a>(source: &'a [Message], keep: &mut [bool]) -> BTreeSet<&'a str> {
    // A partner can bring further calls along, so repeat until nothing changes.
    loop {
        let (mut uses, mut results) = (BTreeSet::new(), BTreeSet::new());
        for block in source.iter().zip(&*keep).filter(|(_, kept)| **kept).flat_map(|(msg, _)| &msg.blocks) {
            match block {
                Block::ToolUse { call_id, .. } => uses.insert(call_id.0.as_str()),
                Block::ToolResult { call_id, .. } => results.insert(call_id.0.as_str()),
                _ => false,
            };
        }
        let is_half = |id: &str| uses.contains(id) != results.contains(id);
        let mut added = false;
        for (msg, kept) in source.iter().zip(keep.iter_mut()) {
            if !*kept && msg.blocks.iter().filter_map(call_id).any(is_half) {
                *kept = true;
                added = true;
            }
        }
        if !added {
            return uses.intersection(&results).copied().collect();
        }
    }
}

fn without_unmatched_calls(msg: &Message, matched: &BTreeSet<&str>) -> Option<Message> {
    let mut msg = msg.clone();
    let before = msg.blocks.len();
    msg.blocks.retain(|block| call_id(block).is_none_or(|id| matched.contains(id)));
    if msg.blocks.len() != before {
        msg.canonical_bytes_ref = None;
    }
    (!msg.blocks.is_empty()).then_some(msg)
}

fn continuation_anchor(seq: u64) -> Message {
    Message {
        id: MessageId(format!("handoff-continuation-anchor-{seq}")),
        seq,
        role: Role::User,
        blocks: vec![Block::Text { text: "[Continuation after context handoff]".to_string() }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}
