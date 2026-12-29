//! Draws the client: the sessions at the side, the conversation with the input below it, and the status.

use super::model::State;
use crate::client::text::{fit, pad, shown, width};
use ratatui::{
    layout::{Constraint, Layout, Position, Rect},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Wrap},
    Frame,
};
use std::sync::atomic::Ordering;

mod approval;
mod conversation;
mod markdown;
mod overlays;
mod status;
mod theme;
pub(in crate::client) mod wrap;

pub(super) use conversation::{clamp_scroll, last_line, lines_below};

/// From this width on the sessions stand beside the conversation.
const WIDE: u16 = 90;
/// Below this height the title goes, and the frame of the input.
const TALL: u16 = 16;
/// Longer lines are hard to read.
const READABLE: u16 = 110;

pub fn draw(frame: &mut Frame, state: &State) {
    let area = frame.area();
    if area.width < 36 || area.height < 10 {
        let text = "Harness: enlarge terminal (36 x 10 minimum)";
        frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), area);
        return;
    }
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(area);
    let side = if area.width < WIDE { 0 } else { (area.width / 4).clamp(24, 36) };
    let [sessions, chat] = Layout::horizontal([Constraint::Length(side), Constraint::Min(1)]).areas(main);
    if side > 0 {
        draw_sessions(frame, sessions, state);
    }
    let gap = u16::from(side > 0);
    let chat = Rect { x: chat.x + gap, width: chat.width - gap, ..chat };
    draw_chat(frame, chat, side > 0, state);
    status::draw(frame, status, state);
    overlays::draw(frame, main, state);
}

/// The first of the lines to draw, so that the selected one is in the middle where that is possible.
fn first_visible(selected: usize, count: usize, height: usize) -> usize {
    selected.saturating_sub(height / 2).min(count.saturating_sub(height))
}

fn draw_sessions(frame: &mut Frame, area: Rect, state: &State) {
    let cells = usize::from(area.width) - 2;
    let bar = Rect { x: area.right() - 1, width: 1, ..area };
    frame.render_widget(Paragraph::new(vec![Line::styled("│", theme::quiet()); area.height.into()]), bar);
    let title = Line::from(vec![
        Span::styled("  Sessions ", theme::strong()),
        Span::styled(state.order.len().to_string(), theme::quiet()),
    ]);
    frame.render_widget(title, Rect { height: 1, ..area });
    let list = Rect { y: area.y + 2, width: area.width - 1, height: area.height - 2, ..area };
    let selected = state.order.iter().position(|id| Some(id) == state.selected.as_ref());
    let first = first_visible(selected.unwrap_or(0), state.order.len(), list.height.into());
    let line = |(index, id): (usize, &String)| {
        let session = state.sessions.get(id)?;
        let is_selected = Some(index) == selected;
        let (mark, mark_style) = if !session.approvals.is_empty() {
            ("!", theme::attention())
        } else if session.run.is_some() {
            (if is_selected { theme::spinner(state.frame) } else { "●" }, theme::accent())
        } else {
            (" ", theme::text())
        };
        let archived = if session.archived { " (archived)" } else { "" };
        let title = shown(&session.title).replace('\n', " ");
        let title = format!("{}{archived}", fit(&title, (cells - 4).saturating_sub(width(archived))));
        let style = match (is_selected, session.archived) {
            (true, _) => theme::strong(),
            (false, true) => theme::quiet(),
            (false, false) => theme::text(),
        };
        Some(Line::from(vec![
            Span::styled(if is_selected { "▌ " } else { "  " }, theme::accent()),
            Span::styled(pad(&title, cells - 4), style),
            Span::raw(" "),
            Span::styled(mark, mark_style),
        ]))
    };
    let lines: Vec<Line> =
        state.order.iter().enumerate().skip(first).take(list.height.into()).filter_map(line).collect();
    frame.render_widget(Paragraph::new(lines), list);
}

