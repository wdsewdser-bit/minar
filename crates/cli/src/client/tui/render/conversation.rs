//! The conversation as lines, and which of them are on the screen.

use super::{
    super::model::{Held, Row, Session, State, NOTICE, OUTCOME},
    markdown, theme,
    wrap::{spans_width, Block},
};
use crate::client::text::{fit, shown, width};
use ratatui::{
    layout::{Alignment, Rect},
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

pub(super) fn draw(frame: &mut Frame, area: Rect, state: &State) {
    state.set_viewport(area.width, area.height);
    let height = usize::from(area.height);
    let lines = last_lines(state, area.width.into(), height + state.scroll);
    if lines.is_empty() {
        return draw_empty(frame, area, state);
    }
    let end = lines.len() - state.scroll.min(lines.len().saturating_sub(height));
    let visible = lines[end.saturating_sub(height)..end].to_vec();
    frame.render_widget(Paragraph::new(visible), area);
}

/// Clamp a desired `PageUp` scroll offset against the actual visual height of the current session.
pub(in crate::client::tui) fn clamp_scroll(state: &State, desired: usize) -> usize {
    let (cells, height) = drawn_size(state);
    let count = if desired == 0 { 0 } else { last_lines(state, cells, height + desired).len() };
    desired.min(count.saturating_sub(height))
}

/// The last line on the screen, by its row.
pub(in crate::client::tui) fn last_line(state: &State) -> Option<Held> {
    let session = state.current()?;
    let mut below = 0;
    for (index, row) in session.rows.iter().enumerate().rev() {
        let count = row_lines(state, session, index, drawn_size(state).0).len();
        if below + count > state.scroll {
            let line = below + count - state.scroll - 1;
            return Some(Held { session: session.id.clone(), row: row.id.clone(), line, scroll: state.scroll });
        }
        below += count;
    }
    None
}

/// How many lines there are now after this one.
pub(in crate::client::tui) fn lines_below(state: &State, held: &Held) -> Option<usize> {
    let session = state.current()?;
    let held_index = session.rows.iter().rposition(|row| row.id == held.row)?;
    let count = |index| row_lines(state, session, index, drawn_size(state).0).len();
    Some(
        count(held_index).saturating_sub(held.line + 1)
            + (held_index + 1..session.rows.len()).map(count).sum::<usize>(),
    )
}

fn drawn_size(state: &State) -> (usize, usize) {
    match state.viewport() {
        (0, _) | (_, 0) => (78, 16),
        (width, height) => (width.into(), height.into()),
    }
}

/// The rows at the end that have at least this many lines.
fn last_lines(state: &State, cells: usize, wanted: usize) -> Vec<Line<'static>> {
    let Some(session) = state.current() else { return Vec::new() };
    let mut rows = Vec::new();
    let mut count = 0;
    for index in (0..session.rows.len()).rev() {
        if count >= wanted {
            break;
        }
        let lines = row_lines(state, session, index, cells);
        count += lines.len();
        rows.push(lines);
    }
    rows.into_iter().rev().flatten().collect()
}

fn row_lines(state: &State, session: &Session, index: usize, cells: usize) -> Vec<Line<'static>> {
    let row = &session.rows[index];
    let mut lines = match row.kind.as_str() {
        "tool" => tool_lines(row, session.run.is_some(), state.frame, cells),
        OUTCOME => {
            let (mark, style) = if matches!(row.state.as_str(), "cancelled" | "interrupted" | "succeeded") {
                ("– ", theme::quiet())
            } else {
                ("✗ ", theme::bad())
            };
            marked(Span::styled(mark, style), &row.text, style, cells)
        }
        NOTICE => marked(Span::styled("◇ ", theme::quiet()), &row.text, theme::quiet(), cells),
        "user" => {
            let bar = vec![Span::styled("▌ ", theme::accent())];
            let text = shown(&row.text);
            let line = |line: &str| {
                let body = vec![Span::raw(line.to_owned())];
                Block { first: bar.clone(), rest: bar.clone(), body, exact: false }.lines(cells)
            };
            text.trim_end().split('\n').flat_map(line).collect()
        }
        _ => answer_lines(row, state.show_thinking, cells),
    };
    let follows_a_tool = |index: usize| session.rows[index].kind == "tool";
    if index > 0 && !lines.is_empty() && !(row.kind == "tool" && follows_a_tool(index - 1)) {
        lines.insert(0, Line::default());
    }
    lines
}

