//! The messages that are being written, put together from snapshots and deltas.

use harness_types::events::{LiveBlock, LiveBlockDelta, LiveFieldChange};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct LiveBlocks(HashMap<String, LiveBlock>);

pub(super) struct AppliedDelta<'a> {
    pub(super) block: &'a LiveBlock,
    pub(super) prev_text_len: usize,
    pub(super) prev_reasoning_len: usize,
    pub(super) text_replaced: bool,
    pub(super) reasoning_replaced: bool,
}

impl LiveBlocks {
    pub(super) fn snapshot(&mut self, params: &Value) -> Option<&LiveBlock> {
        let block = LiveBlock::deserialize(params).ok()?;
        let id = block.message_id.clone();
        Some(self.0.entry(id).insert_entry(block).into_mut())
    }

    pub(super) fn delta(&mut self, params: &Value) -> Option<&LiveBlock> {
        self.delta_applied(params).map(|a| a.block)
    }

    pub(super) fn delta_applied(&mut self, params: &Value) -> Option<AppliedDelta<'_>> {
        let delta = LiveBlockDelta::deserialize(params).ok()?;
        let block = self.0.get_mut(&delta.message_id)?;
        let prev_text_len = block.text.len();
        let prev_reasoning_len = block.reasoning.len();
        let text_replaced = matches!(delta.text, Some(LiveFieldChange::Replace(_)));
        let reasoning_replaced = matches!(delta.reasoning, Some(LiveFieldChange::Replace(_)));
        block.apply_delta(delta).then_some(AppliedDelta {
            block,
            prev_text_len,
            prev_reasoning_len,
            text_replaced,
            reasoning_replaced,
        })
    }

    pub(super) fn retire(&mut self, id: &str) {
        self.0.remove(id);
    }
}
