//! Edits: a range of lines and a text in it that must occur once.

use std::fs;
use std::ops::Range;
use std::path::Path;

use harness_types::RejectionCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::paths::resolve_workspace_path;
use super::write::{build_unified_diff, PreparedWrite};
use super::{compute_blake3, format_numbered_slice, stale_revision};
use crate::journal::ChangeOperation;
use crate::ToolsError;

/// Single line-anchored edit hunk for h.edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditHunk {
    pub start: usize,
    pub end: usize,
    pub old_anchor: String,
    pub new_text: String,
}

/// Resolve raw h.edit args. A hunk names lines, or as {old, new} a text that occurs once in the file.
pub fn resolve_edit_args(
    workspace_root: &Path,
    user_path: &str,
    edits: Value,
    expected_rev: Option<String>,
) -> Result<(Vec<EditHunk>, String), ToolsError> {
    let raw: Vec<Value> = match edits {
        Value::Array(v) => v,
        v @ Value::Object(_) => vec![v],
        other => return Err(ToolsError::InvalidArgument(format!("edits must be an array of hunks, got {other}"))),
    };
    if raw.is_empty() {
        return Err(no_hunks());
    }
    let is_string_hunk = |h: &Value| h.get("old").is_some() && h.get("start").is_none();
    // Line hunks always require the caller's expected_rev; only all-string edits may omit it.
    if !raw.iter().all(is_string_hunk) {
        let Some(rev) = &expected_rev else {
            return Err(ToolsError::InvalidArgument(
                "missing field `expected_rev` (required when any hunk uses start/end line numbers)".to_owned(),
            ));
        };
        if !raw.iter().any(is_string_hunk) {
            return Ok((serde_json::from_value(Value::Array(raw))?, rev.clone()));
        }
    }
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let bytes = fs::read(&wp.abs)?;
    let (_, rev_short) = compute_blake3(&bytes);
    let (text, _) = crate::text_codec::decode(&bytes)?;
    let mut hunks = Vec::with_capacity(raw.len());
    for h in raw {
        if !is_string_hunk(&h) {
            hunks.push(serde_json::from_value::<EditHunk>(h)?);
            continue;
        }
        let old = h.get("old").and_then(Value::as_str).unwrap_or_default().to_owned();
        let new = h
            .get("new")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolsError::InvalidArgument("string hunk needs `new` (string)".to_owned()))?
            .to_owned();
        if old.is_empty() {
            return Err(ToolsError::InvalidArgument("string hunk `old` must be non-empty".to_owned()));
        }
        let (hay, needle) = (text.replace("\r\n", "\n"), old.replace("\r\n", "\n"));
        let (count, positions) = anchor_matches(&hay, &needle);
        if count != 1 {
            let must = format!("`old` must occur exactly once in {}, found {count}", wp.display);
            return Err(ToolsError::InvalidArgument(if count > 0 {
                let line = |&p: &usize| hay[..p].matches('\n').count() + 1;
                let lines: Vec<usize> = positions.iter().take(5).map(line).collect();
                format!("{must} (lines {lines:?}); add surrounding text to make it unique")
            } else if let Some(closest) = closest_lines(&hay, &needle) {
                format!("{must}; the closest lines of the file are:\n{closest}")
            } else {
                format!("{must}, and no lines of the file are close to it")
            }));
        }
        let p = positions[0];
        let start = hay[..p].matches('\n').count() + 1;
        // End line is the line of the needle's last char; byte-minus-one would split a multi-byte char.
        let end = hay[..p + needle.len()].matches('\n').count() + 1 - usize::from(needle.ends_with('\n'));
        hunks.push(EditHunk { start, end, old_anchor: old, new_text: new });
    }
    Ok((hunks, expected_rev.unwrap_or(rev_short)))
}

