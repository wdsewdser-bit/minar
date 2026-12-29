//! The boxes over the conversation, as large as what they show. Only the first one that is open is drawn.

use super::{
    super::model::{Choice, SettingsOverlay, State},
    first_visible, theme,
    wrap::{spans_width, wrap, Block},
};
use crate::client::{
    fields::{name_width, settings_fields, Field},
    text::{fit, pad, shown, width},
};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::{Block as Frame_, BorderType, Clear, Paragraph},
    Frame,
};
use std::sync::atomic::Ordering;

type Group = (&'static str, &'static [(&'static str, &'static str)]);

const HELP: [Group; 6] = [
    (
        "Write",
        &[
            ("Enter", "Send; queue during a turn"),
            ("Shift+Enter", "New line; also Alt+Enter"),
            ("↑ ↓", "Move between lines"),
            ("Home End", "Start or end of the line"),
        ],
    ),
    ("Read", &[("PgUp PgDn", "Scroll the conversation"), ("F2", "Show or hide thinking")]),
    ("Sessions", &[("Alt+↑ Alt+↓", "Previous or next session"), ("F7", "Find a session"), ("Ctrl+N", "New session")]),
    ("Model", &[("F3", "Model"), ("F4", "Thinking effort"), ("F5", "Tier")]),
    ("Permission", &[("Tab", "Go to the question"), ("1 2 3", "Once, always, reject"), ("Esc", "Back to the input")]),
    (
        "Harness",
        &[("Ctrl+C", "Stop; twice quits"), ("Ctrl+Q", "Quit"), ("F6", "Show the settings"), ("F1", "This help")],
    ),
];

pub(super) fn draw(frame: &mut Frame, area: Rect, state: &State) {
    if let Some(choice) = &state.chooser {
        draw_chooser(frame, area, choice);
    } else if state.help_open {
        draw_help(frame, area, state);
    } else if let Some(overlay) = &state.settings {
        draw_settings(frame, area, overlay, state);
    }
}

/// An empty box in the middle for this many cells and lines, or what there is room for.
fn popup(frame: &mut Frame, area: Rect, title: String, cells: usize, lines: usize) -> Rect {
    let cells = cells.max(width(&title) + 2);
    let (w, h) = (u16::try_from(cells + 4).unwrap_or(u16::MAX), u16::try_from(lines + 2).unwrap_or(u16::MAX));
    let (w, h) = (w.min(area.width), h.min(area.height));
    let popup = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h };
    // A wide character that ends in the first cell of the box would take the border away. The margin is there for it.
    let left = popup.x.saturating_sub(1);
    let margin = Rect { x: left, width: (popup.right() + 1).min(area.right()) - left, ..popup };
    frame.render_widget(Clear, margin);
    let title = Span::styled(format!(" {title} "), theme::strong());
    let block = Frame_::bordered().border_type(BorderType::Rounded).border_style(theme::accent()).title(title);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    Rect { x: inner.x + 1, width: inner.width.saturating_sub(2), ..inner }
}

/// Draws the lines from the place that the user scrolled to.
fn scrolled(frame: &mut Frame, area: Rect, lines: Vec<Line>, state: &State) {
    let end = u16::try_from(lines.len()).unwrap_or(u16::MAX).saturating_sub(area.height);
    state.box_scroll_end.store(end, Ordering::Relaxed);
    let first = usize::from(state.box_scroll.min(end));
    let visible: Vec<Line> = lines.into_iter().skip(first).take(area.height.into()).collect();
    frame.render_widget(Paragraph::new(visible), area);
    if end > 0 {
        let more = match state.box_scroll {
            0 => " ↓ more ",
            at if at >= end => " ↑ more ",
            _ => " ↑↓ more ",
        };
        let cells = width(more) as u16;
        let place = Rect { x: area.right().saturating_sub(cells), y: area.bottom(), width: cells, height: 1 };
        frame.render_widget(Span::styled(more, theme::accent()), place);
    }
}

fn draw_help(frame: &mut Frame, area: Rect, state: &State) {
    let column = |groups: &[Group], key_cells: usize| {
        let mut lines = Vec::new();
        for (title, keys) in groups {
            lines.push(Line::from(Span::styled(*title, theme::accent().patch(theme::strong()))));
            for (key, text) in *keys {
                let first = vec![Span::styled(pad(key, key_cells), theme::strong())];
                let rest = vec![Span::raw(" ".repeat(key_cells))];
                let line = Block { first, rest, body: vec![Span::raw(*text)], exact: false };
                lines.extend(line.lines(usize::from(area.width).saturating_sub(4)));
            }
            lines.push(Line::default());
        }
        lines
    };
    let widest = |lines: &[Line]| lines.iter().map(Line::width).max().unwrap_or(0);
    let (mut lines, right) = (column(&HELP[..3], 13), column(&HELP[3..], 8));
    let left_cells = widest(&lines) + 3;
    if left_cells + widest(&right) + 4 <= area.width.into() {
        let count = lines.len().max(right.len());
        lines.resize(count, Line::default());
        for (line, more) in lines.iter_mut().zip(right) {
            line.push_span(" ".repeat(left_cells - line.width()));
            line.extend(more.spans);
        }
    } else {
        lines.extend(column(&HELP[3..], 13));
    }
    lines.pop();
    let inner = popup(frame, area, "Keyboard shortcuts".into(), widest(&lines), lines.len());
    scrolled(frame, inner, lines, state);
}

