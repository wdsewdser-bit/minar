use super::model::State;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};

fn build_chat_lines(state: &State, budget: usize) -> Vec<Line<'static>> {
    let mut chunks = Vec::new();
    let mut count = 0;
    if let Some(session) = state.current() {
        for row in session.rows.iter().rev() {
            if count >= budget {
                break;
            }
            let mut lines: Vec<Line<'static>> = Vec::new();
            if row.kind == "tool" {
                lines.push(Line::styled(
                    format!("  [tool] {}", safe(&row.text)),
                    Style::default().fg(Color::Yellow),
                ));
                count += 1;
                chunks.push(lines);
                continue;
            }
            let (label, label_style, body_style) = match row.kind.as_str() {
                "user" => ("You", Style::default().fg(Color::Cyan), None),
                "system_notification" => (
                    "[System]",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                    Some(Style::default().fg(Color::Gray)),
                ),
                _ => ("Assistant", Style::default().fg(Color::Green), None),
            };
            lines.push(Line::styled(label, label_style));
            if !row.reasoning.is_empty() {
                lines.push(Line::styled(
                    if state.show_thinking {
                        "  [thinking]"
                    } else {
                        "  [thinking collapsed: F2]"
                    },
                    Style::default().fg(Color::DarkGray),
                ));
                if state.show_thinking {
                    for text in safe(&row.reasoning).lines() {
                        lines.push(Line::styled(
                            format!("  {text}"),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                }
            }
            for text in safe(&row.text).split('\n') {
                if let Some(style) = body_style {
                    lines.push(Line::styled(text.to_owned(), style));
                } else {
                    lines.push(Line::raw(text.to_owned()));
                }
            }
            lines.push(Line::raw(""));
            count += lines.len();
            chunks.push(lines);
        }
    }
    chunks.into_iter().rev().flatten().collect()
}

/// Clamp a desired `PageUp` scroll offset against the actual visual height of the current session.
pub(super) fn clamp_scroll(state: &State, desired: u16) -> u16 {
    if desired == 0 {
        return 0;
    }
    let (vw, vh) = state.viewport();
    let chat_width = if vw > 0 { vw } else { 78 };
    let chat_height = if vh > 0 { vh } else { 16 };
    let budget = chat_height as usize + desired as usize;
    let lines = build_chat_lines(state, budget);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let visual_rows = paragraph.line_count(chat_width);
    let max_scroll = visual_rows
        .saturating_sub(chat_height as usize)
        .min(u16::MAX as usize) as u16;
    desired.min(max_scroll)
}

pub fn draw(frame: &mut Frame, state: &State) {
    let area = frame.area();
    if area.width < 36 || area.height < 10 {
        frame.render_widget(
            Paragraph::new("Harness: enlarge terminal (36 x 10 minimum)")
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let vertical = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(4),
        Constraint::Length(2),
    ])
    .split(area);
    let columns = Layout::horizontal([Constraint::Percentage(27), Constraint::Percentage(73)])
        .split(vertical[0]);
    let items: Vec<ListItem> = state
        .order
        .iter()
        .filter_map(|id| state.sessions.get(id))
        .map(|session| {
            let mark = if !session.approvals.is_empty() {
                "!"
            } else if session.run.is_some() {
                "*"
            } else {
                " "
            };
            let title = format!(
                "{mark} {}{}",
                session.title,
                if session.archived { " [archived]" } else { "" }
            );
            let style = if Some(&session.id) == state.selected.as_ref() {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(title).style(style)
        })
        .collect();
    let mut selection = ratatui::widgets::ListState::default();
    selection.select(
        state
            .order
            .iter()
            .position(|id| Some(id) == state.selected.as_ref()),
    );
    frame.render_stateful_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Sessions [Alt+Up/Down] "),
        ),
        columns[0],
        &mut selection,
    );

    let chat_width = columns[1].width.saturating_sub(2);
    let chat_height = columns[1].height.saturating_sub(2);
    state.set_viewport(chat_width, chat_height);
    // Each logical line occupies at least one visual row. Walk backwards only
    // far enough to fill the viewport plus its scroll offset before wrapping.
    let budget = chat_height as usize + state.scroll as usize;
    let lines = build_chat_lines(state, budget);
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Harness [F2 thinking | PgUp/PgDn] "),
    );
    // Ratatui's Unicode-aware wrapping computes visual rows (including CJK width and wrapped lines).
    let visual_rows = paragraph.line_count(chat_width);
    let max_scroll = visual_rows
        .saturating_sub(chat_height as usize)
        .min(u16::MAX as usize) as u16;
    let effective_scroll = state.scroll.min(max_scroll);
    frame.render_widget(
        paragraph.scroll((max_scroll.saturating_sub(effective_scroll), 0)),
        columns[1],
    );

    let input = safe(&state.input);
    let prefix = safe(&state.input[..state.input_cursor]);
    let row = prefix.bytes().filter(|&b| b == b'\n').count();
    let col = Line::raw(prefix.rsplit('\n').next().unwrap_or("")).width();
    let input_width = vertical[1].width.saturating_sub(2).max(1) as usize;
    let horizontal = col
        .saturating_sub(input_width.saturating_sub(1))
        .min(u16::MAX as usize) as u16;
    let height = vertical[1].height.saturating_sub(2).max(1) as usize;
    let scroll_top = row.saturating_sub(height - 1);
    frame.render_widget(
        Paragraph::new(input)
            .scroll((scroll_top.min(u16::MAX as usize) as u16, horizontal))
            .block(Block::default().borders(Borders::ALL).title(
                " Enter send | F1 help | F3/4/5 model/effort/tier | F6 settings | Ctrl+N new | Ctrl+C ",
            )),
        vertical[1],
    );
    if state.chooser.is_none()
        && !state.help_open
        && state.settings.is_none()
        && !state.approval_focused()
    {
        frame.set_cursor_position((
            vertical[1].x + 1 + (col - horizontal as usize).min(input_width - 1) as u16,
            vertical[1].y + 1 + (row - scroll_top) as u16,
        ));
    }
    let (session_model, thinking, tier) = state
        .current()
        .map(|s| (s.model.as_str(), s.thinking.as_str(), s.tier.as_str()))
        .unwrap_or(("-", "-", "-"));
    frame.render_widget(
        Paragraph::new(format!(
            "{} | model: {} | thinking: {} | tier: {}\n{}",
            if state.connected {
                "connected"
            } else {
                "DISCONNECTED"
            },
            session_model,
            thinking,
            tier,
            safe(&state.notice)
        ))
        .style(Style::default().fg(Color::Cyan)),
        vertical[2],
    );
    if let Some(choice) = &state.chooser {
        let popup = popup(area, 70, 70);
        frame.render_widget(Clear, popup);
        let items = choice
            .items
            .iter()
            .enumerate()
            .map(|(i, (title, _))| {
                ListItem::new(format!(
                    "{} {title}",
                    if i == choice.selected { ">" } else { " " }
                ))
            })
            .collect::<Vec<_>>();
        let mut selection = ratatui::widgets::ListState::default();
        selection.select(Some(choice.selected));
        frame.render_stateful_widget(
            List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" {} [Up/Down Enter Esc] ", choice.title)),
            ),
            popup,
            &mut selection,
        );
    } else if let Some(approval) = state.current().and_then(|s| s.approvals.values().next()) {
        let popup = popup(area, 80, 50);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(format!(
                "{}\n{}\n\n1 Allow once   2 Always allow   3 Reject\n{}",
                safe(approval["action"].as_str().unwrap_or("Permission")),
                safe(&approval["resources"].to_string()),
                if state.approval_focused() {
                    "Answering: press 1, 2 or 3. Esc returns to the input."
                } else {
                    "Press Tab to answer. Typing still goes to the input."
                }
            ))
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Permission approval "),
            ),
            popup,
        );
    } else if state.help_open {
        // 默认控制台高度较小，帮助浮层占满高度避免截断 / Full height so the list fits short consoles.
        let popup = popup(area, 76, 100);
        frame.render_widget(Clear, popup);
        let help_text = [
            "Global:",
            "  Ctrl+C        Stop active turn (press twice to exit)",
            "  Ctrl+Q        Quit TUI",
            "  F1            Toggle this help overlay",
            "  F6            Toggle read-only settings overlay",
            "Navigation & Chat:",
            "  Alt+Up/Down   Switch session",
            "  Ctrl+N        Create new session",
            "  PageUp/Down   Scroll conversation",
            "  Enter         Send / queue message",
            "  Shift+Enter   Insert newline",
            "  F2            Toggle thinking display",
            "Model & Session:",
            "  F3            Choose model",
            "  F4            Choose thinking effort",
            "  F5            Choose baseline tier",
            "Overlays & Approvals:",
            "  1 / 2 / 3     Approve once / always / reject (when prompted)",
            "  Up/Down       Scroll or move selection",
            "  Left/Right    Switch settings section (in Settings)",
            "  Esc           Close active overlay",
        ]
        .join("\n");
        frame.render_widget(
            Paragraph::new(help_text)
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" Keyboard Shortcuts [Esc / F1 close] "),
                ),
            popup,
        );
    } else if let Some(overlay) = &state.settings {
        let popup = popup(area, 84, 82);
        frame.render_widget(Clear, popup);
        let tabs = super::model::SettingsOverlay::tabs();
        let tab_line: Vec<Span> = tabs
            .iter()
            .enumerate()
            .flat_map(|(i, sec)| {
                let style = if i == overlay.section_idx {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                vec![Span::styled(format!(" {} ", sec.key()), style), Span::raw(" ")]
            })
            .collect();
        let current = overlay.current_section();
        let body = safe(&overlay.snapshot.to_text(current));
        let mut text_lines = vec![Line::from(tab_line), Line::raw("")];
        for l in body.lines() {
            text_lines.push(Line::raw(l.to_owned()));
        }
        frame.render_widget(
            Paragraph::new(text_lines)
                .wrap(Wrap { trim: false })
                .scroll((overlay.scroll, 0))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" Settings (Read-only) [Left/Right section | Up/Down scroll | Esc / F6 close] "),
                ),
            popup,
        );
    }
}

fn safe(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn popup(area: Rect, width: u16, height: u16) -> Rect {
    let w = area.width.saturating_mul(width) / 100;
    let h = area.height.saturating_mul(height) / 100;
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}