/// The numbered lines that share the most words with a text that is not in the file, so that the next try needs no
/// reading. `None` if they share less than half of them.
fn closest_lines(text: &str, old: &str) -> Option<String> {
    const MAX_LINES: usize = 40;
    let words = |line: &str| -> Vec<String> {
        line.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).map(str::to_owned).collect()
    };
    let wanted = words(old);
    let known: std::collections::HashSet<_> = wanted.iter().collect();
    let lines: Vec<&str> = text.lines().collect();
    let hits: Vec<usize> =
        lines.iter().map(|line| words(line).iter().filter(|word| known.contains(word)).count()).collect();
    let size = old.trim_end().lines().count().clamp(1, lines.len().max(1));
    // The first of equal places.
    let (at, best) = hits
        .windows(size)
        .map(|window| window.iter().sum::<usize>())
        .enumerate()
        .max_by_key(|&(at, hits)| (hits, std::cmp::Reverse(at)))?;
    if best == 0 || best * 2 < wanted.len() {
        return None;
    }
    let shown = at.saturating_sub(1)..(at + size.min(MAX_LINES) + 1).min(lines.len());
    Some(shown.map(|i| format!("{}: {}", i + 1, lines[i])).collect::<Vec<_>>().join("\n"))
}

fn no_hunks() -> ToolsError {
    ToolsError::InvalidArgument("edits must contain at least one edit hunk".to_owned())
}

