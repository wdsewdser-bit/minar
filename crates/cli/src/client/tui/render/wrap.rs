//! Breaks styled text into lines of a given width.

use crate::client::text::width;
use ratatui::{
    style::Style,
    text::{Line, Span},
};

/// Marks that do not begin a line.
const CLOSING: &str = "，。、；：？！）】》」』”’…,.;:?!)]}";

struct Cell {
    symbol: String,
    style: Style,
    width: usize,
}

/// Text with what stands before its first line and before the lines it goes on with.
#[derive(Default)]
pub(super) struct Block {
    pub first: Vec<Span<'static>>,
    pub rest: Vec<Span<'static>>,
    pub body: Vec<Span<'static>>,
    /// Breaks at the last cell and not between words, as for code.
    pub exact: bool,
}

impl Block {
    pub fn lines(self, cells: usize) -> Vec<Line<'static>> {
        let prefix = spans_width(&self.first).max(spans_width(&self.rest));
        let mut before = Some(self.first);
        wrap(&self.body, cells.saturating_sub(prefix), self.exact)
            .into_iter()
            .map(|body| {
                let mut spans = before.take().unwrap_or_else(|| self.rest.clone());
                spans.extend(body);
                Line::from(spans)
            })
            .collect()
    }
}

pub(super) fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// At least one line, which may be empty.
pub(in crate::client) fn wrap(spans: &[Span], cells: usize, exact: bool) -> Vec<Vec<Span<'static>>> {
    let limit = cells.max(2);
    let text: Vec<Cell> = spans
        .iter()
        .flat_map(|span| span.styled_graphemes(Style::default()))
        .map(|g| Cell { symbol: g.symbol.to_owned(), style: g.style, width: width(g.symbol) })
        .collect();
    let mut lines = Vec::new();
    let (mut start, mut used) = (0, 0);
    let mut word = None;
    let mut at = 0;
    while at < text.len() {
        let cell = &text[at];
        if at > start && may_break(&text[at - 1], cell) {
            word = Some(at);
        }
        let blank = !exact && cell.symbol == " ";
        if used + cell.width <= limit || blank {
            used += cell.width;
            at += 1;
            continue;
        }
        let end = word.take().filter(|_| !exact).unwrap_or(at);
        lines.push(joined(&text[start..end], !exact));
        start = end;
        at = end;
        used = 0;
    }
    lines.push(joined(&text[start..], false));
    lines
}

fn may_break(before: &Cell, after: &Cell) -> bool {
    let closes = |cell: &Cell| CLOSING.contains(cell.symbol.as_str());
    let starts_a_word = before.symbol == " " && after.symbol != " ";
    starts_a_word || ((before.width > 1 || after.width > 1) && after.symbol != " " && !closes(after))
}

fn joined(mut cells: &[Cell], trim_end: bool) -> Vec<Span<'static>> {
    while trim_end && cells.last().is_some_and(|cell| cell.symbol == " ") {
        cells = &cells[..cells.len() - 1];
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for cell in cells {
        match spans.last_mut().filter(|span| span.style == cell.style) {
            Some(span) => span.content.to_mut().push_str(&cell.symbol),
            None => spans.push(Span::styled(cell.symbol.clone(), cell.style)),
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_break_between_words_and_wide_characters_and_inside_a_long_word() {
        let cases: [(&str, usize, bool, &[&str]); 6] = [
            ("one two three", 7, false, &["one two", "three"]),
            ("中文，会话", 5, false, &["中", "文，", "会话"]),
            ("abcdefgh", 3, false, &["abc", "def", "gh"]),
            ("see abcdefgh", 5, false, &["see", "abcde", "fgh"]),
            ("a  b c", 3, true, &["a  ", "b c"]),
            ("", 5, false, &[""]),
        ];
        for (text, cells, exact, lines) in cases {
            let wrapped = wrap(&[Span::raw(text)], cells, exact);
            let texts: Vec<String> = wrapped.iter().map(|line| line.iter().map(|s| &*s.content).collect()).collect();
            assert_eq!(texts, lines, "{text}");
        }
    }
}
