//! The card that asks for a permission, between the conversation and the input.

use super::{
    super::model::State,
    theme,
    wrap::{wrap, Block},
};
use crate::client::{approval::resources, string, text::shown};
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block as Frame_, BorderType, Paragraph},
    Frame,
};
use std::sync::atomic::Ordering;

pub(super) struct Card {
    head: Vec<Line<'static>>,
    preview: Vec<Line<'static>>,
    choices: Vec<Line<'static>>,
    count: usize,
    /// How many lines of the preview there is room for, and the lines below them.
    shown: usize,
    gap: usize,
}

impl Card {
    /// The card of the first open permission, at most this high.
    pub fn new(state: &State, width: u16, most: u16) -> Option<Self> {
        let approvals = &state.current()?.approvals;
        let approval = approvals.values().next()?;
        let cells = usize::from(width).saturating_sub(4);
        let action = string(approval, "action");
        let preview = shown(&string(approval, "preview"));
        let about = shown(&resources(approval));
        let mut head =
            vec![Span::styled(if action.is_empty() { "Permission".into() } else { shown(&action) }, theme::strong())];
        if !preview.contains(&about) {
            head.push(Span::raw(format!("  {about}")));
        }
        let head = Block { rest: vec![Span::raw("  ")], body: head, ..Block::default() }.lines(cells);
        let is_diff = matches!(action.as_str(), "edit" | "apply_patch") || preview.contains("\n@@ ");
        let preview: Vec<Line> = preview
            .trim_end()
            .lines()
            .flat_map(|line| {
                wrap(&[Span::styled(line, if is_diff { diff_style(line) } else { Style::new() })], cells, true)
            })
            .map(Line::from)
            .collect();
        let choices = [("1", "Allow once"), ("2", "Always allow"), ("3", "Reject")];
        let choices = choices.into_iter().flat_map(|(key, text)| {
            let key_style = if state.approval_focused() { theme::selected() } else { theme::strong() };
            let key = if state.approval_focused() { format!(" {key} ") } else { key.to_owned() };
            [Span::styled(key, key_style), Span::raw(format!(" {text}   "))]
        });
        let choices = wrap(&choices.collect::<Vec<_>>(), cells, false).into_iter().map(Line::from).collect();
        let mut card = Self { head, preview, choices, count: approvals.len(), shown: 0, gap: 0 };
        let room = usize::from(most.saturating_sub(card.height()));
        let all = card.preview.len();
        (card.shown, card.gap) = match room {
            _ if all == 0 => (0, 0),
            _ if all < room => (all, 1),
            // An empty line, and one that says how much there is.
            3.. => (room - 2, 2),
            _ => (room.min(all), 0),
        };
        Some(card)
    }

    pub fn height(&self) -> u16 {
        (2 + self.head.len() + self.shown + self.gap + self.choices.len()) as u16
    }

    pub fn draw(self, frame: &mut Frame, area: Rect, state: &State) {
        let is_focused = state.approval_focused();
        let end = self.preview.len() - self.shown;
        let first = if is_focused { usize::from(state.box_scroll).min(end) } else { 0 };
        state.box_scroll_end.store(u16::try_from(end).unwrap_or(u16::MAX), Ordering::Relaxed);

        let count = if self.count > 1 { format!("(1 of {}) ", self.count) } else { String::new() };
        let help = if is_focused { " Press 1, 2 or 3. Esc returns to the input " } else { " Press Tab to answer " };
        let border = if is_focused { theme::attention() } else { theme::quiet() };
        let block = Frame_::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border)
            .title(Span::styled(format!(" Permission needed {count}"), theme::attention()))
            .title_bottom(Span::styled(help, border));
        let mut lines = self.head;
        lines.extend(self.preview.into_iter().skip(first).take(self.shown));
        if self.gap > 1 {
            let place = format!("lines {}–{} of {}", first + 1, first + self.shown, end + self.shown);
            lines.push(Line::styled(place, theme::quiet()));
        }
        if self.gap > 0 {
            lines.push(Line::default());
        }
        lines.extend(self.choices);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let inner = Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner };
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn diff_style(line: &str) -> Style {
    match line.as_bytes().first() {
        Some(b'+') => theme::good(),
        Some(b'-') => theme::bad(),
        Some(b'@') => theme::quiet(),
        _ => Style::new(),
    }
}