fn marked(mark: Span<'static>, text: &str, style: ratatui::style::Style, cells: usize) -> Vec<Line<'static>> {
    let mut first = vec![mark];
    let mut lines = Vec::new();
    for line in shown(text).trim_end().split('\n') {
        let rest = vec![Span::raw("  ")];
        let body = vec![Span::styled(line.to_owned(), style)];
        lines.extend(
            Block { first: std::mem::replace(&mut first, rest.clone()), rest, body, exact: false }.lines(cells),
        );
    }
    lines
}

fn answer_lines(row: &Row, show_thinking: bool, cells: usize) -> Vec<Line<'static>> {
    let indent = |line: Line<'static>| {
        let mut spans = vec![Span::raw("  ")];
        spans.extend(line.spans.into_iter().map(|span| span.patch_style(line.style)));
        Line::from(spans)
    };
    let mut lines = Vec::new();
    if !row.reasoning.is_empty() {
        let style = theme::quiet().add_modifier(Modifier::ITALIC);
        let title = if show_thinking { "Thinking" } else { "Thinking  (F2 shows it)" };
        lines.push(indent(Line::styled(title, style)));
        if show_thinking {
            let bar = vec![Span::styled("  ▎ ", theme::quiet())];
            for line in shown(&row.reasoning).trim_end().split('\n') {
                let body = vec![Span::styled(line.to_owned(), theme::quiet())];
                lines.extend(Block { first: bar.clone(), rest: bar.clone(), body, exact: false }.lines(cells));
            }
        }
    }
    let text = shown(&row.text);
    if !text.trim().is_empty() {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(markdown::lines(&text, cells.saturating_sub(2)).into_iter().map(indent));
    }
    lines
}

fn tool_lines(row: &Row, is_running: bool, frame: usize, cells: usize) -> Vec<Line<'static>> {
    let (mark, style) = match row.state.as_str() {
        "completed" | "succeeded" => ("✓", theme::good()),
        "failed" => ("✗", theme::bad()),
        // A call that the end of its turn cut off never says so.
        "running" | "" if is_running => (theme::spinner(frame), theme::accent()),
        _ => ("–", theme::quiet()),
    };
    let mut spans = vec![Span::raw("  "), Span::styled(mark, style), Span::raw(format!(" {}", shown(&row.text)))];
    let room = cells.saturating_sub(spans_width(&spans) + 2);
    if !row.detail.is_empty() && room > 3 {
        spans.push(Span::styled(format!("  {}", fit(&shown(&row.detail), room)), theme::quiet()));
    }
    let mut lines = vec![Line::from(spans)];
    if let Some(error) = row.error.lines().find(|line| !line.trim().is_empty()) {
        let error = fit(shown(error).trim(), cells.saturating_sub(4));
        lines.push(Line::from(vec![Span::raw("    "), Span::styled(error, theme::bad())]));
    }
    lines
}

fn draw_empty(frame: &mut Frame, area: Rect, state: &State) {
    let (title, text) = if !state.connected {
        ("Not connected", "The client tries again by itself. What you write stays here.")
    } else if state.selected.is_some() && !state.synced {
        ("Loading the conversation…", "")
    } else {
        ("What do you want to work on?", "Write below and press Enter. The web interface shows the same sessions.")
    };
    let mut lines = vec![Line::styled(title, theme::strong())];
    lines.extend(Block { body: vec![Span::styled(text, theme::quiet())], ..Block::default() }.lines(area.width.into()));
    let keys = [("F1", "all keys"), ("F3", "choose the model"), ("F7", "find a session"), ("Ctrl+N", "new session")];
    if area.height > 9 && state.connected && state.synced {
        lines.push(Line::default());
        let most = keys.iter().map(|(key, _)| width(key)).max().unwrap_or(0);
        lines.extend(keys.map(|(key, text)| {
            Line::from(vec![
                Span::styled(format!("{key:<most$}  "), theme::accent()),
                Span::styled(text, theme::quiet()),
            ])
        }));
    }
    let widest = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let height = lines.len() as u16;
    let area = Rect {
        x: area.x + area.width.saturating_sub(widest) / 2,
        y: area.y + area.height.saturating_sub(height) / 3,
        width: widest.min(area.width),
        height: height.min(area.height),
    };
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Left), area);
}