/// Validate expected_rev and unique line-range anchors, then compute new bytes and unified diff.
pub fn prepare_edit(
    workspace_root: &Path,
    user_path: &str,
    edits: Vec<EditHunk>,
    expected_rev: &str,
) -> Result<PreparedWrite, ToolsError> {
    if edits.is_empty() {
        return Err(no_hunks());
    }
    if expected_rev.trim().is_empty() {
        return Err(ToolsError::InvalidArgument("expected_rev must be non-empty".to_owned()));
    }

    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let before_bytes = fs::read(&wp.abs)?;
    let (before_blake3, before_rev_short) = compute_blake3(&before_bytes);
    let (before_text, encoding) = crate::text_codec::decode(&before_bytes)?;
    let crlf = before_text.contains("\r\n") && before_text.matches("\r\n").count() == before_text.matches('\n').count();
    let lines = split_lines_preserve_ending(&before_text);
    let total_lines = lines.len();

    if expected_rev != before_rev_short && expected_rev != before_blake3 {
        let last = (edits[0].start.clamp(1, total_lines.max(1)) + 7).min(total_lines);
        return Err(stale_revision(
            &wp.display,
            format!("stale revision on {}: expected {expected_rev}, actual {before_rev_short}", wp.display),
            Some(expected_rev),
            (&before_blake3, &before_rev_short),
            &lines,
            (last.saturating_sub(14).max(1), last),
        ));
    }

    // Relocate a hunk whose anchor misses its range but occurs exactly once in the file.
    let relocated: Vec<EditHunk> = edits
        .iter()
        .map(|h| match relocate_unique_anchor(h, &lines, total_lines) {
            Some((start, end)) => EditHunk { start, end, ..h.clone() },
            None => h.clone(),
        })
        .collect();
    let mut sorted_edits: Vec<&EditHunk> = relocated.iter().collect();
    sorted_edits.sort_by_key(|h| (h.start, h.end));
    let mut line_offsets = vec![0usize];
    for line in &lines {
        line_offsets.push(line_offsets[line_offsets.len() - 1] + line.len());
    }

    // Each hunk replaces the byte span of its anchor in the whole text.
    let mut replacements: Vec<(Range<usize>, String, &EditHunk)> = Vec::with_capacity(sorted_edits.len());
    for hunk in sorted_edits {
        if hunk.start == 0 || hunk.end < hunk.start || hunk.end > total_lines {
            let numbered = if total_lines == 0 {
                String::new()
            } else {
                let clamped_start = hunk.start.clamp(1, total_lines);
                let ctx_start = clamped_start.saturating_sub(3).max(1);
                let ctx_end = hunk.end.max(clamped_start).saturating_add(3).min(total_lines);
                format_numbered_slice(&lines, ctx_start, ctx_end)
            };
            let nearby_match_lines =
                find_nearby_match_lines(&lines, hunk.start, hunk.end, total_lines, &hunk.old_anchor);
            let hint = if nearby_match_lines.is_empty() {
                "hint: check total_lines and actual_rev_short in error detail".to_owned()
            } else {
                let joined = nearby_match_lines.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
                format!("hint: anchor first line found near line(s) [{joined}]")
            };
            return Err(ToolsError::rejected(
                RejectionCode::AnchorMismatch,
                format!(
                    "edit range [{}, {}] out of bounds for {} (total lines: {}); {}",
                    hunk.start, hunk.end, wp.display, total_lines, hint
                ),
                json!({
                    "path": wp.display,
                    "start": hunk.start,
                    "end": hunk.end,
                    "total_lines": total_lines,
                    "context_slice": numbered,
                    "actual_rev_short": before_rev_short,
                    "nearby_match_lines": nearby_match_lines,
                }),
            ));
        }

        let range_start = line_offsets[hunk.start - 1];
        let range_text = &before_text[range_start..line_offsets[hunk.end]];
        let (match_count, positions) = anchor_matches(range_text, &hunk.old_anchor);
        let located = match match_count {
            1 => {
                let (mut start, mut new_text) = (positions[0], hunk.new_text.as_str());
                let end = start + hunk.old_anchor.len();
                // An anchor starting with \n on a \r\n break: keep the break untouched, or drop its \r as well.
                if hunk.old_anchor.starts_with('\n') && range_text[..start].ends_with('\r') {
                    match new_text.strip_prefix("\r\n").or_else(|| new_text.strip_prefix('\n')) {
                        Some(rest) => {
                            start += 1;
                            new_text = rest;
                        }
                        None => start -= 1,
                    }
                }
                let new_text =
                    if crlf { new_text.replace("\r\n", "\n").replace('\n', "\r\n") } else { new_text.to_owned() };
                Some((start..end, new_text))
            }
            0 => locate_anchor_with_eol_fallback(range_text, &hunk.old_anchor, &hunk.new_text),
            _ => None,
        };
        let Some((span, new_text)) = located else {
            return Err(build_anchor_mismatch_error(
                &wp.display,
                hunk,
                match_count,
                &lines,
                total_lines,
                &before_rev_short,
            ));
        };
        replacements.push((range_start + span.start..range_start + span.end, new_text, hunk));
    }

    // Only edits of the same text overlap; two separate places on one line are fine.
    replacements.sort_by_key(|(span, ..)| span.start);
    let overlap = replacements.windows(2).find(|w| w[1].0.start < w[0].0.end);
    let out_text = match overlap {
        None => replace_spans(&before_text, replacements.iter().map(|(span, new, _)| (span.clone(), new.as_str()))),
        Some(pair) => merge_overlapping(&before_text, &replacements).ok_or_else(|| {
            let (a, b) = (pair[0].2, pair[1].2);
            ToolsError::InvalidArgument(format!(
                "overlapping edits: lines [{}, {}] and [{}, {}] change the same text; merge them into one edit",
                a.start, a.end, b.start, b.end
            ))
        })?,
    };

    let after_bytes = encoding.encode(&out_text)?;
    let (after_blake3, after_rev_short) = compute_blake3(&after_bytes);
    let unified_diff = build_unified_diff(&wp.display, &before_text, &out_text);

    Ok(PreparedWrite {
        wp,
        operation: ChangeOperation::Replace,
        before_bytes: Some(before_bytes),
        before_rev_short: Some(before_rev_short),
        before_blake3: Some(before_blake3),
        after_bytes,
        after_rev_short,
        after_blake3,
        unified_diff,
    })
}

