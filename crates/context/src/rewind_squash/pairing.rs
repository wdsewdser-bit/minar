//! Finds cuts in a window that never separate a tool call from its result.

use std::collections::BTreeSet;

use harness_types::message::{Block, Message};

/// 计算不破坏 `ToolUse` / `ToolResult` 配对的后置截断 seq；返回 `None` 表示全部消息均归入后缀。
/// Find largest `t <= initial_through_seq` such that no message in `<= t` pairs with `> t`.
pub(super) fn compute_pairing_safe_suffix_cut(messages: &[Message], initial_through_seq: u64) -> Option<u64> {
    let mut through = Some(initial_through_seq);
    while let Some(t) = through {
        let mut pre_uses: BTreeSet<String> = BTreeSet::new();
        let mut pre_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq <= t) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        pre_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        pre_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let mut suffix_uses: BTreeSet<String> = BTreeSet::new();
        let mut suffix_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq > t) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        suffix_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        suffix_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let split_ids: BTreeSet<String> =
            pre_uses.intersection(&suffix_results).chain(pre_results.intersection(&suffix_uses)).cloned().collect();

        if split_ids.is_empty() {
            return Some(t);
        }

        let earliest_bad_seq = messages
            .iter()
            .filter(|m| m.seq <= t)
            .filter(|m| {
                m.blocks.iter().any(|b| match b {
                    Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => {
                        split_ids.contains(&call_id.0)
                    }
                    _ => false,
                })
            })
            .map(|m| m.seq)
            .min();

        match earliest_bad_seq {
            Some(0) | None => return None,
            Some(seq) => through = Some(seq - 1),
        }
    }
    None
}

/// 计算不破坏 `ToolUse` / `ToolResult` 配对的前置截断 seq；返回 `None` 表示前缀需为空（全部入折叠区间配对处理）。
/// Find largest `cut <= initial_cut` such that no ToolUse/ToolResult in `<= cut` has its partner in `(cut, through_seq]`.
pub(super) fn compute_pairing_safe_prefix_cut(messages: &[Message], initial_cut: u64, through_seq: u64) -> Option<u64> {
    let mut cut = Some(initial_cut);
    while let Some(c) = cut {
        let mut prefix_uses: BTreeSet<String> = BTreeSet::new();
        let mut prefix_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq <= c) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        prefix_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        prefix_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let mut interval_uses: BTreeSet<String> = BTreeSet::new();
        let mut interval_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq > c && m.seq <= through_seq) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        interval_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        interval_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        // 若前缀中的 ToolUse 在折叠区间有 ToolResult（或反之），则前缀边界割裂了工具配对
        let split_ids: BTreeSet<String> = prefix_uses
            .intersection(&interval_results)
            .chain(prefix_results.intersection(&interval_uses))
            .cloned()
            .collect();

        if split_ids.is_empty() {
            return Some(c);
        }

        let earliest_bad_seq = messages
            .iter()
            .filter(|m| m.seq <= c)
            .filter(|m| {
                m.blocks.iter().any(|b| match b {
                    Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => {
                        split_ids.contains(&call_id.0)
                    }
                    _ => false,
                })
            })
            .map(|m| m.seq)
            .min();

        match earliest_bad_seq {
            Some(0) | None => return None,
            Some(seq) => cut = Some(seq - 1),
        }
    }
    None
}
