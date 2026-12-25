//! The boxes over the conversation. Only the first one that is open is drawn.

use super::super::model::{Choice, SettingsOverlay, State};
use crate::client::clean;
use ratatui::{
    prelude::*,
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use serde_json::Value;

const HELP: &str = "\
Global:
  Ctrl+C        Stop active turn (press twice to exit)
  Ctrl+Q        Quit TUI
  F1            Toggle this help overlay
  F6            Toggle read-only settings overlay
Navigation & Chat:
  Alt+Up/Down   Switch session
  Ctrl+N        Create new session
  PageUp/Down   Scroll conversation
  Enter         Send / queue message
  Shift+Enter   Insert newline (also Alt+Enter, Ctrl+J)
  F2            Toggle thinking display
Model & Session:
  F3            Choose model
  F4            Choose thinking effort
  F5            Choose baseline tier
Overlays & Approvals:
  1 / 2 / 3     Approve once / always / reject (when prompted)
  Up/Down       Scroll or move selection
  Left/Right    Switch settings section (in Settings)
  Esc           Close active overlay";

pub(super) fn draw(frame: &mut Frame, state: &State) {
    if let Some(choice) = &state.chooser {
        draw_chooser(frame, choice);
    } else if let Some(approval) = state.current().and_then(|session| session.approvals.values().next()) {
        draw_approval(frame, approval, state.approval_focused());
    } else if state.help_open {
        // Full height, so that the list fits a small console.
        let area = popup(frame, 76, 100);
        let block = Block::bordered().title(" Keyboard Shortcuts [Esc / F1 close] ");
        frame.render_widget(Paragraph::new(HELP).wrap(Wrap { trim: false }).block(block), area);
    } else if let Some(overlay) = &state.settings {
        draw_settings(frame, overlay);
    }
}

fn draw_chooser(frame: &mut Frame, choice: &Choice) {
    let area = popup(frame, 70, 70);
    let items = choice.items.iter().enumerate().map(|(i, item)| {
        let mark = if i == choice.selected { ">" } else { " " };
        ListItem::new(format!("{mark} {item}"))
    });
    let block = Block::bordered().title(format!(" {} [Up/Down Enter Esc] ", choice.title));
    let mut selection = ListState::default().with_selected(Some(choice.selected));
    frame.render_stateful_widget(List::new(items).block(block), area, &mut selection);
}

fn draw_approval(frame: &mut Frame, approval: &Value, focused: bool) {
    let area = popup(frame, 80, 50);
    let text = format!(
        "{}\n{}\n\n1 Allow once   2 Always allow   3 Reject\n{}",
        clean(approval["action"].as_str().unwrap_or("Permission")),
        clean(&approval["resources"].to_string()),
        if focused {
            "Answering: press 1, 2 or 3. Esc returns to the input."
        } else {
            "Press Tab to answer. Typing still goes to the input."
        }
    );
    let block = Block::bordered().title(" Permission approval ");
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(block), area);
}

fn draw_settings(frame: &mut Frame, overlay: &SettingsOverlay) {
    let area = popup(frame, 84, 82);
    let current = overlay.current_section();
    let tabs = SettingsOverlay::tabs().into_iter().flat_map(|section| {
        let style = if section == current {
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        [Span::styled(format!(" {} ", section.key()), style), Span::raw(" ")]
    });
    let mut lines = vec![Line::from_iter(tabs), Line::raw("")];
    lines.extend(clean(&overlay.snapshot.to_text(current)).lines().map(|line| Line::raw(line.to_owned())));
    let block =
        Block::bordered().title(" Settings (Read-only) [Left/Right section | Up/Down scroll | Esc / F6 close] ");
    frame
        .render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((overlay.scroll, 0)).block(block), area);
}

/// An empty box in the middle of the screen, this many percent wide and high.
fn popup(frame: &mut Frame, width: u16, height: u16) -> Rect {
    let area = frame.area();
    let w = area.width.saturating_mul(width) / 100;
    let h = area.height.saturating_mul(height) / 100;
    let popup = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    frame.render_widget(Clear, popup);
    popup
}
