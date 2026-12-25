//! Codex apply_patch parsing and planning: unified diff headers, out-of-order/fuzzy fallback,
//! rich mismatch diagnostics, and optional per-file partial planning.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::files::{compute_blake3, resolve_workspace_path};
use crate::ToolsError;
use harness_types::RejectionCode;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub header: Option<String>,
    /// Unified diff header trailing context is advisory only (never hard-fails if missing).
    pub soft_header: bool,
    /// Optional 0-based line hint parsed from unified diff headers like @@ -145,7 +145,7 @@.
    pub hint_line: Option<usize>,
    /// `@@ -N,0 +M @@`: the added lines go after line N of the original file.
    pub insert_at: Option<usize>,
    pub old: Vec<String>,
    pub new: Vec<String>,
    /// (index in `old`, index in `new`) of every context line.
    pub context: Vec<(usize, usize)>,
    pub eof: bool,
}

impl Hunk {
    fn push_context(&mut self, line: &str) {
        self.context.push((self.old.len(), self.new.len()));
        self.old.push(line.to_owned());
        self.new.push(line.to_owned());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PatchOp {
    Add { path: String, content: String },
    Delete { path: String },
    Update { path: String, move_to: Option<String>, hunks: Vec<Hunk> },
}

impl PatchOp {
    pub(crate) fn display_path(&self) -> &str {
        match self {
            PatchOp::Add { path, .. } | PatchOp::Delete { path } | PatchOp::Update { path, .. } => path,
        }
    }
}

/// Every path the patch touches, move targets included, in patch order. `None` when it does not parse.
pub fn patch_paths(patch: &str) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for op in parse(patch).ok()? {
        paths.push(op.display_path().to_owned());
        if let PatchOp::Update { move_to: Some(target), .. } = op {
            paths.push(target);
        }
    }
    Some(paths)
}

/// One planned file action.
#[derive(Debug)]
pub(crate) enum Planned {
    Write(crate::files::PreparedWrite),
    Delete {
        path: String,
        expected_rev: String,
    },
    /// Between the write and the delete of a move: the new file gets the access rights of the old one.
    CopyMode {
        from: PathBuf,
        to: PathBuf,
    },
    /// After the write of a move that only changes the case of the name on a file system that ignores it.
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
}

/// The plan of one PatchOp (a move becomes several actions).
#[derive(Debug)]
pub(crate) struct PlannedOp {
    pub path: String,
    pub actions: Vec<Planned>,
}

/// Why one PatchOp failed.
#[derive(Debug, Clone)]
pub(crate) struct PatchOpError {
    pub path: String,
    pub message: String,
    pub is_anchor_mismatch: bool,
    pub detail: Option<serde_json::Value>,
}

/// The result per file: the files that passed, and every failure.
#[derive(Debug)]
pub(crate) struct PlanBatch {
    pub valid: Vec<PlannedOp>,
    pub errors: Vec<PatchOpError>,
}

fn bad(msg: impl Into<String>) -> ToolsError {
    ToolsError::InvalidArgument(format!("apply_patch: {}", msg.into()))
}

/// Parses the line '@@ ...':
/// - a range header of a unified diff '@@ -old[,len] +new[,len] @@ [optional ctx]'
///   -> (trailing_ctx, soft_header=true, hint_line=Some(old.saturating_sub(1)), insert_at=old if len is 0)
/// - the Codex form '@@ fn main'
///   -> (Some("fn main"), soft_header=false, hint_line=None, insert_at=None)
fn parse_hunk_header(raw: &str) -> (Option<String>, bool, Option<usize>, Option<usize>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, false, None, None);
    }
    if let Some(after_minus) = trimmed.strip_prefix('-') {
        if let Some(close_idx) = after_minus.find("@@") {
            let range_part = after_minus[..close_idx].trim();
            let trailing = after_minus[close_idx + 2..].trim();
            let mut parts = range_part.split_whitespace();
            if let (Some(old_spec), Some(new_spec), None) = (parts.next(), parts.next(), parts.next()) {
                let old_start = old_spec.split(',').next().and_then(|s| s.parse::<usize>().ok());
                let old_len_ok = old_spec.split_once(',').is_none_or(|(_, len)| len.parse::<usize>().is_ok());
                let new_ok = new_spec.strip_prefix('+').is_some_and(|rest| {
                    let mut sp = rest.split(',');
                    sp.next().is_some_and(|s| s.parse::<usize>().is_ok())
                        && sp.next().is_none_or(|s| s.parse::<usize>().is_ok())
                        && sp.next().is_none()
                });
                if let (Some(old_line), true, true) = (old_start, old_len_ok, new_ok) {
                    let hint = Some(old_line.saturating_sub(1));
                    let ctx = (!trailing.is_empty()).then(|| trailing.to_owned());
                    return (ctx, true, hint, old_spec.ends_with(",0").then_some(old_line));
                }
            }
        }
    }
    (Some(trimmed.to_owned()), false, None, None)
}

