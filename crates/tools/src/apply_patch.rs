//! Codex apply_patch 补丁解析与规划：先在内存中全部校验并算出新内容，再交给网关逐文件写入。
//! Codex apply_patch parsing and planning: validate everything in memory first, the gateway then writes per file.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::files::{compute_blake3, resolve_workspace_path};
use crate::ToolsError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub header: Option<String>,
    pub old: Vec<String>,
    pub new: Vec<String>,
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PatchOp {
    Add { path: String, content: String },
    Delete { path: String },
    Update { path: String, move_to: Option<String>, hunks: Vec<Hunk> },
}

/// 规划后的单文件动作 / One planned file action.
#[derive(Debug)]
pub(crate) enum Planned {
    Write(crate::files::PreparedWrite),
    Delete { path: String, expected_rev: String },
}

fn bad(msg: impl Into<String>) -> ToolsError {
    ToolsError::InvalidArgument(format!("apply_patch: {}", msg.into()))
}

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
            while i < body.len() {
                let l = body[i];
                if l == "*** End of File" {
                    if let Some(h) = cur.as_mut() {
                        h.eof = true;
                    }
                } else if l.starts_with("*** ") {
                    break;
                } else if l == "@@" || l.starts_with("@@ ") {
                    hunks.extend(cur.take());
                    let header = l[2..].trim();
                    cur = Some(Hunk {
                        header: (!header.is_empty()).then(|| header.to_owned()),
                        old: vec![],
                        new: vec![],
                        eof: false,
                    });
                } else {
                    let h = cur.get_or_insert_with(|| Hunk { header: None, old: vec![], new: vec![], eof: false });
                    match l.chars().next() {
                        None => {
                            h.old.push(String::new());
                            h.new.push(String::new());
                        }
                        Some(' ') => {
                            h.old.push(l[1..].to_owned());
                            h.new.push(l[1..].to_owned());
                        }
                        Some('-') => h.old.push(l[1..].to_owned()),
                        Some('+') => h.new.push(l[1..].to_owned()),
                        Some(_) => return Err(bad(format!("unexpected line in hunk of {p}: {l:?}"))),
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

fn find_all(lines: &[String], pat: &[String], from: usize, eof: bool, level: u8) -> Vec<usize> {
    if pat.len() > lines.len() {
        return vec![];
    }
    let last = lines.len() - pat.len();
    let eq = |a: &str, b: &str| match level {
        0 => a == b,
        1 => a.trim_end() == b.trim_end(),
        _ => a.trim() == b.trim(),
    };
    (from..=last)
        .filter(|&i| (!eof || i == last) && pat.iter().enumerate().all(|(k, p)| eq(&lines[i + k], p)))
        .collect()
}

pub(crate) fn apply_hunks(path: &str, text: &str, hunks: &[Hunk]) -> Result<String, ToolsError> {
    let norm = text.replace("\r\n", "\n");
    let ends_nl = norm.is_empty() || norm.ends_with('\n');
    let mut lines: Vec<String> = if norm.is_empty() {
        vec![]
    } else {
        norm.strip_suffix('\n').unwrap_or(&norm).split('\n').map(str::to_owned).collect()
    };
    let mut cursor = 0usize;
    for (n, h) in hunks.iter().enumerate() {
        if let Some(header) = &h.header {
            let hit = (cursor..lines.len()).find(|&i| lines[i] == *header)
                .or_else(|| (cursor..lines.len()).find(|&i| lines[i].trim_end() == header.trim_end()))
                .or_else(|| (cursor..lines.len()).find(|&i| lines[i].trim() == header.trim()));
            match hit {
                Some(i) => cursor = i + 1,
                None => return Err(bad(format!("hunk {} of {path}: context line {header:?} not found", n + 1))),
            }
        }
        if h.old.is_empty() {
            let at = lines.len();
            lines.extend(h.new.iter().cloned());
            cursor = at + h.new.len();
            continue;
        }
        let mut found = (0..=2).map(|level| find_all(&lines, &h.old, cursor, h.eof, level))
            .find(|hits| !hits.is_empty()).unwrap_or_default();
        if h.header.is_some() { found.truncate(1); }
        let pos = match found.len() {
            1 => found[0],
            0 => {
                return Err(bad(format!(
                    "hunk {} of {path}: context not found (first line {:?})",
                    n + 1,
                    h.old[0]
                )))
            }
            k => {
                return Err(bad(format!(
                    "hunk {} of {path}: context is ambiguous ({k} matches); add more context",
                    n + 1
                )))
            }
        };
        lines.splice(pos..pos + h.old.len(), h.new.iter().cloned());
        cursor = pos + h.new.len();
    }
    let mut out = lines.join("\n");
    if !lines.is_empty() && ends_nl {
        out.push('\n');
    }
    Ok(out)
}

pub(crate) fn plan(root: &Path, ops: Vec<PatchOp>) -> Result<Vec<Planned>, ToolsError> {
    let mut seen = BTreeSet::new();
    let mut claim = |p: &str| -> Result<crate::files::WorkspacePath, ToolsError> {
        let wp = resolve_workspace_path(root, p)?;
        if !seen.insert(wp.key.clone()) {
            return Err(bad(format!("path {p} appears more than once in the patch")));
        }
        Ok(wp)
    };
    let mut out = Vec::new();
    for op in ops {
        match op {
            PatchOp::Add { path, content } => {
                let wp = claim(&path)?;
                if wp.abs.exists() {
                    return Err(bad(format!("Add File {path}: file already exists")));
                }
                out.push(Planned::Write(crate::files::prepare_write(
                    root, &path, &content, Default::default(),
                )?));
            }
            PatchOp::Delete { path } => {
                let wp = claim(&path)?;
                let raw = fs::read(&wp.abs).map_err(|_| bad(format!("Delete File {path}: file not found")))?;
                out.push(Planned::Delete { path, expected_rev: compute_blake3(&raw).1 });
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
                    None => out.push(Planned::Write(crate::files::prepare_write_bytes(
                        root, &path, &new_text,
                        crate::files::WriteOptions { expected_rev: Some(full), force: false },
                        Some(bytes),
                    )?)),
                    Some(dest) => {
                        let dwp = claim(&dest)?;
                        if dwp.abs.exists() {
                            return Err(bad(format!("Move to {dest}: destination already exists")));
                        }
                        out.push(Planned::Write(crate::files::prepare_write_bytes(
                            root, &dest, &new_text, Default::default(), Some(bytes),
                        )?));
                        out.push(Planned::Delete { path, expected_rev: full });
                    }
                }
            }
        }
    }
    Ok(out)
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
                assert_eq!(hunks[0].old, ["ctx", "old"]);
                assert_eq!(hunks[0].new, ["ctx", "new"]);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn rejects_missing_markers() {
        assert!(parse("*** Add File: a\n+x\n").is_err());
    }

    #[test]
    fn trailing_whitespace_fallback_and_ambiguity() {
        let h = |old: &[&str], new: &[&str]| Hunk {
            header: None,
            old: old.iter().map(|s| s.to_string()).collect(),
            new: new.iter().map(|s| s.to_string()).collect(),
            eof: false,
        };
        assert_eq!(apply_hunks("f", "a  \nb\n", &[h(&["a"], &["z"])]).unwrap(), "z\nb\n");
        assert!(apply_hunks("f", "a\nb\na\n", &[h(&["a"], &["z"])]).is_err());
        assert!(apply_hunks("f", "a\n", &[h(&["q"], &["z"])]).is_err());
    }
}
