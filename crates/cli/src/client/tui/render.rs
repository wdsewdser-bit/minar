//! Draws the client: the sessions, the conversation, the input, the status and what is open over them.

use super::model::{Row, Session, State};
use crate::client::clean;
use ratatui::{
    prelude::*,
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};

mod overlays;

pub fn draw(frame: &mut Frame, state: &State) {
    let area = frame.area();
    if area.width < 36 || area.height < 10 {
        let text = "Harness: enlarge terminal (36 x 10 minimum)";
        frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), area);
        return;
    }
    let rows = [Constraint::Min(1), Constraint::Length(4), Constraint::Length(2)];
    let [top, input, status] = Layout::vertical(rows).areas(area);
    let columns = [Constraint::Percentage(27), Constraint::Percentage(73)];
    let [sessions, conversation] = Layout::horizontal(columns).areas(top);
    draw_sessions(frame, sessions, state);
    draw_conversation(frame, conversation, state);
    draw_input(frame, input, state);
    draw_status(frame, status, state);
    overlays::draw(frame, state);
}

fn draw_sessions(frame: &mut Frame, area: Rect, state: &State) {
    let is_selected = |session: &Session| Some(&session.id) == state.selected.as_ref();
    let items = state.order.iter().filter_map(|id| state.sessions.get(id)).map(|session| {
        let mark = if !session.approvals.is_empty() {
            "!"
        } else if session.run.is_some() {
            "*"
        } else {
            " "
        };
        let archived = if session.archived { " [archived]" } else { "" };
        let style = if is_selected(session) {
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        ListItem::new(format!("{mark} {}{archived}", session.title)).style(style)
    });
    let list = List::new(items).block(Block::bordered().title(" Sessions [Alt+Up/Down] "));
    let selected = state.order.iter().position(|id| Some(id) == state.selected.as_ref());
    frame.render_stateful_widget(list, area, &mut ListState::default().with_selected(selected));
}

fn draw_conversation(frame: &mut Frame, area: Rect, state: &State) {
    let block = Block::bordered().title(" Harness [F2 thinking | PgUp/PgDn] ");
    let inner = block.inner(area);
    state.set_viewport(inner.width, inner.height);
    let (text, rows_above) = conversation(state, state.scroll, inner.width, inner.height);
    let scroll = rows_above.saturating_sub(state.scroll.min(rows_above));
    frame.render_widget(text.block(block).scroll((scroll, 0)), area);
}

/// Clamp a desired `PageUp` scroll offset against the actual visual height of the current session.
pub(super) fn clamp_scroll(state: &State, desired: u16) -> u16 {
    if desired == 0 {
        return 0;
    }
    let (width, height) = match state.viewport() {
        (0, _) | (_, 0) => (78, 16),
        drawn => drawn,
    };
    desired.min(conversation(state, desired, width, height).1)
}

/// The end of the conversation, and how many of its rows do not fit above the last screen.
fn conversation(state: &State, scroll: u16, width: u16, height: u16) -> (Paragraph<'static>, u16) {
    let wanted = usize::from(height) + usize::from(scroll);
    let text = Paragraph::new(last_lines(state, wanted)).wrap(Wrap { trim: false });
    // Without its block: line_count adds the border, and the first two rows could never be reached.
    let rows = text.line_count(width).saturating_sub(usize::from(height));
    (text, u16::try_from(rows).unwrap_or(u16::MAX))
}

/// The messages at the end that have at least this many lines. Each line takes one row or more.
fn last_lines(state: &State, wanted: usize) -> Vec<Line<'static>> {
    let mut messages = Vec::new();
    let mut count = 0;
    for row in state.current().iter().flat_map(|session| session.rows.iter().rev()) {
        if count >= wanted {
            break;
        }
        let lines = row_lines(row, state.show_thinking);
        count += lines.len();
        messages.push(lines);
    }
    messages.into_iter().rev().flatten().collect()
}

fn row_lines(row: &Row, show_thinking: bool) -> Vec<Line<'static>> {
    let color = |color| Style::default().fg(color);
    let (label, label_style, text_style) = match row.kind.as_str() {
        "tool" => return vec![Line::styled(format!("  [tool] {}", clean(&row.text)), color(Color::Yellow))],
        "user" => ("You", color(Color::Cyan), Style::default()),
        "system_notification" => ("[System]", color(Color::Magenta).add_modifier(Modifier::BOLD), color(Color::Gray)),
        _ => ("Assistant", color(Color::Green), Style::default()),
    };
    let mut lines = vec![Line::styled(label, label_style)];
    if !row.reasoning.is_empty() {
        let title = if show_thinking { "  [thinking]" } else { "  [thinking collapsed: F2]" };
        lines.push(Line::styled(title, color(Color::DarkGray)));
        if show_thinking {
            let reasoning = clean(&row.reasoning);
            lines.extend(reasoning.lines().map(|line| Line::styled(format!("  {line}"), color(Color::DarkGray))));
        }
    }
    lines.extend(clean(&row.text).split('\n').map(|line| Line::styled(line.to_owned(), text_style)));
    lines.push(Line::raw(""));
    lines
}

fn draw_input(frame: &mut Frame, area: Rect, state: &State) {
    let title = " Enter send | F1 help | F3/4/5 model/effort/tier | F6 settings | Ctrl+N new | Ctrl+C ";
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    let (width, height) = (usize::from(inner.width.max(1)), usize::from(inner.height.max(1)));
    let before_cursor = clean(&state.input[..state.input_cursor]);
    let line = before_cursor.matches('\n').count();
    let column = Line::raw(before_cursor.rsplit('\n').next().unwrap_or("")).width();
    // The cursor stays in the box: on its last line and in its last column when the text is longer.
    let above = line.saturating_sub(height - 1);
    let left = column.saturating_sub(width - 1);
    let scroll = (u16::try_from(above).unwrap_or(u16::MAX), u16::try_from(left).unwrap_or(u16::MAX));
    frame.render_widget(Paragraph::new(clean(&state.input)).scroll(scroll).block(block), area);
    if state.chooser.is_none() && !state.help_open && state.settings.is_none() && !state.approval_focused() {
        frame.set_cursor_position((inner.x + (column - left) as u16, inner.y + (line - above) as u16));
    }
}

fn draw_status(frame: &mut Frame, area: Rect, state: &State) {
    let (model, thinking, tier) = state
        .current()
        .map_or(("-", "-", "-"), |session| (session.model.as_str(), session.thinking.as_str(), session.tier.as_str()));
    let connection = if state.connected { "connected" } else { "DISCONNECTED" };
    let notice = clean(&state.notice);
    let text = format!("{connection} | model: {model} | thinking: {thinking} | tier: {tier}\n{notice}");
    frame.render_widget(Paragraph::new(text).style(Style::default().fg(Color::Cyan)), area);
}
