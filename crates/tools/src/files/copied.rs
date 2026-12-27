//! Edits whose old text a model copied from a picture: a space, a backtick or the width of a mark may be wrong in it.

use std::path::Path;

use serde_json::Value;
use similar::{capture_diff_slices, Algorithm, DiffOp, DiffTag, TextDiff};

use super::edit::anchor_matches;
use super::paths::resolve_workspace_path;

/// Fewer characters could stand anywhere.
const MIN_CHARS: usize = 8;

/// Replaces an old text that is not in the file by the one place that differs from it in such characters only, and
/// takes the same characters over into the new text. Returns how many texts it replaced. The edit itself is as strict
/// as ever.
pub fn correct_copied_edits(workspace: &Path, path: &str, edits: &mut Value) -> usize {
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
        if let Some((old, new)) = correct(&text, &old, &new).or_else(|| near(&text, &old, &new)) {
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

/// A text with slips needs so many characters besides spaces to be recognized.
const NEAR_MIN_CHARS: usize = 20;
/// So many places are compared at most. A text that fits more of them says too little.
const NEAR_MAX_PLACES: usize = 40;

/// Words, runs of white space and single marks.
fn tokens(text: &str) -> Vec<&str> {
    let kind = |c: char| match c {
        c if c.is_whitespace() => 0,
        c if c.is_alphanumeric() || c == '_' => 1,
        _ => 2,
    };
    let mut tokens = Vec::new();
    let mut from = 0;
    let mut last = None;
    for (at, c) in text.char_indices() {
        if last.is_some_and(|last| last != kind(c) || last == 2) {
            tokens.push(&text[from..at]);
            from = at;
        }
        last = Some(kind(c));
    }
    if from < text.len() {
        tokens.push(&text[from..]);
    }
    tokens
}

fn solid(tokens: &[&str]) -> usize {
    tokens.iter().flat_map(|token| token.chars()).filter(|c| !c.is_whitespace()).count()
}

/// A place in the file that an old text means: its first token, the tokens, how they differ, and by how many characters.
struct Place<'a> {
    at: usize,
    tokens: Vec<&'a str>,
    ops: Vec<DiffOp>,
    cost: usize,
}

/// How an old text lies in some lines of the file. The parts of the lines before and behind it do not count.
fn place<'a>(old: &[&str], lines: &'a str, base: usize) -> Option<Place<'a>> {
    let all = tokens(lines);
    let is_equal = |op: &&DiffOp| op.tag() == DiffTag::Equal;
    let ops = capture_diff_slices(Algorithm::Myers, old, &all);
    let (first, last) = (ops.iter().find(is_equal)?, ops.iter().rev().find(is_equal)?);
    if first.old_range().start != 0 || last.old_range().end != old.len() {
        return None;
    }
    let (from, to) = (first.new_range().start, last.new_range().end);
    let tokens = all[from..to].to_vec();
    let ops = capture_diff_slices(Algorithm::Myers, old, &tokens);
    let mut cost = 0;
    for op in ops.iter().filter(|op| op.tag() != DiffTag::Equal) {
        let (copied, real) = (&old[op.old_range()], &tokens[op.new_range()]);
        // A whole line too much or too few, or another indentation, is no slip.
        let ends = |tokens: &[&str]| tokens.concat().rsplit_once('\n').map(|(_, indent)| indent.to_owned());
        if ends(copied) != ends(real) || (ends(real).is_some() && solid(copied) + solid(real) > 0) {
            return None;
        }
        let (copied, real) = (copied.concat(), real.concat());
        let diff = TextDiff::from_chars(&copied, &real);
        cost += diff
            .ops()
            .iter()
            .filter(|op| op.tag() != DiffTag::Equal)
            .map(|op| op.old_range().len().max(op.new_range().len()))
            .sum::<usize>();
    }
    let at = base + all[..from].iter().map(|token| token.len()).sum::<usize>();
    Some(Place { at, tokens, ops, cost })
}

