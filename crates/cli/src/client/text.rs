//! Text as a terminal measures it: wide characters take two cells.

use super::clean;
use ratatui::{style::Style, text::Span};

pub(super) fn width(text: &str) -> usize {
    Span::raw(text).width()
}

/// The text as it is drawn. A terminal has no fixed width for a tab.
pub(super) fn shown(text: &str) -> String {
    clean(text).replace('\t', "    ")
}

pub(super) fn first_grapheme(text: &str) -> usize {
    Span::raw(text).styled_graphemes(Style::default()).next().map_or(0, |g| g.symbol.len())
}

pub(super) fn last_grapheme(text: &str) -> usize {
    Span::raw(text).styled_graphemes(Style::default()).last().map_or(0, |g| g.symbol.len())
}

/// The text in at most this many cells. A text that is cut ends in "…".
pub(super) fn fit(text: &str, cells: usize) -> String {
    if width(text) <= cells {
        return text.to_owned();
    }
    let mut kept = String::new();
    let mut used = 1;
    for grapheme in Span::raw(text).styled_graphemes(Style::default()) {
        used += width(grapheme.symbol);
        if used > cells {
            break;
        }
        kept.push_str(grapheme.symbol);
    }
    if cells > 0 {
        kept.push('…');
    }
    kept
}

pub(super) fn pad(text: &str, cells: usize) -> String {
    let text = fit(text, cells);
    let missing = cells - width(&text);
    text + &" ".repeat(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_characters_are_cut_and_padded_by_cells() {
        for (text, cells, cut) in
            [("中文会话", 8, "中文会话"), ("中文会话", 7, "中文会…"), ("中文会话", 6, "中文…"), ("ab", 0, "")]
        {
            assert_eq!(fit(text, cells), cut);
            assert_eq!(width(&pad(text, cells)), cells);
        }
    }
}
