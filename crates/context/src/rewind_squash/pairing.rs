//! Finds cuts in a window that never separate a tool call from its result.

use std::collections::BTreeSet;

use harness_types::message::{Block, Message};

/// The tool calls and the tool results of some messages, by call id.
struct ToolIds<'a> {
    calls: BTreeSet<&'a str>,
    results: BTreeSet<&'a str>,
}

impl<'a> ToolIds<'a> {
    fn of(messages: impl Iterator<Item = &'a Message>) -> Self {
        let mut ids = Self { calls: BTreeSet::new(), results: BTreeSet::new() };
        for block in messages.flat_map(|m| &m.blocks) {
            match block {
                Block::ToolUse { call_id, .. } => ids.calls.insert(&call_id.0),
                Block::ToolResult { call_id, .. } => ids.results.insert(&call_id.0),
                _ => continue,
            };
        }
        ids
    }
}

fn has_call_id(message: &Message, ids: &BTreeSet<&str>) -> bool {
    message.blocks.iter().any(|block| match block {
        Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => ids.contains(call_id.0.as_str()),
        _ => false,
    })
}

/// The last cut at or before `from` with no tool call on one side and its result on the other. Messages after
/// `through_seq` do not count. `None`: even the first message belongs to such a pair.
pub(super) fn pairing_safe_cut(messages: &[Message], from: u64, through_seq: u64) -> Option<u64> {
    let mut cut = from;
    loop {
        let before = ToolIds::of(messages.iter().filter(|m| m.seq <= cut));
        let after = ToolIds::of(messages.iter().filter(|m| m.seq > cut && m.seq <= through_seq));
        let split: BTreeSet<&str> = before
            .calls
            .intersection(&after.results)
            .chain(before.results.intersection(&after.calls))
            .copied()
            .collect();
        match messages.iter().filter(|m| m.seq <= cut && has_call_id(m, &split)).map(|m| m.seq).min() {
            None => return Some(cut),
            Some(0) => return None,
            Some(first_split) => cut = first_split - 1,
        }
    }
}

/// Keeps the partner of every tool call or result that is already kept.
pub(super) fn keep_tool_partners(messages: &[Message], keep: &mut [bool]) {
    loop {
        let kept = ToolIds::of(messages.iter().zip(keep.iter()).filter(|(_, keep)| **keep).map(|(m, _)| m));
        let unmatched: BTreeSet<&str> = kept.calls.symmetric_difference(&kept.results).copied().collect();
        let mut found = false;
        for (message, keep) in messages.iter().zip(keep.iter_mut()) {
            if !*keep && has_call_id(message, &unmatched) {
                *keep = true;
                found = true;
            }
        }
        if !found {
            return;
        }
    }
}
