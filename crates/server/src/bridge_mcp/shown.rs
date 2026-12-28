//! What the model has already seen in its present window.

use std::collections::HashSet;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

/// Shorter lines, such as a closing bracket, are everywhere and say nothing.
const MIN_LINE: usize = 13;
/// Lines in a row that make a passage. A few equal lines can come from different places.
const MIN_RUN: usize = 10;
/// Less text than this is not worth a note.
const MIN_BYTES: usize = 2_000;

#[derive(Default)]
pub(super) struct Shown {
    window: Option<String>,
    lines: HashSet<u64>,
    /// Whether a result has gone out as pictures.
    pub(super) pictures: bool,
    /// The rules for reading pictures that the window already holds.
    rules: HashSet<&'static str>,
}

impl Shown {
    /// A new window starts empty.
    pub(super) fn enter(&mut self, window: Option<&str>) {
        if self.window.as_deref() != window {
            *self = Self { window: window.map(str::to_owned), ..Self::default() };
        }
    }

    /// Takes in the rules for the pictures of a result, and returns those that the window does not hold yet.
    pub(super) fn new_rules(&mut self, mut rules: Vec<&'static str>) -> Vec<&'static str> {
        self.pictures = true;
        // Without a known window, the model may have lost what an earlier result said.
        if self.window.is_some() {
            rules.retain(|rule| self.rules.insert(rule));
        }
        rules
    }

    /// The next pictures say their rules again.
    pub(super) fn forget_rules(&mut self) {
        self.rules.clear();
    }

    /// Takes in a result, and returns how many of its lines stand in passages that the window already holds.
    pub(super) fn repeated(&mut self, text: &str) -> Option<usize> {
        let hasher = BuildHasherDefault::<DefaultHasher>::default();
        let lines = text.lines().map(str::trim).filter(|line| line.len() >= MIN_LINE);
        let lines: Vec<_> = lines.map(|line| (hasher.hash_one(line), line.len())).collect();
        let passages = lines.chunk_by(|a, b| self.lines.contains(&a.0) == self.lines.contains(&b.0));
        let old = passages.filter(|passage| passage.len() >= MIN_RUN && self.lines.contains(&passage[0].0));
        let (count, bytes) = old.flatten().fold((0, 0), |(count, bytes), line| (count + 1, bytes + line.1));
        self.lines.extend(lines.iter().map(|line| line.0));
        (bytes >= MIN_BYTES).then_some(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passage(name: &str, lines: usize) -> String {
        (0..lines).map(|n| format!("    let {name}_{n} = compute_the_value_of({n}, \"{name}\");\n")).collect()
    }

    #[test]
    fn only_a_passage_that_the_window_holds_is_repeated() {
        let mut shown = Shown::default();
        shown.enter(Some("one"));
        let (first, second) = (passage("first", 60), passage("second", 60));
        assert_eq!(shown.repeated(&first), None, "new");
        assert_eq!(shown.repeated(&second), None, "new");
        assert_eq!(shown.repeated(&format!("{}{first}", passage("third", 60))), Some(60));

        shown.enter(Some("one"));
        assert_eq!(shown.repeated(&second), Some(60));
        shown.enter(Some("two"));
        assert_eq!(shown.repeated(&second), None, "a new window has not seen it");
    }

    #[test]
    fn scattered_and_short_repeats_say_nothing() {
        let mut shown = Shown::default();
        let seen = passage("seen", 90);
        shown.repeated(&seen);
        let mixed: String =
            seen.lines().enumerate().map(|(n, line)| format!("{line}\nchanged line number {n}\n")).collect();
        assert_eq!(shown.repeated(&mixed), None);
        assert_eq!(shown.repeated(&passage("seen", 12)), None);
    }
}
