//! Which rows are on the screen after a revert, its undo, a handoff or a squash.

use super::{
    rows::{is_part_of, message_of},
    seq, Row, Session,
};
use serde_json::Value;
use std::collections::HashSet;

impl Session {
    /// Takes the rows of this message, as they are now, into the history.
    pub(super) fn update_history(&mut self, message: &str) {
        for row in self.rows.iter().filter(|row| is_part_of(&row.id, message)) {
            if let Some(old) = self.history_rows.iter_mut().find(|old| old.id == row.id) {
                old.clone_from(row);
            }
        }
    }

    fn save_history(&mut self) {
        for row in &self.rows {
            if let Some(old) = self.history_rows.iter_mut().find(|old| old.id == row.id) {
                old.clone_from(row);
            } else {
                self.history_rows.push(row.clone());
            }
        }
    }

    /// Shows the messages that are in the context of the model now. After a handoff the user still sees the others.
    pub(super) fn activate_context(&mut self, data: &Value) {
        self.save_history();
        let reason = data["reason"].as_str().unwrap_or("");
        let handoff = reason == "skeletal_handoff";
        let cut = seq(&data["through_seq"]);
        let Some(ids) = data["active_message_ids"].as_array() else {
            if let Some(cut) = cut.filter(|_| !handoff) {
                self.rows.retain(|row| self.row_seqs.get(&row.id).is_none_or(|seq| *seq <= cut));
                self.forget_other_messages();
            }
            return;
        };
        let active: HashSet<&str> = ids.iter().filter_map(Value::as_str).collect();
        if handoff {
            let messages = self.rows.iter().filter(|row| !row.is_note()).map(|row| message_of(&row.id));
            self.folded_message_ids.extend(messages.filter(|id| !active.contains(id)).map(str::to_owned));
            return;
        }

        let before_cut = |row: &Row| cut.is_none_or(|cut| self.row_seqs.get(&row.id).is_none_or(|seq| *seq <= cut));
        let is_shown = |row: &Row| {
            let message = message_of(&row.id);
            active.contains(message) || (self.folded_message_ids.contains(message) && before_cut(row))
        };
        let last_shown = self.history_rows.iter().rposition(|row| !row.is_note() && is_shown(row));
        // A squash takes answers away, but nothing that the user wrote.
        let keeps_prompts = reason == "rewind_squash";
        let stays = |(index, row): &(usize, &Row)| match (row.kind.as_str(), cut) {
            (_, Some(cut)) if row.is_note() => self.row_seqs.get(&row.id).is_some_and(|seq| *seq <= cut),
            (_, None) if row.is_note() => last_shown.is_some_and(|last| *index <= last),
            (kind, _) => is_shown(row) || (keeps_prompts && kind == "user" && before_cut(row)),
        };
        self.rows = self.history_rows.iter().enumerate().filter(stays).map(|(_, row)| row.clone()).collect();
        self.forget_other_messages();
    }

    fn forget_other_messages(&mut self) {
        let kept: HashSet<&str> =
            self.rows.iter().filter(|row| !row.is_note()).map(|row| message_of(&row.id)).collect();
        for texts in [&mut self.texts, &mut self.part_texts, &mut self.part_reasonings, &mut self.part_last_step] {
            texts.retain(|id, _| kept.contains(id.as_str()));
        }
    }
}
