//! Text helpers shared by every crate.

/// The first `max` characters of a text, followed by `mark` if there are more.
pub fn clip_chars(text: &str, max: usize, mark: &str) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}{mark}", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_cut_between_characters_and_marked_only_when_cut() {
        assert_eq!(clip_chars("额度用完了", 2, "…"), "额度…");
        assert_eq!(clip_chars("额度", 2, "…"), "额度");
        assert_eq!(clip_chars("abc", 2, ""), "ab");
        assert_eq!(clip_chars("a", 0, "..."), "...");
        assert_eq!(clip_chars("", 0, "..."), "");
    }
}
