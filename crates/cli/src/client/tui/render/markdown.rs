//! The part of Markdown that answers use, as lines for the terminal.

use super::{
    theme,
    wrap::{spans_width, wrap, Block},
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

pub(super) fn lines(text: &str, cells: usize) -> Vec<Line<'static>> {
    let source: Vec<&str> = text.trim_matches('\n').lines().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < source.len() {
        let line = source[at];
        if let Some(fence) = Fence::open(line) {
            at = code(&source, at + 1, &fence, cells, &mut out);
        } else if let Some(end) = table_end(&source, at) {
            table(&source[at..end], cells, &mut out);
            at = end;
        } else {
            if !(line.trim().is_empty() && out.last().is_some_and(|last: &Line| last.width() == 0)) {
                out.extend(paragraph(line, cells));
            }
            at += 1;
        }
    }
    out
}

struct Fence<'a> {
    indent: usize,
    mark: &'a str,
    language: &'a str,
}

impl<'a> Fence<'a> {
    fn open(line: &'a str) -> Option<Self> {
        let trimmed = line.trim_start();
        let first = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let rest = trimmed.trim_start_matches(first);
        let mark = &trimmed[..trimmed.len() - rest.len()];
        let is_fence = mark.len() >= 3 && !rest.contains('`');
        is_fence.then(|| Self { indent: line.len() - trimmed.len(), mark, language: rest.trim() })
    }

    fn is_closed_by(&self, line: &str) -> bool {
        let line = line.trim();
        line.starts_with(self.mark) && line.trim_start_matches(&self.mark[..1]).is_empty()
    }
}

/// Returns the line after the block. An answer that is still being written may not have closed it.
fn code(source: &[&str], start: usize, fence: &Fence, cells: usize, out: &mut Vec<Line<'static>>) -> usize {
    let end = source[start..].iter().position(|line| fence.is_closed_by(line)).map_or(source.len(), |n| start + n);
    let indent = " ".repeat(fence.indent);
    if !fence.language.is_empty() {
        out.push(Line::styled(format!("{indent}{}", fence.language), theme::quiet()));
    }
    let gutter = vec![Span::raw(indent), Span::styled("│ ", theme::quiet())];
    for line in &source[start..end] {
        let own = line.len() - line.trim_start().len();
        let body = vec![Span::raw(line[own.min(fence.indent)..].to_owned())];
        out.extend(Block { first: gutter.clone(), rest: gutter.clone(), body, exact: true }.lines(cells));
    }
    end + 1
}

fn paragraph(line: &str, cells: usize) -> Vec<Line<'static>> {
    let trimmed = line.trim_start();
    let indent = " ".repeat((line.len() - trimmed.len()).min(12));
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() >= 3 && ["-", "*", "_"].iter().any(|mark| compact.replace(mark, "").is_empty()) {
        return vec![Line::styled("─".repeat(cells.min(40)), theme::quiet())];
    }
    let level = trimmed.len() - trimmed.trim_start_matches('#').len();
    if let (1..=6, Some(title)) = (level, trimmed[level..].strip_prefix(' ')) {
        let style = if level < 3 { theme::accent().patch(theme::strong()) } else { theme::strong() };
        return Block { body: inline(title.trim_end_matches('#').trim(), style), ..Block::default() }.lines(cells);
    }
    if let Some(quote) = trimmed.strip_prefix('>') {
        let bar = vec![Span::raw(indent), Span::styled("▎ ", theme::quiet())];
        let body = inline(quote.trim_start(), Style::new().add_modifier(Modifier::ITALIC));
        return Block { first: bar.clone(), rest: bar, body, exact: false }.lines(cells);
    }
    let (marker, body) = list_item(trimmed).unwrap_or_default();
    let body = if marker.is_empty() { trimmed } else { body };
    let rest = vec![Span::raw(format!("{indent}{}", " ".repeat(Span::raw(&marker).width())))];
    let first = vec![Span::raw(indent), Span::styled(marker, theme::accent())];
    Block { first, rest, body: inline(body, Style::new()), exact: false }.lines(cells)
}

/// The mark of a list item as it is shown, and the text behind it.
fn list_item(line: &str) -> Option<(String, &str)> {
    if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|mark| line.strip_prefix(mark)) {
        let rest = rest.trim_start();
        let boxes = [("[ ] ", "☐ "), ("[x] ", "☑ "), ("[X] ", "☑ ")];
        let task = boxes.iter().find_map(|(mark, shown)| Some((*shown, rest.strip_prefix(mark)?)));
        let (mark, rest) = task.unwrap_or(("• ", rest));
        return Some((mark.to_owned(), rest));
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let rest = line[digits..].strip_prefix(". ").or_else(|| line[digits..].strip_prefix(") "))?;
    (1..=4).contains(&digits).then(|| (line[..digits + 2].to_owned(), rest.trim_start()))
}

