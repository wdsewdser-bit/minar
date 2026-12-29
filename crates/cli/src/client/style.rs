//! What the commands write to a terminal, in colour. A pipe or a file gets the plain text of old.

use crossterm::style::{Attribute, Color, ContentStyle, Stylize};
use std::io::IsTerminal;

/// Whether a stream shows colours.
#[derive(Clone, Copy)]
pub(crate) struct Paint {
    colors: bool,
}

pub(crate) fn stdout_is_terminal() -> bool {
    std::io::stdout().is_terminal()
}

pub(crate) fn stderr_is_terminal() -> bool {
    std::io::stderr().is_terminal()
}

pub(crate) fn terminal_width() -> usize {
    crossterm::terminal::size().map_or(80, |(width, _)| usize::from(width).max(20))
}

/// Writes to standard error: the first text to a pipe or a file, the other one to a terminal. That one may be empty.
pub(crate) fn notice(plain: &str, pretty: impl FnOnce(Paint) -> String) {
    if !stderr_is_terminal() {
        eprintln!("{plain}");
        return;
    }
    let pretty = pretty(Paint::stderr());
    if !pretty.is_empty() {
        eprintln!("{pretty}");
    }
}

impl Paint {
    pub fn stdout() -> Self {
        Self::when(stdout_is_terminal())
    }

    pub fn stderr() -> Self {
        Self::when(stderr_is_terminal())
    }

    #[cfg(test)]
    pub fn plain() -> Self {
        Self { colors: false }
    }

    fn when(is_terminal: bool) -> Self {
        let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let is_dumb = std::env::var_os("TERM").is_some_and(|term| term == "dumb");
        let colors = is_terminal && !is_set("NO_COLOR") && !is_dumb;
        // Also turns the escape codes on in an old Windows console.
        #[cfg(windows)]
        let colors = colors && crossterm::ansi_support::supports_ansi();
        Self { colors }
    }

    fn with(self, style: ContentStyle, text: &str) -> String {
        if self.colors && !text.is_empty() {
            style.apply(text).to_string()
        } else {
            text.to_owned()
        }
    }

    pub fn same(self, text: &str) -> String {
        text.to_owned()
    }

    pub fn bold(self, text: &str) -> String {
        self.with(ContentStyle::new().attribute(Attribute::Bold), text)
    }

    pub fn dim(self, text: &str) -> String {
        self.with(ContentStyle::new().attribute(Attribute::Dim), text)
    }

    pub fn accent(self, text: &str) -> String {
        self.with(ContentStyle::new().with(Color::DarkCyan), text)
    }

    pub fn good(self, text: &str) -> String {
        self.with(ContentStyle::new().with(Color::DarkGreen), text)
    }

    pub fn attention(self, text: &str) -> String {
        self.with(ContentStyle::new().with(Color::DarkYellow), text)
    }

    pub fn bad(self, text: &str) -> String {
        self.with(ContentStyle::new().with(Color::DarkRed), text)
    }
}
