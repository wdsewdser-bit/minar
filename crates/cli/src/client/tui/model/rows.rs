//! The rows of one message. Its text and its thinking come in up to three ways: as live deltas, as
//! durable parts and as a whole. Each adds only what the others did not show yet.

use super::{Row, Session};
use crate::client::{live_blocks::AppliedDelta, string};
use serde_json::Value;

/// Whether a row shows this message. An answer has one more row after each tool.
pub(super) fn is_part_of(row_id: &str, message: &str) -> bool {
    row_id.strip_prefix(message).is_some_and(|rest| rest.is_empty() || rest.starts_with(":part:"))
}

pub(super) fn message_of(row_id: &str) -> &str {
    row_id.split_once(":part:").map_or(row_id, |(message, _)| message)
}

impl Session {
    pub(super) fn is_finalized(&self, message: &str) -> bool {
        self.rows.iter().any(|row| row.finalized && is_part_of(&row.id, message))
    }

    /// How much of the text of an answer its rows show.
    pub(super) fn shown_length(&self, message: &str) -> usize {
        self.texts.get(message).map_or(0, String::len)
    }

    /// Puts a prompt, a tool or a notice on the screen, or changes it there.
    pub(super) fn set_row(&mut self, id: &str, kind: &str, text: &str, finalized: bool, seq: Option<u64>) {
        if let Some(seq) = seq {
            self.row_seqs.entry(id.to_owned()).or_insert(seq);
        }
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
            if kind == super::NOTICE {
                kind.clone_into(&mut row.kind);
            }
            text.clone_into(&mut row.text);
            row.finalized |= finalized;
        } else {
            let (id, kind, text) = (id.to_owned(), kind.to_owned(), text.to_owned());
            self.rows.push(Row { id, kind, text, finalized, ..Row::default() });
        }
    }

    /// Adds text to the last row when that one belongs to this answer, and else starts a new row.
    fn append(&mut self, message: &str, text: &str, seq: Option<u64>) {
        let has_first = self.rows.iter().any(|row| row.id == message);
        if text.is_empty() && has_first {
            return;
        }
        let last = self.rows.last_mut().filter(|row| row.kind == "assistant" && is_part_of(&row.id, message));
        if let Some(last) = last {
            last.text.push_str(text);
            return;
        }
        let id = if has_first { format!("{message}:part:{}", self.rows.len()) } else { message.to_owned() };
        if let Some(seq) = seq {
            self.row_seqs.entry(id.clone()).or_insert(seq);
        }
        self.rows.push(Row { id, kind: "assistant".into(), text: text.to_owned(), ..Row::default() });
    }

    /// Shows this text of an answer: adds what is new, or replaces a text that is another one.
    pub(super) fn set_text(&mut self, message: &str, text: &str, finalized: bool, seq: Option<u64>) {
        let shown = self.texts.entry(message.to_owned()).or_default();
        if let Some(new) = text.strip_prefix(shown.as_str()) {
            shown.push_str(new);
            self.append(message, new, seq);
        } else if finalized && shown.trim_end().ends_with(text.trim_end()) {
            // The whole message has only its last step; the rows show all of them.
        } else if finalized || !shown.starts_with(text) {
            text.clone_into(shown);
            let mut rows = self.rows.iter_mut().filter(|row| is_part_of(&row.id, message));
            match (rows.next(), rows.next()) {
                (Some(only), None) => text.clone_into(&mut only.text),
                _ => self.append(message, text, seq),
            }
        }
    }

    pub(super) fn set_reasoning(&mut self, message: &str, reasoning: &str) {
        if !reasoning.is_empty() {
            self.replace_reasoning(message, reasoning);
        }
    }

    pub(super) fn replace_reasoning(&mut self, message: &str, reasoning: &str) {
        if let Some(first) = self.rows.iter_mut().find(|row| row.id == message) {
            reasoning.clone_into(&mut first.reasoning);
        }
    }

    pub(super) fn finish_message(&mut self, message: &str) {
        for row in self.rows.iter_mut().filter(|row| is_part_of(&row.id, message)) {
            row.finalized = true;
        }
        self.update_history(message);
    }

    /// Shows all of an answer whose event had only the start of the text.
    pub(super) fn show_whole_answer(&mut self, message: &str, text: &str) {
        let shown = self.texts.get(message);
        let mut rows = self.rows.iter_mut().filter(|row| is_part_of(&row.id, message));
        match (rows.next(), rows.next()) {
            (Some(only), None) => {
                text.clone_into(&mut only.text);
                self.texts.insert(message.to_owned(), text.to_owned());
            }
            // Several rows share the text: it can only go on after the last one.
            (Some(_), Some(_)) if !shown.is_some_and(|shown| shown.len() < text.len() && text.starts_with(shown)) => {}
            _ => {
                self.set_text(message, text, true, None);
                self.finish_message(message);
            }
        }
    }

    pub(super) fn live_delta(&mut self, delta: &AppliedDelta<'_>) {
        let block = delta.block;
        let id = block.message_id.as_str();
        if self.shown_length(id) == delta.prev_text_len {
            let new = &block.text[delta.prev_text_len..];
            self.texts.entry(id.to_owned()).or_default().push_str(new);
            self.append(id, new, None);
        } else {
            self.set_text(id, &block.text, false, None);
        }

        let new = &block.reasoning[delta.prev_reasoning_len..];
        if new.is_empty() {
            return;
        }
        self.append(id, "", None);
        let Some(first) = self.rows.iter_mut().find(|row| row.id == id) else { return };
        if first.reasoning.len() == delta.prev_reasoning_len {
            first.reasoning.push_str(new);
        } else if !first.reasoning.starts_with(&block.reasoning) {
            block.reasoning.clone_into(&mut first.reasoning);
        }
    }

    pub(super) fn message_part(&mut self, data: &Value, seq: Option<u64>) {
        let id = string(data, "message_id");
        let text = data["text"].as_str().unwrap_or("");
        if id.is_empty() || text.is_empty() || self.is_finalized(&id) {
            return;
        }
        match data["kind"].as_str() {
            Some("text") => self.text_part(&id, data["step_id"].as_str().unwrap_or(""), text, seq),
            Some("reasoning") => self.reasoning_part(&id, text, seq),
            _ => {}
        }
    }

    fn text_part(&mut self, message: &str, step: &str, text: &str, seq: Option<u64>) {
        let new_step = !step.is_empty()
            && self.part_last_step.insert(message.to_owned(), step.to_owned()).is_some_and(|last| last != step);
        let parts = self.part_texts.entry(message.to_owned()).or_default();
        let before = parts.len();
        let new_line = new_step && !parts.is_empty() && !parts.ends_with('\n');
        if new_line {
            parts.push('\n');
        }
        parts.push_str(text);

        let shown = self.texts.entry(message.to_owned()).or_default();
        if shown.len() == before {
            shown.push_str(&parts[before..]);
            // A row that a tool separates from the last one needs no new line before its text.
            let goes_on = self.rows.last().is_some_and(|row| row.kind == "assistant" && is_part_of(&row.id, message));
            if new_line && goes_on {
                self.append(message, "\n", seq);
            }
            self.append(message, text, seq);
        } else if let Some(rest) = parts.strip_prefix(shown.as_str()).filter(|rest| !rest.is_empty()) {
            let rest = rest.to_owned();
            shown.push_str(&rest);
            self.append(message, &rest, seq);
        }
    }

    fn reasoning_part(&mut self, message: &str, text: &str, seq: Option<u64>) {
        self.append(message, "", seq);
        let parts = self.part_reasonings.entry(message.to_owned()).or_default();
        let before = parts.len();
        parts.push_str(text);
        let Some(first) = self.rows.iter_mut().find(|row| row.id == message) else { return };
        if first.reasoning.len() == before {
            first.reasoning.push_str(text);
        } else if let Some(rest) = parts.strip_prefix(first.reasoning.as_str()) {
            first.reasoning.push_str(rest);
        }
    }
}