/// Git writes "\ No newline at end of file" below the last line; an update keeps the ending of the file anyway.
const NO_NEWLINE: &str = "\\ ";

pub(crate) fn parse(patch: &str) -> Result<Vec<PatchOp>, ToolsError> {
    let text = patch.replace("\r\n", "\n");
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let mut start = 0;
    while lines.get(start).is_some_and(|l| l.trim().is_empty()) {
        start += 1;
    }
    if lines.get(start).map(|l| l.trim()) != Some("*** Begin Patch") {
        return Err(bad("patch must start with '*** Begin Patch'"));
    }
    if lines.last().map(|l| l.trim()) != Some("*** End Patch") || lines.len() <= start + 1 {
        return Err(bad("patch must end with '*** End Patch'"));
    }
    let body = &lines[start + 1..lines.len() - 1];
    let mut ops = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let line = body[i];
        if line.trim().is_empty() {
            i += 1;
        } else if let Some(p) = line.strip_prefix("*** Add File: ") {
            i += 1;
            let mut content = String::new();
            while i < body.len() && body[i].starts_with('+') {
                content.push_str(&body[i][1..]);
                content.push('\n');
                i += 1;
            }
            if body.get(i).is_some_and(|l| l.starts_with(NO_NEWLINE)) {
                content.pop();
                i += 1;
            }
            ops.push(PatchOp::Add { path: p.trim().to_owned(), content });
        } else if let Some(p) = line.strip_prefix("*** Delete File: ") {
            ops.push(PatchOp::Delete { path: p.trim().to_owned() });
            i += 1;
        } else if let Some(p) = line.strip_prefix("*** Update File: ") {
            i += 1;
            let mut move_to = None;
            if let Some(m) = body.get(i).and_then(|l| l.strip_prefix("*** Move to: ")) {
                move_to = Some(m.trim().to_owned());
                i += 1;
            }
            let mut hunks: Vec<Hunk> = Vec::new();
            let mut cur: Option<Hunk> = None;
            // Lines without even the leading space. Between lines of a hunk they are blank context,
            // before a header they only separate the sections.
            let mut blank = 0;
            while i < body.len() {
                let l = body[i];
                if l == "*** End of File" {
                    if let Some(h) = cur.as_mut() {
                        (0..std::mem::take(&mut blank)).for_each(|_| h.push_context(""));
                        h.eof = true;
                    }
                } else if l.starts_with("*** ") {
                    break;
                } else if l == "@@" || l.starts_with("@@ ") {
                    hunks.extend(cur.take());
                    blank = 0;
                    let (header, soft_header, hint_line, insert_at) = parse_hunk_header(&l[2..]);
                    cur = Some(Hunk { header, soft_header, hint_line, insert_at, ..Default::default() });
                } else if l.is_empty() {
                    blank += 1;
                } else if !l.starts_with(NO_NEWLINE) {
                    let h = cur.get_or_insert_with(Hunk::default);
                    (0..std::mem::take(&mut blank)).for_each(|_| h.push_context(""));
                    match l.chars().next() {
                        Some(' ') => h.push_context(&l[1..]),
                        Some('-') => h.old.push(l[1..].to_owned()),
                        Some('+') => h.new.push(l[1..].to_owned()),
                        _ => return Err(bad(format!("unexpected line in hunk of {p}: {l:?}"))),
                    }
                }
                i += 1;
            }
            hunks.extend(cur.take());
            if hunks.is_empty() && move_to.is_none() {
                return Err(bad(format!("Update File {p} has no hunks")));
            }
            ops.push(PatchOp::Update { path: p.trim().to_owned(), move_to, hunks });
        } else {
            return Err(bad(format!("unexpected line: {line:?}")));
        }
    }
    if ops.is_empty() {
        return Err(bad("patch contains no file operations"));
    }
    Ok(ops)
}