fn draw_chat(frame: &mut Frame, area: Rect, has_side: bool, state: &State) {
    let is_tall = area.height + 2 >= TALL;
    let framed = if is_tall { 2 } else { 0 };
    let input_cells = area.width.saturating_sub(framed + 2);
    state.input_width.store(input_cells, Ordering::Relaxed);
    let input = state.input_lines(input_cells.into());
    let most = usize::from((area.height / 3).clamp(1, 10));
    let input_height = u16::try_from(input.len().clamp(1, most)).unwrap_or(1) + framed;

    let notice = wrap::wrap(&[Span::raw(shown(&state.notice))], usize::from(area.width).saturating_sub(4), false);
    let notice_height = if state.notice.is_empty() { 0 } else { notice.len().min(3) as u16 };
    let title_height = if is_tall { 2 } else { 0 };
    let room = area.height - input_height - notice_height - title_height;
    let card = approval::Card::new(state, area.width, room.saturating_sub(if is_tall { 4 } else { 0 }));
    let heights = [title_height, 0, card.as_ref().map_or(0, approval::Card::height), notice_height, input_height];
    let mut rows = heights.map(Constraint::Length);
    rows[1] = Constraint::Min(0);
    let [title, conversation, card_area, notice_area, input_area] = Layout::vertical(rows).areas(area);

    if is_tall {
        draw_title(frame, title, has_side, state);
    }
    let readable = conversation.width.saturating_sub(3).min(READABLE);
    let conversation = Rect { x: conversation.x + 1, width: readable, ..conversation };
    conversation::draw(frame, conversation, state);
    if let Some(card) = card {
        card.draw(frame, card_area, state);
    }
    for (index, line) in notice.into_iter().take(notice_height.into()).enumerate() {
        let mark = Span::styled(if index == 0 { " ▸ " } else { "   " }, theme::attention());
        let area = Rect { y: notice_area.y + index as u16, height: 1, ..notice_area };
        frame.render_widget(Line::from_iter([mark].into_iter().chain(line)), area);
    }
    draw_input(frame, input_area, is_tall, &input, state);
}

fn draw_title(frame: &mut Frame, area: Rect, has_side: bool, state: &State) {
    let position = state.order.iter().position(|id| Some(id) == state.selected.as_ref());
    let right = match position {
        _ if state.scroll > 0 => format!("↓ {} lines below", state.scroll),
        Some(position) if !has_side && state.order.len() > 1 => {
            format!("session {} of {}", position + 1, state.order.len())
        }
        _ => String::new(),
    };
    let cells = usize::from(area.width).saturating_sub(3);
    let title = state.current().map(|session| shown(&session.title).replace('\n', " "));
    let title = title.filter(|title| !title.is_empty()).unwrap_or_else(|| "New session".into());
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(pad(&title, cells.saturating_sub(width(&right) + 1)), theme::strong()),
        Span::styled(format!(" {right}"), theme::quiet()),
    ]);
    frame.render_widget(line, Rect { height: 1, ..area });
}

fn draw_input(frame: &mut Frame, area: Rect, is_framed: bool, lines: &[std::ops::Range<usize>], state: &State) {
    let has_keys = state.chooser.is_none() && !state.help_open && state.settings.is_none() && !state.approval_focused();
    let inner = if is_framed {
        let block = Block::bordered().border_type(BorderType::Rounded).border_style(theme::quiet());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    let (row, column) = state.cursor_place(lines);
    let first = (row + 1).saturating_sub(inner.height.into());
    let prompt = if has_keys { theme::accent().patch(theme::strong()) } else { theme::quiet() };
    let text = lines.iter().enumerate().skip(first).take(inner.height.into()).map(|(index, line)| {
        let mark = Span::styled(if index == 0 { "› " } else { "  " }, prompt);
        Line::from(vec![mark, Span::raw(shown(&state.input[line.clone()]))])
    });
    let mut text: Vec<Line> = text.collect();
    if state.input.is_empty() {
        let is_running = state.current().is_some_and(|session| session.run.is_some());
        let hint = if is_running {
            "Write the next message; it waits for its turn"
        } else {
            "Describe a task or ask a question"
        };
        text[0].push_span(Span::styled(fit(hint, usize::from(inner.width).saturating_sub(2)), theme::quiet()));
    }
    frame.render_widget(Paragraph::new(text), inner);
    if has_keys {
        let column = (column as u16).min(inner.width.saturating_sub(3));
        frame.set_cursor_position(Position::new(inner.x + 2 + column, inner.y + (row - first) as u16));
    }
}