fn cells_of(line: &str) -> Vec<String> {
    let line = line.trim().replace("\\|", "\u{1}");
    let line = line.strip_prefix('|').unwrap_or(&line);
    let line = line.strip_suffix('|').unwrap_or(line);
    line.split('|').map(|cell| cell.trim().replace('\u{1}', "|")).collect()
}

/// The line after a table that begins here.
fn table_end(source: &[&str], at: usize) -> Option<usize> {
    let rule = source.get(at + 1)?;
    let is_rule = rule.contains('|') && rule.contains("--") && rule.chars().all(|c| "|-: \t".contains(c));
    if !source[at].contains('|') || !is_rule {
        return None;
    }
    let rows = source[at + 2..].iter().take_while(|line| line.contains('|')).count();
    Some(at + 2 + rows)
}

fn table(source: &[&str], cells: usize, out: &mut Vec<Line<'static>>) {
    const GAP: usize = 2;
    const NARROWEST: usize = 6;
    let rules = cells_of(source[1]);
    let to_the_right =
        |column: usize| rules.get(column).is_some_and(|rule| rule.ends_with(':') && !rule.starts_with(':'));
    let rows: Vec<Vec<Vec<Span>>> = [source[0]]
        .iter()
        .chain(&source[2..])
        .enumerate()
        .map(|(row, line)| {
            let style = if row == 0 { theme::strong() } else { Style::new() };
            cells_of(line).iter().map(|cell| inline(cell, style)).collect()
        })
        .collect();
    let columns = rows[0].len();
    let mut widths: Vec<usize> = (0..columns)
        .map(|c| rows.iter().filter_map(|row| row.get(c)).map(|cell| spans_width(cell)).max().unwrap_or(0))
        .collect();
    let room = cells.saturating_sub(GAP * (columns - 1));
    if columns * NARROWEST > room && widths.iter().sum::<usize>() > room {
        for line in source {
            out.extend(Block { body: vec![Span::raw((*line).to_owned())], ..Block::default() }.lines(cells));
        }
        return;
    }
    while widths.iter().sum::<usize>() > room {
        let widest = widths.iter_mut().max().expect("a table has a column");
        *widest -= 1;
    }
    for (index, row) in rows.iter().enumerate() {
        let wrapped: Vec<_> = (0..columns)
            .map(|c| row.get(c).map_or_else(|| vec![Vec::new()], |cell| wrap(cell, widths[c], false)))
            .collect();
        for height in 0..wrapped.iter().map(Vec::len).max().unwrap_or(0) {
            let mut spans = Vec::new();
            for (column, cell) in wrapped.iter().enumerate() {
                let part = cell.get(height).cloned().unwrap_or_default();
                let missing = Span::raw(" ".repeat(widths[column].saturating_sub(spans_width(&part))));
                let gap = Span::raw(" ".repeat(if column + 1 < columns { GAP } else { 0 }));
                if to_the_right(column) {
                    spans.push(missing);
                    spans.extend(part);
                } else {
                    spans.extend(part);
                    spans.push(missing);
                }
                spans.push(gap);
            }
            out.push(Line::from(spans));
        }
        if index == 0 {
            let rule: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
            out.push(Line::styled(rule.join(&" ".repeat(GAP)), theme::quiet()));
        }
    }
}

fn inline(text: &str, style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let after_word = plain.chars().last().is_some_and(char::is_alphanumeric);
        if let Some((marked, length)) = marked(rest, after_word, style) {
            if !plain.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut plain), style));
            }
            spans.extend(marked);
            rest = &rest[length..];
            continue;
        }
        let escaped = rest.strip_prefix('\\').and_then(|next| next.chars().next()).filter(|c| "*_`[]#|~".contains(*c));
        plain.push(escaped.unwrap_or(c));
        rest = &rest[c.len_utf8() + escaped.map_or(0, char::len_utf8)..];
    }
    if !plain.is_empty() {
        spans.push(Span::styled(plain, style));
    }
    spans
}