fn normalize_loose(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        let mapped = match ch {
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{3000}' => ' ',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
            other => other,
        };
        if mapped.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(mapped);
            prev_ws = false;
        }
    }
    out
}

fn line_eq(a: &str, b: &str, level: u8) -> bool {
    match level {
        0 => a == b,
        1 => a.trim_end() == b.trim_end(),
        2 => a.trim() == b.trim(),
        _ => normalize_loose(a) == normalize_loose(b),
    }
}

fn find_all(lines: &[String], pat: &[String], from: usize, eof: bool, level: u8) -> Vec<usize> {
    if pat.len() > lines.len() {
        return vec![];
    }
    let last = lines.len() - pat.len();
    if from > last {
        return vec![];
    }
    (from..=last)
        .filter(|&i| (!eof || i == last) && pat.iter().enumerate().all(|(k, p)| line_eq(&lines[i + k], p, level)))
        .collect()
}

fn find_header_in_range(lines: &[String], header: &str, start: usize, end: usize) -> Option<usize> {
    if start >= end || end > lines.len() {
        return None;
    }
    (0..=3).find_map(|level| (start..end).find(|&i| line_eq(&lines[i], header, level)))
}

/// For a hunk that fits nowhere: the closest source lines with their numbers and the first line that differs
/// (at most 10 lines, about 700 characters).
fn build_mismatch_diagnostic(
    lines: &[String],
    pat: &[String],
    hint_line: Option<usize>,
) -> (String, serde_json::Value) {
    if lines.is_empty() || pat.is_empty() {
        return (String::new(), json!({}));
    }
    let trimmed_pat: Vec<&str> = pat.iter().map(|s| s.trim()).collect();
    let mut best_start: Option<usize> = None;
    let mut best_score: usize = 0;
    let mut best_dist: usize = usize::MAX;
    let mut scored_starts = BTreeSet::new();

    for (pi, &pline) in trimmed_pat.iter().enumerate() {
        if pline.is_empty() {
            continue;
        }
        for (li, file_line) in lines.iter().enumerate() {
            if file_line.trim() == pline {
                scored_starts.insert(li.saturating_sub(pi));
            }
        }
        if scored_starts.len() >= 128 {
            break;
        }
    }
    if let Some(hl) = hint_line {
        scored_starts.insert(hl.min(lines.len().saturating_sub(1)));
    }

    let max_start = lines.len().saturating_sub(1);
    for cand in scored_starts {
        let start = cand.min(max_start);
        let mut score = 0usize;
        for (k, &pline) in trimmed_pat.iter().enumerate() {
            if let Some(fl) = lines.get(start + k) {
                let ft = fl.trim();
                if ft == pline {
                    score += if pline.is_empty() { 1 } else { 3 };
                } else if !pline.is_empty() && normalize_loose(ft) == normalize_loose(pline) {
                    score += 2;
                }
            }
        }
        let dist = hint_line.map_or(0, |hl| start.abs_diff(hl));
        if score > best_score || (score == best_score && score > 0 && dist < best_dist) {
            best_score = score;
            best_dist = dist;
            best_start = Some(start);
        }
    }

    let Some(start) = best_start else {
        return (String::new(), json!({}));
    };

    let mut first_diff: Option<(usize, &str, &str)> = None;
    for (k, p) in pat.iter().enumerate() {
        if let Some(fl) = lines.get(start + k) {
            if fl.trim() != p.trim() {
                first_diff = Some((start + k + 1, p.as_str(), fl.as_str()));
                break;
            }
        }
    }

    let win_start = start.saturating_sub(1);
    let win_end = (start + pat.len().min(8) + 1).min(lines.len());
    let mut snippet = String::new();
    for (idx, line) in lines.iter().enumerate().take(win_end).skip(win_start) {
        let line_str = format!("{}: {line}\n", idx + 1);
        if snippet.len() + line_str.len() > 700 {
            snippet.push_str("...\n");
            break;
        }
        snippet.push_str(&line_str);
    }

    let mut note = format!("; closest match near line {}", start + 1);
    if let Some((ln, expected, actual)) = first_diff {
        note.push_str(&format!(
            " (first mismatch at line {ln}: expected {:?}, actual {:?})",
            expected.trim(),
            actual.trim()
        ));
    }
    if !snippet.is_empty() {
        note.push_str(&format!("\nActual lines:\n{}", snippet.trim_end()));
    }
    let detail = json!({
        "closest_line": start + 1,
        "context_slice": snippet.trim_end(),
    });
    (note, detail)
}

