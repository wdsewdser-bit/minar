//! Edits whose old text a model copied from a picture: a space, a backtick or the width of a mark may be wrong in it.

use std::path::Path;

use serde_json::Value;
use similar::{DiffTag, TextDiff};

use super::edit::anchor_matches;
use super::paths::resolve_workspace_path;

/// Fewer characters could stand anywhere.
const MIN_CHARS: usize = 8;

/// Replaces an old text that is not in the file by the one place that differs from it in such characters only, and
/// takes the same characters over into the new text. Returns how many texts it replaced. The edit itself is as strict
/// as ever.
pub(crate) fn correct_copied_edits(workspace: &Path, path: &str, edits: &mut Value) -> usize {
    let Some(text) = resolve_workspace_path(workspace, path)
        .ok()
        .and_then(|place| std::fs::read(place.abs).ok())
        .and_then(|bytes| Some(crate::text_codec::decode(&bytes).ok()?.0.replace("\r\n", "\n")))
    else {
        return 0;
    };
    let hunks = match edits {
        Value::Array(hunks) => &mut hunks[..],
        hunk => std::slice::from_mut(hunk),
    };
    let mut corrected = 0;
    for hunk in hunks {
        let (old_key, new_key) = if hunk.get("start").is_some() { ("old_anchor", "new_text") } else { ("old", "new") };
        let (Some(old), Some(new)) = (hunk[old_key].as_str(), hunk[new_key].as_str()) else { continue };
        let (old, new) = (old.replace("\r\n", "\n"), new.replace("\r\n", "\n"));
        if anchor_matches(&text, &old).0 > 0 {
            continue;
        }
        if let Some((old, new)) = correct(&text, &old, &new) {
            hunk[old_key] = old.into();
            hunk[new_key] = new.into();
            corrected += 1;
        }
    }
    corrected
}

/// What a picture shows clearly of a character. `None` for a space and a backtick.
fn seen(c: char) -> Option<char> {
    match c {
        '`' => None,
        c if c.is_whitespace() => None,
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0),
        c => Some(c),
    }
}

/// The characters of a text that are seen, each with the unseen ones before it, and what stands behind the last one.
fn split(text: &str) -> (Vec<(&str, char)>, &str) {
    let mut chars = Vec::new();
    let mut from = 0;
    for (at, c) in text.char_indices().filter(|(_, c)| seen(*c).is_some()) {
        chars.push((&text[from..at], c));
        from = at + c.len_utf8();
    }
    (chars, &text[from..])
}

fn correct(text: &str, old: &str, new: &str) -> Option<(String, String)> {
    let (in_text, _) = split(text);
    let (in_old, behind_old) = split(old);
    if in_old.len() < MIN_CHARS {
        return None;
    }
    let mut places = in_text
        .windows(in_old.len())
        .enumerate()
        .filter(|(_, place)| place.iter().zip(&in_old).all(|(a, b)| seen(a.1) == seen(b.1)));
    let (at, place) = places.next()?;
    if places.next().is_some() {
        return None;
    }
    // At its ends the old text covers unseen characters of the file only where it has some itself, and no more lines.
    let before = tail_of(place[0].0, in_old[0].0);
    let next = in_text.get(at + in_old.len()).map_or_else(|| split(text).1, |(unseen, _)| unseen);
    let behind = head_of(next, behind_old);

    // In the parts that the new text keeps, the characters of the file take the place of the copied ones.
    let old_chars: Vec<char> = old.chars().collect();
    let mut from_file = vec![String::new(); old_chars.len()];
    let mut i = 0;
    for (n, (unseen, _)) in in_old.iter().enumerate() {
        let gap = if n == 0 { before } else { place[n].0 };
        let seen_at = i + unseen.chars().count();
        // What the file has where nothing was copied goes with the character behind it.
        let holder = if unseen.is_empty() { seen_at } else { i };
        from_file[holder].push_str(gap);
        from_file[seen_at].push(place[n].1);
        i = seen_at + 1;
    }
    if !behind_old.is_empty() {
        from_file[i].push_str(behind);
    }
    let new_chars: Vec<char> = new.chars().collect();
    let mut corrected = String::new();
    for op in TextDiff::from_chars(old, new).ops() {
        match op.tag() {
            DiffTag::Equal => corrected.extend(from_file[op.old_range()].iter().map(String::as_str)),
            _ => corrected.extend(&new_chars[op.new_range()]),
        }
    }
    let found: String = from_file.concat();
    (corrected != found).then_some((found, corrected))
}

/// The end of `unseen` with as many line breaks as `copied` has.
fn tail_of<'a>(unseen: &'a str, copied: &str) -> &'a str {
    if copied.is_empty() {
        return "";
    }
    let breaks = copied.matches('\n').count();
    unseen.rmatch_indices('\n').nth(breaks).map_or(unseen, |(at, _)| &unseen[at + 1..])
}

fn head_of<'a>(unseen: &'a str, copied: &str) -> &'a str {
    if copied.is_empty() {
        return "";
    }
    let breaks = copied.matches('\n').count();
    unseen.match_indices('\n').nth(breaks).map_or(unseen, |(at, _)| &unseen[..at])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_of_a_misread_text_changes_only_what_was_meant() {
        let file = "# 说明\n- 打开 `记账`：默认（关闭），见 config。\n\tlet total = `a` + b;\nend\n";
        for (old, new, found, corrected) in [
            // The width of the marks and the backticks are wrong, one word changes.
            (
                "- 打开 记账:默认(关闭)，见 config。",
                "- 打开 记账:默认(打开)，见 config。",
                "- 打开 `记账`：默认（关闭），见 config。",
                "- 打开 `记账`：默认（打开），见 config。",
            ),
            // The tab was read as spaces.
            ("    let total = a + b;", "    let total = a - b;", "\tlet total = `a` + b;", "\tlet total = `a` - b;"),
            // A line that is new stays as the model wrote it.
            (
                "    let total = a + b;\n",
                "    let total = a + b;\n    log(`x`);\n",
                "\tlet total = `a` + b;\n",
                "\tlet total = `a` + b;\n    log(`x`);\n",
            ),
        ] {
            assert_eq!(correct(file, old, new), Some((found.to_owned(), corrected.to_owned())), "{old}");
            assert!(file.contains(found));
        }
    }

    #[test]
    fn a_text_that_is_not_there_or_not_alone_is_not_corrected() {
        let file = "let first = 1;\nlet  first = 1;\nreturn first;\n";
        for old in ["let first=1;", "return second;", "let", "return firts;"] {
            assert_eq!(correct(file, old, "x"), None, "{old}");
        }
    }
}