/// The marked text that begins here and how much of the source it takes.
fn marked(text: &str, after_word: bool, style: Style) -> Option<(Vec<Span<'static>>, usize)> {
    if text.starts_with('`') {
        let ticks = text.len() - text.trim_start_matches('`').len();
        let (mark, rest) = text.split_at(ticks);
        let end = rest.find(mark).filter(|end| *end > 0)?;
        let code = Span::styled(rest[..end].to_owned(), style.patch(theme::accent()));
        return Some((vec![code], end + 2 * ticks));
    }
    if let Some(rest) = text.strip_prefix('[') {
        let end = rest.find("](")?;
        let url = &rest[end + 2..];
        let url = &url[..url.find(')')?];
        let label = &rest[..end];
        if label.is_empty() || label.contains('[') {
            return None;
        }
        let mut spans = inline(label, style.add_modifier(Modifier::UNDERLINED));
        if label != url {
            spans.push(Span::styled(format!(" ({url})"), style.patch(theme::quiet())));
        }
        return Some((spans, label.len() + url.len() + 4));
    }
    let marks = [
        ("**", Modifier::BOLD),
        ("__", Modifier::BOLD),
        ("~~", Modifier::CROSSED_OUT),
        ("*", Modifier::ITALIC),
        ("_", Modifier::ITALIC),
    ];
    let (mark, modifier) = marks.into_iter().find(|(mark, _)| text.starts_with(mark))?;
    let rest = &text[mark.len()..];
    let whole_words = mark.starts_with('_');
    if rest.starts_with(char::is_whitespace) || (whole_words && after_word) {
        return None;
    }
    let ends = |end: &usize| {
        let after = &rest[end + mark.len()..];
        *end > 0
            && !rest[..*end].ends_with(char::is_whitespace)
            && !(whole_words && after.starts_with(char::is_alphanumeric))
            && !(mark.len() == 1 && (after.starts_with(mark) || rest[..*end].ends_with(mark)))
    };
    // In "**a *b***" the last two of three marks belong to the outer pair.
    let last = |end: usize| end + usize::from(mark.len() == 2 && rest[end + 2..].starts_with(&mark[..1]));
    let end = rest.match_indices(mark).map(|(end, _)| last(end)).find(ends)?;
    Some((inline(&rest[..end], style.add_modifier(modifier)), end + 2 * mark.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(text: &str, cells: usize) -> Vec<String> {
        lines(text, cells).iter().map(|line| line.to_string().trim_end().to_owned()).collect()
    }

    #[test]
    fn blocks_are_drawn_without_their_marks() {
        let cases: [(&str, &[&str]); 8] = [
            ("# Title #\n\n\ntext", &["Title", "", "text"]),
            ("- one two three four\n  - 中文\n2. two", &["• one two three", "  four", "  • 中文", "2. two"]),
            ("- [ ] open\n- [x] done", &["☐ open", "☑ done"]),
            ("> a quote", &["▎ a quote"]),
            ("```rust\nlet a = 1;\n\n# no title\n```\nafter", &["rust", "│ let a = 1;", "│", "│ # no title", "after"]),
            ("```\nstill **written**", &["│ still **written*", "│ *"]),
            (
                "| 名 | n |\n|---|--:|\n| 中文 | 7 |\n| a \\| b | 10 |",
                &["名      n", "─────  ──", "中文    7", "a | b  10"],
            ),
            ("a | b", &["a | b"]),
        ];
        for (text, expected) in cases {
            assert_eq!(shown(text, 18), expected, "{text}");
        }
    }

    #[test]
    fn a_wide_table_wraps_inside_its_cells() {
        let table = "| name | what it does |\n|---|---|\n| read | reads one file of the workspace |";
        assert_eq!(
            shown(table, 24),
            ["name  what it does", "────  ──────────────────", "read  reads one file of", "      the workspace"]
        );
    }

    #[test]
    fn marks_inside_a_line_become_styles_and_other_signs_stay() {
        let styles = |text: &str| -> Vec<(String, Modifier)> {
            inline(text, Style::new()).into_iter().map(|s| (s.content.into_owned(), s.style.add_modifier)).collect()
        };
        let none = Modifier::empty();
        let part = |text: &str, modifier| (text.to_owned(), modifier);
        assert_eq!(
            styles("a **b *c*** d"),
            [
                part("a ", none),
                part("b ", Modifier::BOLD),
                part("c", Modifier::BOLD | Modifier::ITALIC),
                part(" d", none)
            ]
        );
        assert_eq!(styles("[docs](a.md)"), [part("docs", Modifier::UNDERLINED), part(" (a.md)", Modifier::DIM)]);
        assert_eq!(styles("`a*b*`"), [part("a*b*", none)]);
        for text in ["2 * 3 * 4", "snake_case_name", "**open", "D:\\minar\\.tmp", "a[0](", "`open"] {
            assert_eq!(styles(text), [part(text, none)]);
        }
        assert_eq!(styles("\\*not\\*"), [part("*not*", none)]);
    }
}