fn draw_chooser(frame: &mut Frame, area: Rect, choice: &Choice) {
    let widest = choice.items.iter().map(|item| width(&shown(item))).max().unwrap_or(0);
    let cells = (widest + 13).max(34);
    // The height is that of the whole list, so that the box stays where it is while the user types.
    let inner = popup(frame, area, choice.title.into(), cells, choice.items.len().max(1) + 2);
    let matches = choice.matches();
    let filter = if choice.filter.is_empty() {
        Span::styled("Type to filter", theme::quiet())
    } else {
        Span::raw(fit(&choice.filter, usize::from(inner.width).saturating_sub(12)))
    };
    let count = format!("{} of {}", matches.len(), choice.items.len());
    let used = 2 + filter.width();
    let mut lines = vec![
        Line::from(vec![
            Span::styled("› ", theme::accent().patch(theme::strong())),
            filter,
            Span::raw(" ".repeat(usize::from(inner.width).saturating_sub(used + width(&count)))),
            Span::styled(count, theme::quiet()),
        ]),
        Line::default(),
    ];
    let height = usize::from(inner.height).saturating_sub(2);
    let selected = matches.iter().position(|index| *index == choice.selected).unwrap_or(0);
    let first = first_visible(selected, matches.len(), height);
    for (at, index) in matches.iter().enumerate().skip(first).take(height) {
        let note = if choice.current == Some(*index) { "current" } else { "" };
        let room = usize::from(inner.width).saturating_sub(10);
        let text = format!("  {}{note:>8}", pad(&shown(&choice.items[*index]).replace('\n', " "), room));
        lines.push(if at == selected {
            Line::styled(format!("›{}", &text[1..]), theme::selected())
        } else {
            Line::raw(text)
        });
    }
    if matches.is_empty() {
        lines.push(Line::styled("  Nothing matches", theme::quiet()));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_settings(frame: &mut Frame, area: Rect, overlay: &SettingsOverlay, state: &State) {
    let current = overlay.current_section();
    let tabs: Vec<Span> = SettingsOverlay::tabs()
        .into_iter()
        .map(|section| {
            let style = if section == current { theme::selected() } else { theme::quiet() };
            Span::styled(format!(" {} ", section.key()), style)
        })
        .collect();
    // The same size for every section, so that the tabs stay where they are.
    let cells = usize::from(area.width).saturating_sub(4).min(100);
    let inner = popup(frame, area, "Settings (read-only)".into(), cells, area.height.into());
    let cells = usize::from(inner.width);
    let mut head: Vec<Line> = if spans_width(&tabs) <= cells {
        vec![Line::from(tabs)]
    } else {
        let place = format!(" {} of {}", overlay.section_idx + 1, tabs.len());
        vec![Line::from(vec![tabs[overlay.section_idx].clone(), Span::styled(place, theme::quiet())])]
    };
    head.push(Line::default());
    let fields = settings_fields(&shown(&overlay.snapshot.to_text(current)));
    let names = name_width(&fields).min(cells / 2);
    let lines = fields.iter().flat_map(|field| field_lines(field, names, cells)).collect();
    let [top, body] = ratatui::layout::Layout::vertical([
        ratatui::layout::Constraint::Length(head.len() as u16),
        ratatui::layout::Constraint::Min(0),
    ])
    .areas(inner);
    frame.render_widget(Paragraph::new(head), top);
    scrolled(frame, body, lines, state);
}

fn field_lines(field: &Field, names: usize, cells: usize) -> Vec<Line<'static>> {
    match field {
        Field::Heading(text) => vec![Line::styled(text.clone(), theme::accent().patch(theme::strong()))],
        Field::Pair { depth, name, value } => {
            let name = format!("{}{name}", "  ".repeat(*depth));
            let first = vec![Span::styled(format!("{}  ", pad(&name, names)), theme::quiet())];
            let rest = vec![Span::raw(" ".repeat(names + 2))];
            Block { first, rest, body: vec![Span::raw(value.clone())], exact: false }.lines(cells)
        }
        Field::Text { depth, text } => {
            let indent = [Span::raw("  ".repeat(*depth))];
            wrap(&[Span::raw(text.clone())], cells.saturating_sub(2 * depth), false)
                .into_iter()
                .map(|line| Line::from_iter(indent.iter().cloned().chain(line)))
                .collect()
        }
    }
}
