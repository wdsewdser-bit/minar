//! Every colour and style of the full-screen client. Only the 16 colours of the terminal on its own
//! background, so that light and dark themes both work. A mark or a word always says the same.

use ratatui::style::{Color, Modifier, Style};
use std::sync::LazyLock;

static NO_COLOR: LazyLock<bool> = LazyLock::new(|| std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()));

// crossterm honours NO_COLOR too, but then writes a reset in place of each colour, which also ends bold and reverse.
fn colored(color: Color, no_color: bool) -> Style {
    if no_color {
        Style::new()
    } else {
        Style::new().fg(color)
    }
}

pub(super) fn text() -> Style {
    Style::new()
}

pub(super) fn strong() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

pub(super) fn quiet() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

pub(super) fn accent() -> Style {
    colored(Color::Cyan, *NO_COLOR)
}

pub(super) fn good() -> Style {
    colored(Color::Green, *NO_COLOR)
}

pub(super) fn attention() -> Style {
    colored(Color::Yellow, *NO_COLOR).add_modifier(Modifier::BOLD)
}

pub(super) fn bad() -> Style {
    colored(Color::Red, *NO_COLOR)
}

pub(super) fn selected() -> Style {
    accent().add_modifier(Modifier::BOLD | Modifier::REVERSED)
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub(super) fn spinner(frame: usize) -> &'static str {
    SPINNER[frame % SPINNER.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_leaves_the_colours_out() {
        assert_eq!(colored(Color::Cyan, false).fg, Some(Color::Cyan));
        assert_eq!(colored(Color::Cyan, true), Style::new());
    }
}
