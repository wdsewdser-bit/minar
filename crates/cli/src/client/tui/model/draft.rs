//! The text in the input, and the texts that wait in the other sessions.

use super::State;

impl State {
    pub fn insert_input(&mut self, text: &str) {
        self.input.insert_str(self.input_cursor, text);
        self.input_cursor += text.len();
    }

    /// Puts in a text from the clipboard. Terminals on Linux and macOS send its line ends as carriage returns.
    pub fn paste(&mut self, text: &str) {
        self.insert_input(&text.replace("\r\n", "\n").replace('\r', "\n"));
    }

    pub fn move_input_left(&mut self) {
        if let Some((i, _)) = self.input[..self.input_cursor].char_indices().next_back() {
            self.input_cursor = i;
        }
    }

    pub fn move_input_right(&mut self) {
        if let Some(c) = self.input[self.input_cursor..].chars().next() {
            self.input_cursor += c.len_utf8();
        }
    }

    pub fn move_input_to_line_start(&mut self) {
        self.input_cursor = self.input[..self.input_cursor].rfind('\n').map_or(0, |i| i + 1);
    }

    pub fn move_input_to_line_end(&mut self) {
        let rest = &self.input[self.input_cursor..];
        self.input_cursor += rest.find('\n').unwrap_or(rest.len());
    }

    pub fn delete_input(&mut self) {
        if self.input_cursor < self.input.len() {
            self.input.remove(self.input_cursor);
        }
    }

    pub fn backspace_input(&mut self) {
        if self.input_cursor > 0 {
            self.move_input_left();
            self.delete_input();
        }
    }

    pub fn clear_input(&mut self) {
        self.input.clear();
        self.input_cursor = 0;
        if let Some(id) = &self.selected {
            self.drafts.remove(id);
        }
    }

    /// Shows the session this many places further in the list, round at its ends.
    pub fn select(&mut self, offset: isize) {
        if self.order.is_empty() {
            return;
        }
        let current = self.order.iter().position(|id| Some(id) == self.selected.as_ref()).unwrap_or(0);
        let next = self.order[(current as isize + offset).rem_euclid(self.order.len() as isize) as usize].clone();
        self.switch_selected(Some(next));
    }

    pub fn switch_selected(&mut self, next: Option<String>) {
        if self.selected == next {
            return;
        }
        if let Some(prev) = self.selected.as_ref() {
            if self.input.is_empty() {
                self.drafts.remove(prev);
            } else {
                self.drafts.insert(prev.clone(), (std::mem::take(&mut self.input), self.input_cursor));
            }
        }
        (self.input, self.input_cursor) = next.as_ref().and_then(|id| self.drafts.get(id)).cloned().unwrap_or_default();
        self.selected = next;
        self.scroll = 0;
    }

    /// A text that was written while no session was selected goes to the next one that has no draft.
    pub(super) fn select_preserving_unassigned_draft(&mut self, next: Option<String>) {
        let unassigned = self.selected.is_none() && !self.input.is_empty();
        if unassigned && next.as_ref().is_some_and(|id| !self.drafts.contains_key(id)) {
            self.selected = next;
            self.scroll = 0;
        } else {
            self.switch_selected(next);
        }
    }

    pub(super) fn remove_session(&mut self, id: &str) {
        self.sessions.remove(id);
        self.order.retain(|other| other != id);
        self.drafts.remove(id);
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
            self.approval_focus = None;
            self.input.clear();
            self.input_cursor = 0;
            self.switch_selected(self.order.first().cloned());
            self.notice = "Session deleted".into();
        }
    }
}