/// The one place that an old text with a few wrong characters means, and the new text for it: only what the two texts of
/// the edit differ in changes, all else stays as the file has it. `None` if another place is nearly as close, or if a slip
/// lies where the edit changes the text.
fn near(text: &str, old: &str, new: &str) -> Option<(String, String)> {
    let old = tokens(old);
    let size = solid(&old);
    if size < NEAR_MIN_CHARS {
        return None;
    }
    let is_word = |token: &&str| token.starts_with(|c: char| c.is_alphanumeric() || c == '_');
    let wanted: std::collections::HashSet<&str> = old.iter().copied().filter(is_word).collect();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut starts = vec![0];
    for line in &lines {
        starts.push(starts[starts.len() - 1] + line.len());
    }
    let hits: Vec<usize> =
        lines.iter().map(|line| tokens(line).iter().filter(|token| wanted.contains(*token)).count()).collect();
    let count = old.concat().trim_end_matches('\n').matches('\n').count() + 1;
    let sums: Vec<usize> = (0..lines.len()).map(|at| hits[at..].iter().take(count).sum()).collect();
    let most = *sums.iter().max()?;
    let likely: Vec<usize> = (0..lines.len()).filter(|&at| most > 0 && sums[at] * 5 >= most * 4).collect();
    if likely.is_empty() || likely.len() > NEAR_MAX_PLACES {
        return None;
    }
    let mut places: Vec<Place<'_>> = Vec::new();
    for at in likely {
        // A blank line more or less in the old text moves the end.
        for end in [at + count - 1, at + count, at + count + 1] {
            if end > at && end <= lines.len() {
                places.extend(place(&old, &text[starts[at]..starts[end]], starts[at]));
            }
        }
    }
    places.sort_by_key(|place| place.cost);
    let best = places.first().filter(|best| best.cost * 10 <= size)?;
    let end = |place: &Place<'_>| place.at + place.tokens.iter().map(|token| token.len()).sum::<usize>();
    let is_other = |place: &&Place<'_>| place.at >= end(best) || end(place) <= best.at;
    if places.iter().find(is_other).is_some_and(|other| other.cost < best.cost * 2 + 4) {
        return None;
    }

    // What the file has for each token of the old text. What it has besides goes with the token before.
    let mut from_file = vec![String::new(); old.len()];
    let mut slips = Vec::new();
    for op in &best.ops {
        let (copied, real) = (op.old_range(), op.new_range());
        if op.tag() == DiffTag::Equal {
            for (token, real) in copied.zip(real) {
                from_file[token].push_str(best.tokens[real]);
            }
        } else {
            let holder = if copied.is_empty() { copied.start - 1 } else { copied.start };
            from_file[holder].push_str(&best.tokens[real].concat());
            slips.push(copied);
        }
    }
    let new = tokens(new);
    let mut corrected = String::new();
    for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
        let changed = op.old_range();
        if op.tag() == DiffTag::Equal {
            corrected.push_str(&from_file[changed].concat());
        } else if slips.iter().any(|slip| slip.start <= changed.end && changed.start <= slip.end) {
            return None;
        } else {
            corrected.push_str(&new[op.new_range()].concat());
        }
    }
    let found = from_file.concat();
    (anchor_matches(text, &found).0 == 1).then_some((found, corrected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_with_slips_means_the_one_place_that_is_close() {
        let file = "def load(path, strict=False):\n    data = read_json(path)\n\n    if strict and not data:\n        raise MissingInput(path)\n    return data\n\ndef total(rows):\n    return sum(row.size_bytes for row in rows)\n\nlimit_a = settings.get('limit', 10)\nlimit_b = settings.get('limit', 20)\n";
        // A wrong name and a missing blank line where nothing changes: the file keeps its own.
        let old = "    data = read_jsom(path)\n    if strict and not data:\n        raise MissingInput(path)\n    return data";
        let (found, corrected) = near(file, old, &old.replace("return data", "return data or {}")).unwrap();
        assert!(file.contains(&found) && found.contains("read_json(path)\n\n    if"), "{found}");
        assert_eq!(corrected, found.replace("return data", "return data or {}"));
        // A part of a line, and new lines behind it.
        let old = "sum(row.size_byte for row in rows)";
        let (found, corrected) = near(file, old, &format!("{old} or 0\n\nEND = 1")).unwrap();
        assert_eq!(found, "sum(row.size_bytes for row in rows)");
        assert_eq!(corrected, "sum(row.size_bytes for row in rows) or 0\n\nEND = 1");

        for (why, old, new) in [
            ("two places are as close", "limit_c = settings.get('limit', 30)", "limit_c = settings.get('limit', 5)"),
            ("the slip is what changes", "sum(row.size_byte for row in rows)", "sum(row.size for row in rows)"),
            (
                "another indentation",
                "  if strict and not data:\n      raise MissingInput(path)\n  return data",
                "  return data",
            ),
            (
                "a line is missing",
                "def load(path, strict=False):\n    data = read_json(path)\n    return data",
                "x = 1",
            ),
            ("too short", "retrun data", "return 1"),
            ("nothing like it", "class Something(Base): value = compute(everything)", "x"),
        ] {
            assert_eq!(near(file, old, new), None, "{why}");
        }
    }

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
