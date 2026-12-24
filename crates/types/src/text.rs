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

#[cfg(test)]
mod tests {
    use super::*;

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
