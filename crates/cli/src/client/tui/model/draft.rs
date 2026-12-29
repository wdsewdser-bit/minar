//! The text in the input, and the texts that wait in the other sessions.

use super::State;
use crate::client::{
    one_line,
    text::{first_grapheme, last_grapheme, shown, width},
};
use std::{ops::Range, sync::atomic::Ordering};

impl State {
    pub fn insert_input(&mut self, text: &str) {
        self.input.insert_str(self.input_cursor, text);
        self.input_cursor += text.len();
    }

    /// Puts in a text from the clipboard. Terminals on Linux and macOS send its line ends as carriage returns.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        match &mut self.chooser {
            Some(choice) => choice.set_filter(format!("{}{}", choice.filter, one_line(&text))),
            None => self.insert_input(&text),
        }
    }

    // A character may be several code points: a letter with its accent, an emoji with its modifiers.
    pub fn move_input_left(&mut self) {
        let line = self.input[..self.input_cursor].rsplit('\n').next().unwrap_or("");
        self.input_cursor = self.input_cursor.saturating_sub(last_grapheme(line).max(1));
    }

    pub fn move_input_right(&mut self) {
        self.input_cursor += self.next_grapheme();
    }

    /// How long the character at the cursor is. A line end counts as one.
    fn next_grapheme(&self) -> usize {
        let rest = &self.input[self.input_cursor..];
        let line = rest.split('\n').next().unwrap_or("");
        first_grapheme(line).max(usize::from(!rest.is_empty()))
    }

    /// The lines of the input as they are drawn, as places in its text. Each leaves a cell for the cursor.
    pub(in crate::client::tui) fn input_lines(&self, cells: usize) -> Vec<Range<usize>> {
        let limit = cells.saturating_sub(1).max(2);
        let mut lines = Vec::new();
        let mut start = 0;
        for line in self.input.split('\n') {
            let end = start + line.len();
            let (mut at, mut word, mut used, mut before_is_wide) = (start, start, 0, false);
            while at < end {
                let length = first_grapheme(&self.input[at..end]).max(1);
                let symbol = &self.input[at..at + length];
                let cells = width(&shown(symbol));
                if before_is_wide || cells > 1 || self.input[..at].ends_with(' ') {
                    word = at;
                }
                if used + cells > limit && symbol != " " {
                    let cut = if word > start { word } else { at };
                    lines.push(start..cut);
                    start = cut;
                    used = width(&shown(&self.input[cut..at]));
                }
                used += cells;
                before_is_wide = cells > 1;
                at += length;
            }
            lines.push(start..end);
            start = end + 1;
        }
        lines
    }

    /// The line and the cell of the cursor among these lines.
    pub(in crate::client::tui) fn cursor_place(&self, lines: &[Range<usize>]) -> (usize, usize) {
        let line = lines.iter().rposition(|line| line.start <= self.input_cursor).unwrap_or(0);
        (line, width(&shown(&self.input[lines[line].start..self.input_cursor])))
    }

    /// Moves the cursor this many drawn lines, or to the end of the text when there is no such line.
    pub(in crate::client::tui) fn move_input_line(&mut self, offset: isize) {
        let lines = self.input_lines(self.input_width.load(Ordering::Relaxed).into());
        let (line, cell) = self.cursor_place(&lines);
        let Some(target) = line.checked_add_signed(offset).filter(|line| *line < lines.len()) else {
            self.input_cursor = if offset < 0 { 0 } else { self.input.len() };
            return;
        };
        let Range { start, end } = lines[target];
        let mut at = start;
        while at < end {
            let next = at + first_grapheme(&self.input[at..end]).max(1);
            // The end of a line that goes on is the start of the next one.
            let is_next_line = next == end && lines.get(target + 1).is_some_and(|line| line.start == end);
            if width(&shown(&self.input[start..next])) > cell || is_next_line {
                break;
            }
            at = next;
        }
        self.input_cursor = at;
    }

    pub fn move_input_to_line_start(&mut self) {
        self.input_cursor = self.input[..self.input_cursor].rfind('\n').map_or(0, |i| i + 1);
    }

    pub fn move_input_to_line_end(&mut self) {
        let rest = &self.input[self.input_cursor..];
        self.input_cursor += rest.find('\n').unwrap_or(rest.len());
    }

    pub fn delete_input(&mut self) {
        let end = self.input_cursor + self.next_grapheme();
        self.input.replace_range(self.input_cursor..end, "");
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