/// The text with every span replaced. The spans are in order and apart from each other.
fn replace_spans<'a>(text: &str, spans: impl Iterator<Item = (Range<usize>, &'a str)>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (span, new) in spans {
        out.push_str(&text[cursor..span.start]);
        out.push_str(new);
        cursor = span.end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Edits whose anchors share text that none of them changes: what an edit repeats of its anchor only says where it is.
/// None where two edits change the same text, or where the result depends on how the repeated text is matched.
fn merge_overlapping(text: &str, edits: &[(Range<usize>, String, &EditHunk)]) -> Option<String> {
    let merge = |end_first: bool| {
        let mut spans: Vec<_> = edits.iter().map(|(span, new, _)| changed_part(text, span, new, end_first)).collect();
        spans.retain(|(span, new)| !(span.is_empty() && new.is_empty()));
        spans.sort_by_key(|(span, _)| (span.start, span.end));
        let is_apart = spans.windows(2).all(|w| w[0].0.end <= w[1].0.start && w[0].0 != w[1].0);
        is_apart.then(|| replace_spans(text, spans.into_iter()))
    };
    merge(false).filter(|merged| merge(true).as_ref() == Some(merged))
}

/// An edit without the text that its anchor and its new text begin and end with.
fn changed_part<'a>(text: &str, span: &Range<usize>, new: &'a str, end_first: bool) -> (Range<usize>, &'a str) {
    let (mut old, mut new, mut start) = (&text[span.clone()], new, span.start);
    for at_end in [end_first, !end_first] {
        if at_end {
            let same = old.chars().rev().zip(new.chars().rev()).take_while(|(a, b)| a == b);
            let len: usize = same.map(|(c, _)| c.len_utf8()).sum();
            (old, new) = (&old[..old.len() - len], &new[..new.len() - len]);
        } else {
            let len: usize = old.chars().zip(new.chars()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum();
            (old, new, start) = (&old[len..], &new[len..], start + len);
        }
    }
    (start..start + old.len(), new)
}

pub(super) fn split_lines_preserve_ending(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

fn normalize_crlf_with_map(text: &str) -> (String, Vec<usize>) {
    let mut norm = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            map.push(i);
            norm.push('\n');
            i += 2;
        } else {
            let ch = text[i..].chars().next().expect("valid utf-8 boundary");
            let clen = ch.len_utf8();
            for b in 0..clen {
                map.push(i + b);
            }
            norm.push(ch);
            i += clen;
        }
    }
    map.push(bytes.len());
    (norm, map)
}

/// KMP over UTF-8 bytes preserves overlaps in O(hay + needle) time. A match
/// necessarily begins on a UTF-8 boundary. Keep only the first five offsets
/// for diagnostics, but retain the exact count even on repetitive input.
pub(super) fn anchor_matches(hay: &str, needle: &str) -> (usize, Vec<usize>) {
    if needle.is_empty() || needle.len() > hay.len() {
        return (0, Vec::new());
    }
    let needle = needle.as_bytes();
    let mut prefix = vec![0usize; needle.len()];
    let mut matched = 0;
    for i in 1..needle.len() {
        while matched > 0 && needle[i] != needle[matched] {
            matched = prefix[matched - 1];
        }
        matched += usize::from(needle[i] == needle[matched]);
        prefix[i] = matched;
    }

    let mut count = 0;
    let mut offsets = Vec::new();
    matched = 0;
    for (i, byte) in hay.bytes().enumerate() {
        while matched > 0 && byte != needle[matched] {
            matched = prefix[matched - 1];
        }
        matched += usize::from(byte == needle[matched]);
        if matched == needle.len() {
            count += 1;
            if offsets.len() < 5 {
                offsets.push(i + 1 - matched);
            }
            matched = prefix[matched - 1];
        }
    }
    (count, offsets)
}

/// Locate an anchor after EOL normalisation: its byte span in the original text and the new text in that place's EOL style.
fn locate_anchor_with_eol_fallback(
    range_text: &str,
    old_anchor: &str,
    new_text: &str,
) -> Option<(Range<usize>, String)> {
    if old_anchor.is_empty() {
        return None;
    }
    let norm_anchor = old_anchor.replace("\r\n", "\n");
    let (norm_range, norm_to_orig) = normalize_crlf_with_map(range_text);
    let (_, positions) = anchor_matches(&norm_range, &norm_anchor);
    let [norm_start] = positions[..] else {
        return None;
    };
    let norm_end = norm_start + norm_anchor.len();
    let orig_start = norm_to_orig[norm_start];
    let orig_end = norm_to_orig[norm_end];

    let crlf_count = range_text.matches("\r\n").count();
    let total_lf = range_text.bytes().filter(|&b| b == b'\n').count();
    let lf_only_count = total_lf.saturating_sub(crlf_count);
    let normalized_new = if crlf_count > lf_only_count {
        new_text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new_text.replace("\r\n", "\n")
    };

    Some((orig_start..orig_end, normalized_new))
}

