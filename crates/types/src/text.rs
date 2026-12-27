//! Text helpers shared by every crate.

/// The first `max` characters of a text, followed by `mark` if there are more.
pub fn clip_chars(text: &str, max: usize, mark: &str) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}{mark}", &text[..end]),
        None => text.to_owned(),
    }
}

/// The last `max` characters of a text.
pub fn tail_chars(text: &str, max: usize) -> &str {
    let after = text.char_indices().map(|(at, _)| at).chain([text.len()]).nth_back(max);
    &text[after.unwrap_or(0)..]
}

/// What a panic said, for one that was caught or that ended a thread or a task.
pub fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_owned())
}

/// How many lines the unified diff of one file adds and removes. What comes before the first hunk is the header.
pub fn diff_line_counts(unified_diff: &str) -> (usize, usize) {
    let (mut added, mut removed) = (0, 0);
    for line in unified_diff.lines().skip_while(|line| !line.starts_with("@@ ")) {
        match line.as_bytes().first() {
            Some(b'+') => added += 1,
            Some(b'-') => removed += 1,
            _ => {}
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_header_of_a_diff_is_not_counted() {
        let hunk = "@@ -1,3 +1,4 @@\n a\n--- old\n+++ new\n+x\n z\n";
        assert_eq!(diff_line_counts(&format!("--- a/f\n+++ b/f\n{hunk}")), (2, 1));
        assert_eq!(diff_line_counts(hunk), (2, 1));
        assert_eq!(diff_line_counts(""), (0, 0));
    }

    #[test]
    fn the_end_of_a_text_starts_at_a_character() {
        assert_eq!(tail_chars("额度用完了", 2), "完了");
        assert_eq!(tail_chars("额度", 2), "额度");
        assert_eq!(tail_chars("额度", 5), "额度");
        assert_eq!(tail_chars("ab", 0), "");
        assert_eq!(tail_chars("", 3), "");
    }

    #[test]
    fn a_text_is_cut_between_characters_and_marked_only_when_cut() {
        assert_eq!(clip_chars("额度用完了", 2, "…"), "额度…");
        assert_eq!(clip_chars("额度", 2, "…"), "额度");
        assert_eq!(clip_chars("abc", 2, ""), "ab");
        assert_eq!(clip_chars("a", 0, "..."), "...");
        assert_eq!(clip_chars("", 0, "..."), "");
    }
}