pub(crate) fn apply_hunks(path: &str, text: &str, hunks: &[Hunk]) -> Result<String, ToolsError> {
    let norm = text.replace("\r\n", "\n");
    let ends_nl = norm.is_empty() || norm.ends_with('\n');
    let mut lines: Vec<String> = if norm.is_empty() {
        vec![]
    } else {
        norm.strip_suffix('\n').unwrap_or(&norm).split('\n').map(str::to_owned).collect()
    };
    let total = lines.len();
    let mut cursor = 0usize;
    // Set by a stacked "@@ class A" header: the next hunk has to lie below it.
    let mut scope = 0usize;
    // (position, lines removed, lines added) of every hunk applied so far.
    let mut applied: Vec<(usize, usize, usize)> = vec![];
    for (n, h) in hunks.iter().enumerate() {
        let floor = std::mem::take(&mut scope);
        let mut header_locked = false;
        if let Some(header) = &h.header {
            let hit = find_header_in_range(&lines, header, cursor, lines.len())
                .or_else(|| find_header_in_range(&lines, header, floor, cursor));
            match hit {
                Some(i) => {
                    cursor = i + 1;
                    header_locked = !h.soft_header;
                }
                None if h.soft_header => {
                    // Unified diff trailing context is advisory; continue matching by hunk body.
                }
                None => {
                    return Err(ToolsError::rejected(
                        RejectionCode::AnchorMismatch,
                        format!("apply_patch: hunk {} of {path}: context line {header:?} not found", n + 1),
                        json!({ "path": path, "hunk": n + 1, "header": header }),
                    ));
                }
            }
        }
        if h.old.is_empty() {
            if h.new.is_empty() {
                if header_locked {
                    scope = cursor;
                }
                continue;
            }
            let at = match h.insert_at {
                _ if h.eof || lines.is_empty() => lines.len(),
                _ if header_locked => cursor,
                // Follow what earlier hunks moved.
                Some(line) if line <= total => {
                    applied.iter().fold(
                        line,
                        |at, &(pos, removed, added)| {
                            if at < pos {
                                at
                            } else {
                                at.max(pos + removed) - removed + added
                            }
                        },
                    )
                }
                None if !h.soft_header => lines.len(),
                _ => {
                    return Err(ToolsError::rejected(
                        RejectionCode::AnchorMismatch,
                        format!(
                            "apply_patch: hunk {} of {path}: only added lines, and the line numbers do not say where; add a context line above or below them",
                            n + 1
                        ),
                        json!({ "path": path, "hunk": n + 1 }),
                    ));
                }
            };
            lines.splice(at..at, h.new.iter().cloned());
            applied.push((at, 0, h.new.len()));
            cursor = at + h.new.len();
            continue;
        }

        // 1) Try searching forward from cursor with progressive tolerance levels 0..=3.
        let mut found = (0..=3)
            .map(|level| find_all(&lines, &h.old, cursor, h.eof, level))
            .find(|hits| !hits.is_empty())
            .unwrap_or_default();
        // 2) If not found at or after cursor, fall back to full-file search (handles out-of-order hunks).
        //    An explicit header allows no other place; its hunk may only repeat it or start above it.
        let fallback_from = if header_locked { cursor.saturating_sub(h.old.len()) } else { floor };
        let used_full_fallback = if found.is_empty() && cursor > fallback_from {
            found = (0..=3)
                .map(|level| find_all(&lines, &h.old, fallback_from, h.eof, level))
                .find(|hits| !hits.is_empty())
                .unwrap_or_default();
            true
        } else {
            false
        };

        // For explicit Codex header matches found after the header, retain first-match semantics.
        if header_locked && !used_full_fallback {
            found.truncate(1);
        } else if found.len() > 1 {
            // If unified diff header provided a line hint, disambiguate when one candidate is uniquely closest within 25 lines.
            if let Some(hl) = h.hint_line {
                let mut by_dist: Vec<(usize, usize)> = found.iter().map(|&pos| (pos.abs_diff(hl), pos)).collect();
                by_dist.sort_unstable();
                if by_dist[0].0 <= 25 && by_dist[0].0 < by_dist[1].0 {
                    found = vec![by_dist[0].1];
                }
            }
        }

        let pos = match found.len() {
            1 => found[0],
            0 => {
                // The lines may well exist elsewhere: say where they were expected.
                let below =
                    h.header.as_ref().filter(|_| header_locked).map(|s| format!(" below {s:?}")).unwrap_or_default();
                let (diag, mut detail) = build_mismatch_diagnostic(&lines, &h.old, h.hint_line);
                if let Some(obj) = detail.as_object_mut() {
                    obj.insert("path".to_owned(), json!(path));
                    obj.insert("hunk".to_owned(), json!(n + 1));
                    obj.insert("first_line".to_owned(), json!(h.old[0]));
                }
                return Err(ToolsError::rejected(
                    RejectionCode::AnchorMismatch,
                    format!(
                        "apply_patch: hunk {} of {path}: context not found{below} (first line {:?}){diag}",
                        n + 1,
                        h.old[0]
                    ),
                    detail,
                ));
            }
            k => {
                let match_lines: Vec<usize> = found.iter().take(10).map(|p| p + 1).collect();
                let joined = match_lines.iter().map(usize::to_string).collect::<Vec<_>>().join(", ");
                return Err(ToolsError::rejected(
                    RejectionCode::AnchorMismatch,
                    format!(
                        "apply_patch: hunk {} of {path}: context is ambiguous ({k} matches at lines {joined}); add more context",
                        n + 1
                    ),
                    json!({
                        "path": path,
                        "hunk": n + 1,
                        "match_lines": match_lines,
                    }),
                ));
            }
        };
        // Context may have matched loosely; it stays as the file has it.
        let mut new = h.new.clone();
        for &(old_at, new_at) in &h.context {
            new[new_at].clone_from(&lines[pos + old_at]);
        }
        lines.splice(pos..pos + h.old.len(), new);
        applied.push((pos, h.old.len(), h.new.len()));
        cursor = pos + h.new.len();
    }
    let mut out = lines.join("\n");
    if ends_nl && !lines.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

/// The new path if `dest` is the same file under a name that differs only in case (Windows, macOS).
fn recased(root: &Path, file: &Path, dest: &str) -> Result<Option<PathBuf>, ToolsError> {
    if resolve_workspace_path(root, dest)?.abs != file {
        return Ok(None);
    }
    let lower = |name: &OsStr| name.to_string_lossy().to_lowercase();
    let (Some(old), Some(new)) = (file.file_name(), Path::new(dest).file_name()) else { return Ok(None) };
    Ok((old != new && lower(old) == lower(new)).then(|| file.with_file_name(new)))
}

fn plan_single_op(root: &Path, op: PatchOp, touched: &mut BTreeSet<String>) -> Result<PlannedOp, ToolsError> {
    let mut claim = |p: &str| -> Result<crate::files::WorkspacePath, ToolsError> {
        let wp = resolve_workspace_path(root, p)?;
        if !touched.insert(wp.display.clone()) {
            return Err(bad(format!("duplicate path in patch: {p}")));
        }
        Ok(wp)
    };

    match op {
        PatchOp::Add { path, content } => {
            let wp = claim(&path)?;
            if wp.abs.exists() {
                return Err(bad(format!("Add File {path}: file already exists")));
            }
            let prepared = crate::files::prepare_write(root, &path, &content, Default::default())?;
            Ok(PlannedOp { path, actions: vec![Planned::Write(prepared)] })
        }
        PatchOp::Delete { path } => {
            let wp = claim(&path)?;
            let raw = fs::read(&wp.abs).map_err(|_| bad(format!("Delete File {path}: file not found")))?;
            Ok(PlannedOp {
                path: path.clone(),
                actions: vec![Planned::Delete { path, expected_rev: compute_blake3(&raw).0 }],
            })
        }
        PatchOp::Update { path, move_to, hunks } => {
            let wp = claim(&path)?;
            let raw = fs::read(&wp.abs).map_err(|_| bad(format!("Update File {path}: file not found")))?;
            let (full, _) = compute_blake3(&raw);
            let (text, encoding) = crate::text_codec::decode(&raw)?;
            let new_lf = apply_hunks(&path, &text, &hunks)?;
            let new_text = crate::text_codec::match_eol(&text, &new_lf);
            let bytes = encoding.encode(&new_text).map_err(|err| bad(format!("{path}: {err}")))?;
            match move_to {
                None => {
                    let prepared = crate::files::prepare_write_bytes(
                        root,
                        &path,
                        &new_text,
                        crate::files::WriteOptions { expected_rev: Some(full), force: false },
                        Some(bytes),
                    )?;
                    Ok(PlannedOp { path, actions: vec![Planned::Write(prepared)] })
                }
                Some(dest) => {
                    if let Some(to) = recased(root, &wp.abs, &dest)? {
                        let prepared = crate::files::prepare_write_bytes(
                            root,
                            &path,
                            &new_text,
                            crate::files::WriteOptions { expected_rev: Some(full), force: false },
                            Some(bytes),
                        )?;
                        let actions = vec![Planned::Write(prepared), Planned::Rename { from: wp.abs, to }];
                        return Ok(PlannedOp { path, actions });
                    }
                    let dwp = claim(&dest)?;
                    if dwp.abs.exists() {
                        return Err(bad(format!("Move to {dest}: destination already exists")));
                    }
                    let prepared =
                        crate::files::prepare_write_bytes(root, &dest, &new_text, Default::default(), Some(bytes))?;
                    Ok(PlannedOp {
                        path: path.clone(),
                        actions: vec![
                            Planned::Write(prepared),
                            Planned::CopyMode { from: wp.abs, to: dwp.abs },
                            Planned::Delete { path, expected_rev: full },
                        ],
                    })
                }
            }
        }
    }
}

/// Plans every file of the patch without stopping at the first failure: all failures are reported at once,
/// and partial=true can commit file by file.
pub(crate) fn plan_batch(root: &Path, ops: Vec<PatchOp>) -> PlanBatch {
    let mut touched = BTreeSet::new();
    let mut valid = Vec::with_capacity(ops.len());
    let mut errors = Vec::new();
    for op in ops {
        let display_path = op.display_path().to_owned();
        match plan_single_op(root, op, &mut touched) {
            Ok(planned) => valid.push(planned),
            Err(err) => {
                let is_anchor = err.rejection_code() == Some(RejectionCode::AnchorMismatch);
                let detail = err.rejection_detail().cloned();
                errors.push(PatchOpError {
                    path: display_path,
                    message: err.to_string(),
                    is_anchor_mismatch: is_anchor,
                    detail,
                });
            }
        }
    }
    PlanBatch { valid, errors }
}

/// Checks every file and returns one plan. A single failure refuses the whole patch before anything is written,
/// with all failures in one message.
pub(crate) fn plan(root: &Path, ops: Vec<PatchOp>) -> Result<Vec<Planned>, ToolsError> {
    let batch = plan_batch(root, ops);
    if batch.errors.is_empty() {
        return Ok(batch.valid.into_iter().flat_map(|op| op.actions).collect());
    }
    let valid_files: Vec<&str> = batch.valid.iter().map(|op| op.path.as_str()).collect();
    if batch.errors.len() == 1 && valid_files.is_empty() {
        let e = &batch.errors[0];
        return if e.is_anchor_mismatch {
            Err(ToolsError::rejected(
                RejectionCode::AnchorMismatch,
                e.message.clone(),
                e.detail.clone().unwrap_or_else(|| json!({ "path": e.path })),
            ))
        } else {
            Err(ToolsError::InvalidArgument(e.message.clone()))
        };
    }

    let any_anchor = batch.errors.iter().any(|e| e.is_anchor_mismatch);
    let mut msg = String::new();
    if batch.errors.len() == 1 {
        msg.push_str(&batch.errors[0].message);
    } else {
        msg.push_str(&format!("apply_patch: {} file(s) failed validation (nothing written):\n", batch.errors.len()));
        for (idx, e) in batch.errors.iter().enumerate() {
            if idx > 0 {
                msg.push('\n');
            }
            msg.push_str(&format!("[{}] {}", idx + 1, e.message));
        }
    }
    if !valid_files.is_empty() {
        msg.push_str(&format!(
            "\n({} other file(s) validated cleanly: {}; pass {{ partial: true }} to commit valid files while reporting failures)",
            valid_files.len(),
            valid_files.join(", ")
        ));
    }

    if any_anchor {
        let failed_json: Vec<serde_json::Value> = batch
            .errors
            .iter()
            .map(|e| {
                json!({
                    "path": e.path,
                    "error": e.message,
                    "detail": e.detail,
                })
            })
            .collect();
        Err(ToolsError::rejected(
            RejectionCode::AnchorMismatch,
            msg,
            json!({
                "valid_files": valid_files,
                "failed": failed_json,
            }),
        ))
    } else {
        Err(ToolsError::InvalidArgument(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_three_operations() {
        let ops = parse("*** Begin Patch\n*** Add File: a.txt\n+x\n+y\n*** Delete File: b.txt\n*** Update File: c.txt\n*** Move to: d.txt\n@@ fn main\n ctx\n-old\n+new\n*** End Patch\n").unwrap();
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[0], PatchOp::Add { path: "a.txt".into(), content: "x\ny\n".into() });
        match &ops[2] {
            PatchOp::Update { move_to, hunks, .. } => {
                assert_eq!(move_to.as_deref(), Some("d.txt"));
                assert_eq!(hunks[0].header.as_deref(), Some("fn main"));
                assert!(!hunks[0].soft_header);
                assert_eq!(hunks[0].hint_line, None);
                assert_eq!(hunks[0].old, ["ctx", "old"]);
                assert_eq!(hunks[0].new, ["ctx", "new"]);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parses_unified_diff_headers_without_treating_range_as_context() {
        let ops = parse("*** Begin Patch\n*** Update File: a.js\n@@ -145,7 +145,7 @@\n keep\n-old\n+new\n@@ -21,13 +21,15 @@ function draw()\n a\n-b\n+B\n*** End Patch\n").unwrap();
        let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
        assert_eq!(hunks[0].header, None);
        assert!(hunks[0].soft_header);
        assert_eq!(hunks[0].hint_line, Some(144));
        assert_eq!(hunks[1].header.as_deref(), Some("function draw()"));
        assert!(hunks[1].soft_header);
        assert_eq!(hunks[1].hint_line, Some(20));
    }

    #[test]
    fn unified_diff_header_disambiguates_and_handles_out_of_order_hunks() {
        let mut lines = vec!["// top".to_string(), "let x = 1;".to_string(), "return x;".to_string()];
        for i in 0..46 {
            lines.push(format!("// filler {i}"));
        }
        lines.push("let x = 1;".to_string());
        lines.push("return x;".to_string());
        let src = format!("{}\n", lines.join("\n"));

        let ops = parse(
            "*** Begin Patch\n*** Update File: f.js\n@@ -50,2 +50,2 @@\n-let x = 1;\n+let x = 50;\n return x;\n@@ -2,2 +2,2 @@\n-let x = 1;\n+let x = 2;\n return x;\n*** End Patch\n",
        )
        .unwrap();
        let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
        let out = apply_hunks("f.js", &src, hunks).unwrap();
        let out_lines: Vec<&str> = out.lines().collect();
        assert_eq!(out_lines[1], "let x = 2;");
        assert_eq!(out_lines[49], "let x = 50;");
    }

    #[test]
    fn rejects_missing_markers() {
        assert!(parse("*** Add File: a\n+x\n").is_err());
    }

    #[test]
    fn trailing_whitespace_fallback_and_ambiguity() {
        let h = |old: &[&str], new: &[&str]| Hunk {
            old: old.iter().map(|s| s.to_string()).collect(),
            new: new.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(apply_hunks("f", "a  \nb\n", &[h(&["a"], &["z"])]).unwrap(), "z\nb\n");
        let amb = apply_hunks("f", "a\nb\na\n", &[h(&["a"], &["z"])]).unwrap_err();
        assert!(amb.to_string().contains("lines 1, 3"), "{amb}");
        let miss = apply_hunks("f", "alpha\nbeta\ngamma\n", &[h(&["alpha", "WRONG", "gamma"], &["z"])]).unwrap_err();
        assert!(miss.to_string().contains("closest match near line 1"), "{miss}");
        assert!(miss.to_string().contains("2: beta"), "{miss}");
    }

    #[test]
    fn loose_unicode_and_whitespace_fallback_matches_unique_line() {
        let h = Hunk { old: vec!["// don't drop — ok".into()], new: vec!["// fixed".into()], ..Default::default() };
        let out = apply_hunks("f", "// don\u{2019}t   drop - ok\nnext\n", &[h]).unwrap();
        assert_eq!(out, "// fixed\nnext\n");
    }

    fn patched(src: &str, body: &str) -> Result<String, ToolsError> {
        let ops = parse(&format!("*** Begin Patch\n*** Update File: f\n{body}*** End Patch\n")).unwrap();
        let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
        apply_hunks("f", src, hunks)
    }

    #[test]
    fn an_explicit_header_keeps_its_hunk_out_of_earlier_code() {
        let src = "fn a() {\n    x = 1;\n}\nfn b() {\n    y = 1;\n}\n";
        let err = patched(src, "@@ fn b() {\n-    x = 1;\n+    x = 2;\n").unwrap_err();
        assert_eq!(err.rejection_code(), Some(RejectionCode::AnchorMismatch));
        assert!(err.to_string().contains("context not found below \"fn b() {\""), "{err}");
        // A hunk may repeat the header line, or start above it.
        let out = patched(src, "@@ fn b() {\n }\n fn b() {\n-    y = 1;\n+    y = 2;\n").unwrap();
        assert_eq!(out, src.replace("y = 1", "y = 2"));
    }

    #[test]
    fn stacked_headers_narrow_the_place_step_by_step() {
        let src = "class A:\n    def run():\n        x = 1\nclass B:\n    def run():\n        x = 1\n";
        let out = patched(src, "@@ class B:\n@@     def run():\n-        x = 1\n+        x = 2\n").unwrap();
        assert_eq!(out, "class A:\n    def run():\n        x = 1\nclass B:\n    def run():\n        x = 2\n");
        // Not in B: never reach back into A.
        for inner in ["@@     def gone():", "@@"] {
            let src = "class A:\n    def gone():\n        x = 1\nclass B:\n    pass\n";
            let result = patched(src, &format!("@@ class B:\n{inner}\n-        x = 1\n+        x = 2\n"));
            assert_eq!(result.unwrap_err().rejection_code(), Some(RejectionCode::AnchorMismatch), "{inner}");
        }
    }

    #[test]
    fn added_lines_go_where_the_hunk_says() {
        let src = "a\nb\nc\n";
        assert_eq!(patched(src, "@@ a\n+new\n").unwrap(), "a\nnew\nb\nc\n");
        // git diff -U0 counts lines in the original file, whatever earlier hunks added.
        assert_eq!(patched(src, "@@ -1,0 +2,2 @@\n+1\n+2\n@@ -2,0 +5 @@\n+3\n").unwrap(), "a\n1\n2\nb\n3\nc\n");
        assert_eq!(patched(src, "@@ -0,0 +1 @@\n+top\n").unwrap(), "top\na\nb\nc\n");
        // No place given, or the end asked for.
        assert_eq!(patched(src, "@@\n+end\n").unwrap(), "a\nb\nc\nend\n");
        assert_eq!(patched(src, "@@ a\n+end\n*** End of File\n").unwrap(), "a\nb\nc\nend\n");
        // Line numbers that fit neither the hunk nor the file are no place at all.
        for header in ["@@ -2,3 +2,4 @@", "@@ -9,0 +10 @@"] {
            let result = patched(src, &format!("{header}\n+new\n"));
            assert_eq!(result.unwrap_err().rejection_code(), Some(RejectionCode::AnchorMismatch), "{header}");
        }
    }

    #[test]
    fn loosely_matched_context_stays_as_the_file_has_it() {
        let src = "// don\u{2019}t  touch\n\told();\n    end\n";
        let out = patched(src, " // don't touch\n-old();\n+\tnew();\n end\n").unwrap();
        assert_eq!(out, src.replace("old", "new"));
    }
}