/// Returns the line span of the anchor's single whole-file occurrence when it misses the given range.
fn relocate_unique_anchor(hunk: &EditHunk, lines: &[&str], total_lines: usize) -> Option<(usize, usize)> {
    if hunk.old_anchor.is_empty() || total_lines == 0 {
        return None;
    }
    let in_bounds = hunk.start >= 1 && hunk.end >= hunk.start && hunk.end <= total_lines;
    if in_bounds {
        let range_text = lines[(hunk.start - 1)..hunk.end].concat();
        let norm_range = range_text.replace("\r\n", "\n");
        let norm_anchor = hunk.old_anchor.replace("\r\n", "\n");
        if range_text.contains(&hunk.old_anchor) || norm_range.contains(&norm_anchor) {
            return None;
        }
    }
    let full = lines.concat();
    let (norm_full, norm_to_orig) = normalize_crlf_with_map(&full);
    let norm_anchor = hunk.old_anchor.replace("\r\n", "\n");
    let (_, positions) = anchor_matches(&norm_full, &norm_anchor);
    let [norm_start] = positions[..] else {
        return None;
    };
    let orig_start = norm_to_orig[norm_start];
    let orig_last = norm_to_orig[norm_start + norm_anchor.len()] - 1;
    let mut offset = 0usize;
    let (mut start_line, mut end_line) = (0usize, 0usize);
    for (i, line) in lines.iter().enumerate() {
        let next = offset + line.len();
        if start_line == 0 && orig_start < next {
            start_line = i + 1;
        }
        if orig_last < next {
            end_line = i + 1;
            break;
        }
        offset = next;
    }
    (start_line >= 1 && end_line >= start_line).then_some((start_line, end_line))
}

fn find_nearby_match_lines(
    lines: &[&str],
    start: usize,
    end: usize,
    total_lines: usize,
    old_anchor: &str,
) -> Vec<usize> {
    let norm_anchor = old_anchor.replace("\r\n", "\n");
    let first_line = norm_anchor.split('\n').next().unwrap_or("");
    if first_line.is_empty() {
        return Vec::new();
    }
    let win_start = start.saturating_sub(15).max(1);
    let win_end = end.saturating_add(15).min(total_lines);
    let mut hits = Vec::new();
    for ln in win_start..=win_end {
        if strip_line_ending(lines[ln - 1]).contains(first_line) {
            hits.push(ln);
        }
    }
    hits
}

fn build_anchor_mismatch_error(
    display_path: &str,
    hunk: &EditHunk,
    match_count: usize,
    lines: &[&str],
    total_lines: usize,
    actual_rev_short: &str,
) -> ToolsError {
    let ctx_start = hunk.start.saturating_sub(3).max(1);
    let ctx_end = (hunk.end + 3).min(total_lines);
    let numbered = format_numbered_slice(lines, ctx_start, ctx_end);
    let nearby_match_lines = if match_count == 0 {
        find_nearby_match_lines(lines, hunk.start, hunk.end, total_lines, &hunk.old_anchor)
    } else {
        Vec::new()
    };

    let hint = if match_count > 1 {
        "hint: narrow [start, end] or include more context lines in old_anchor".to_owned()
    } else if !nearby_match_lines.is_empty() {
        let joined = nearby_match_lines.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
        format!("hint: anchor first line found near line(s) [{joined}]")
    } else {
        "hint: check context_slice and actual_rev_short in error detail".to_owned()
    };

    ToolsError::rejected(
        RejectionCode::AnchorMismatch,
        format!(
            "anchor mismatch on {} lines [{}, {}]: matched {} times (must be exactly 1); {}",
            display_path, hunk.start, hunk.end, match_count, hint
        ),
        json!({
            "path": display_path,
            "start": hunk.start,
            "end": hunk.end,
            "match_count": match_count,
            "context_slice": numbered,
            "actual_rev_short": actual_rev_short,
            "nearby_match_lines": nearby_match_lines,
        }),
    )
}

pub(super) fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}
