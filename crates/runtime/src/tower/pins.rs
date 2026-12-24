//! Pins and notes: what the user or the model marked to be kept.

use harness_context::{normalize_newlines, LedgerNoteEntry, PinnedItem};
use harness_types::events::PinTargetKind;
use harness_types::message::Block;
use harness_types::{HarnessFeatures, Message, Role};

use super::hot_files::hot_file_path_key;
use super::TowerEngine;

impl TowerEngine {
    /// 切换 Pin 永驻状态并按最新状态重新锁定 Layer 3（保证 Pin 永驻且后续回合前缀稳定）。
    /// Toggle permanent Pin status across Layer 3 state and re-seal Layer 3 deterministically.
    pub fn toggle_pin(
        &mut self,
        features: &HarnessFeatures,
        window_messages: &mut [Message],
        target_kind: PinTargetKind,
        target_id: &str,
        pinned: bool,
    ) -> bool {
        let mut changed = false;
        match target_kind {
            PinTargetKind::Message => {
                // 同步更新当前窗口与已转入抽骨底座的历史消息，防止二次换窗时旧状态重钉或新 Pin 漏网。
                for msg in window_messages.iter_mut().chain(self.state.recent_skeletal_history.iter_mut()) {
                    if msg.id.0 == target_id && msg.is_pinned != pinned {
                        msg.is_pinned = pinned;
                        msg.canonical_bytes_ref = None;
                        changed = true;
                    }
                }
                if pinned {
                    if let Some(msg) = window_messages
                        .iter()
                        .chain(self.state.recent_skeletal_history.iter())
                        .find(|m| m.id.0 == target_id)
                        .cloned()
                    {
                        self.promote_pinned_message(&msg);
                        changed = true;
                    }
                } else {
                    let before = self.state.pinned_items.len();
                    self.state.pinned_items.retain(|p| !(p.kind == "message" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
            PinTargetKind::Note => {
                for note in &mut self.state.notes {
                    if note.id == target_id && note.is_pinned != pinned {
                        note.is_pinned = pinned;
                        changed = true;
                    }
                }
                if !pinned {
                    let before = self.state.pinned_items.len();
                    self.state.pinned_items.retain(|p| !(p.kind == "note" && p.id == target_id));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
            PinTargetKind::FileSlice => {
                let target_key = hot_file_path_key(target_id);
                for hf in &mut self.state.hot_files {
                    if hot_file_path_key(&hf.path_display) == target_key && hf.is_pinned != pinned {
                        hf.is_pinned = pinned;
                        changed = true;
                    }
                }
                if pinned {
                    if !self
                        .state
                        .pinned_items
                        .iter()
                        .any(|p| p.kind == "file_slice" && hot_file_path_key(&p.id) == target_key)
                    {
                        self.state.pinned_items.push(PinnedItem {
                            id: target_id.to_string(),
                            kind: "file_slice".to_string(),
                            title: target_id.to_string(),
                            content: target_id.to_string(),
                            source_seq: None,
                        });
                        changed = true;
                    }
                } else {
                    let before = self.state.pinned_items.len();
                    self.state
                        .pinned_items
                        .retain(|p| !(p.kind == "file_slice" && hot_file_path_key(&p.id) == target_key));
                    if self.state.pinned_items.len() != before {
                        changed = true;
                    }
                }
            }
        }

        // 仅在当前 epoch 尚未锁定 Layer 3 时才构建；窗口期已锁定则保持静态前缀不被中途打破。
        // Preserve intra-epoch cache prefix stability: only build if Layer 3 is not yet sealed.
        if features.enable_skeletal_handoff && self.state.sealed_layer3_text.is_none() {
            self.rebuild_sealed_layer3(features, window_messages);
        } else if !features.enable_skeletal_handoff && changed {
            self.epoch_prefix = None;
        }
        changed
    }

    /// 新增或更新账本笔记条目（按 id 幂等更新）。
    /// Insert or update a ledger note entry by id.
    pub fn upsert_note(&mut self, note: LedgerNoteEntry) {
        if let Some(existing) = self.state.notes.iter_mut().find(|n| n.id == note.id) {
            *existing = note;
        } else {
            self.state.notes.push(note);
        }
    }

    pub(super) fn promote_pinned_message(&mut self, msg: &Message) {
        if self.state.pinned_items.iter().any(|p| p.kind == "message" && p.id == msg.id.0) {
            return;
        }
        let mut text_parts = Vec::new();
        for b in &msg.blocks {
            match b {
                Block::Text { text } => {
                    let norm = normalize_newlines(text.trim());
                    if !norm.is_empty() {
                        text_parts.push(norm);
                    }
                }
                Block::SystemSquash { summary, .. } => {
                    let norm = normalize_newlines(summary.trim());
                    if !norm.is_empty() {
                        text_parts.push(norm);
                    }
                }
                Block::Image { blob, alt_text } => {
                    let alt = alt_text.as_deref().unwrap_or("已钉住图像");
                    text_parts.push(format!("[📌 图像 #{}: {}]", blob.rev_short, alt));
                }
                _ => {}
            }
        }
        let content = if text_parts.is_empty() { msg.skeletal_summary.clone() } else { text_parts.join(" ") };
        let role_tag = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool => "tool",
        };
        self.state.pinned_items.push(PinnedItem {
            id: msg.id.0.clone(),
            kind: "message".to_string(),
            title: format!("{} #{}", role_tag, msg.seq),
            content,
            source_seq: Some(msg.seq),
        });
    }
}
