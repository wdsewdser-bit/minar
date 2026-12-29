//! The last two lines: how the session stands, and the keys that work now.

use super::{super::model::State, theme, wrap::spans_width};
use crate::client::text::shown;
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

type Keys = &'static [(&'static str, &'static str)];

pub(super) fn draw(frame: &mut Frame, area: Rect, state: &State) {
    let cells = usize::from(area.width).saturating_sub(2);
    frame.render_widget(Paragraph::new(vec![status(state, cells), hints(keys(state), cells)]), area);
}

fn status(state: &State, cells: usize) -> Line<'static> {
    let session = state.current();
    let run = session.filter(|session| session.run.is_some());
    let (mark, word, style): (_, String, Style) = if !state.connected {
        ("○", "Disconnected, trying again".into(), theme::bad())
    } else if session.is_some_and(|session| !session.approvals.is_empty()) {
        ("!", "Waiting for your permission".into(), theme::attention())
    } else if let Some(session) = run {
        let elapsed = session.run_started_ms.map(|start| elapsed(chrono::Utc::now().timestamp_millis() - start));
        (theme::spinner(state.frame), format!("Working{}", elapsed.unwrap_or_default()), theme::accent())
    } else {
        ("●", "Ready".into(), theme::good())
    };
    let mut spans = vec![Span::styled(format!(" {mark} "), style), Span::styled(word, theme::strong())];
    if let Some(session) = session {
        let about = [("", &session.model), ("thinking ", &session.thinking), ("tier ", &session.tier)];
        for (name, value) in about.into_iter().filter(|(_, value)| !value.is_empty()) {
            let part = Span::styled(format!("  ·  {name}{}", shown(value)), theme::quiet());
            if spans_width(&spans) + part.width() <= cells {
                spans.push(part);
            }
        }
    }
    Line::from(spans)
}

fn elapsed(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    match seconds / 60 {
        0 => format!(" {seconds}s"),
        minutes @ 1..60 => format!(" {minutes}m {:02}s", seconds % 60),
        minutes => format!(" {}h {:02}m", minutes / 60, minutes % 60),
    }
}

fn keys(state: &State) -> Keys {
    if state.chooser.is_some() {
        return &[("Enter", "choose"), ("Esc", "close"), ("↑↓", "move"), ("type", "filter")];
    }
    if state.help_open {
        return &[("Esc", "close"), ("↑↓", "scroll")];
    }
    if state.settings.is_some() {
        return &[("Esc", "close"), ("←→", "section"), ("↑↓", "scroll")];
    }
    if state.approval_focused() {
        return &[("1", "once"), ("2", "always"), ("3", "reject"), ("Esc", "back to the input"), ("↑↓", "scroll")];
    }
    let session = state.current();
    if session.is_some_and(|session| !session.approvals.is_empty()) {
        return &[("Tab", "answer the permission"), ("Ctrl+C", "stop"), ("F1", "help")];
    }
    if state.scroll > 0 {
        return &[("PgDn", "newer"), ("PgUp", "older"), ("F1", "help")];
    }
    if session.is_some_and(|session| session.run.is_some()) {
        return &[
            ("Ctrl+C", "stop"),
            ("F1", "help"),
            ("Enter", "queue a message"),
            ("PgUp", "scroll"),
            ("F2", "thinking"),
        ];
    }
    if !state.input.is_empty() {
        return &[("Enter", "send"), ("F1", "help"), ("Alt+Enter", "new line"), ("F3", "model"), ("F4", "thinking")];
    }
    &[("F1", "help"), ("Ctrl+Q", "quit"), ("F7", "sessions"), ("Ctrl+N", "new"), ("F3", "model"), ("F6", "settings")]
}

/// As many keys as fit, the most useful ones first.
fn hints(keys: Keys, cells: usize) -> Line<'static> {
    let mut spans = Vec::new();
    for (key, text) in keys {
        let gap = if spans.is_empty() { " " } else { "   " };
        let next =
            [Span::raw(gap), Span::styled(*key, theme::strong()), Span::styled(format!(" {text}"), theme::quiet())];
        if spans_width(&spans) + spans_width(&next) > cells {
            break;
        }
        spans.extend(next);
    }
    Line::from(spans)
}
