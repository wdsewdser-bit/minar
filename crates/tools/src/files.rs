//! 工作区文件读写、搜索（h.read / h.grep / h.edit / h.write）、BLAKE3 修订校验与 similar 内存 Diff。
//! Workspace file ops (h.read / h.grep / h.edit / h.write), BLAKE3 rev CAS, and similar in-memory diff.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::RejectionCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use similar::TextDiff;

use crate::journal::ChangeOperation;
use crate::ToolsError;

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// 规范化后的工作区受控路径 / Normalized path confined inside workspace root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspacePath {
    pub abs: PathBuf,
    pub display: String,
    pub key: String,
}

/// 计算原始字节的 BLAKE3 全哈希（64 位十六进制）与短修订号（前 8 位）。
/// Compute full 64-char hex BLAKE3 digest and 8-char short revision (rev_short).
pub fn compute_blake3(bytes: &[u8]) -> (String, String) {
    let full = blake3::hash(bytes).to_hex().to_string();
    let short = full[..8].to_owned();
    (full, short)
}

/// 将路径解析并限制在 workspace_root 之内，防止路径穿越与符号链接越界。
/// Resolve a user path and confine it inside workspace_root against traversal and symlink escapes.
pub fn resolve_workspace_path(
    workspace_root: &Path,
    user_path: &str,
) -> Result<WorkspacePath, ToolsError> {
    if user_path.is_empty() || user_path.contains('\0') {
        return Err(ToolsError::InvalidArgument(
            "path must be non-empty and free of NUL bytes".to_owned(),
        ));
    }

    let root_canon = fs::canonicalize(workspace_root)?;
    let candidate = Path::new(user_path);

    let rel_parts = if candidate.is_absolute() {
        let norm_candidate = normalize_lexical(candidate);
        let norm_root = normalize_lexical(workspace_root);
        if let Ok(rel) = strip_prefix_case_aware(&norm_candidate, &norm_root) {
            rel
        } else if let Ok(rel) = strip_prefix_case_aware(&norm_candidate, &root_canon) {
            rel
        } else {
            return Err(ToolsError::PathEscape {
                path: user_path.to_owned(),
            });
        }
    } else {
        let mut stack: Vec<String> = Vec::new();
        for comp in candidate.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(os) => {
                    stack.push(os.to_string_lossy().into_owned());
                }
                Component::ParentDir => {
                    if stack.pop().is_none() {
                        return Err(ToolsError::PathEscape {
                            path: user_path.to_owned(),
                        });
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(ToolsError::PathEscape {
                        path: user_path.to_owned(),
                    });
                }
            }
        }
        stack
    };

    let mut abs = root_canon.clone();
    for part in &rel_parts {
        abs.push(part);
    }

    // 校验已存在的最近祖先路径不通过符号链接逃出 workspace_root。
    // Verify the deepest existing ancestor does not symlink outside workspace_root.
    verify_ancestor_inside_root(&root_canon, &abs, user_path)?;

    let display = if rel_parts.is_empty() {
        ".".to_owned()
    } else {
        rel_parts.join("/")
    };
    let key = if cfg!(windows) {
        display.to_ascii_lowercase()
    } else {
        display.clone()
    };

    Ok(WorkspacePath { abs, display, key })
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn strip_prefix_case_aware(path: &Path, base: &Path) -> Result<Vec<String>, ()> {
    let p_comps: Vec<Component<'_>> = path.components().collect();
    let b_comps: Vec<Component<'_>> = base.components().collect();
    if p_comps.len() < b_comps.len() {
        return Err(());
    }
    for (pc, bc) in p_comps.iter().zip(b_comps.iter()) {
        let ps = pc.as_os_str().to_string_lossy();
        let bs = bc.as_os_str().to_string_lossy();
        let eq = if cfg!(windows) {
            ps.eq_ignore_ascii_case(&bs)
        } else {
            ps == bs
        };
        if !eq {
            return Err(());
        }
    }
    let mut rel = Vec::new();
    for comp in &p_comps[b_comps.len()..] {
        if let Component::Normal(s) = comp {
            rel.push(s.to_string_lossy().into_owned());
        }
    }
    Ok(rel)
}

fn verify_ancestor_inside_root(
    root_canon: &Path,
    abs: &Path,
    raw_user_path: &str,
) -> Result<(), ToolsError> {
    let mut probe = abs.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    if probe.exists() {
        let canon = fs::canonicalize(&probe)?;
        if !canon.starts_with(root_canon) {
            return Err(ToolsError::PathEscape {
                path: raw_user_path.to_owned(),
            });
        }
    }
    Ok(())
}

/// h.read 调用参数 / Parameters for h.read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOptions {
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
    #[serde(default)]
    pub outline_only: bool,
}

/// 大纲模式单条符号摘要 / Single symbol outline entry when outline_only is true.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineEntry {
    pub line: usize,
    pub text: String,
}

/// h.read 返回结构（携带 BLAKE3 完整摘要与前 8 位短修订号）。
/// Result of h.read carrying full BLAKE3 digest and 8-char rev_short.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    pub path: String,
    pub rev_short: String,
    pub blake3: String,
    pub bytes: u64,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub numbered_content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<OutlineEntry>,
}

/// 读取文件切片或符号大纲，并返回当前磁盘 BLAKE3 修订号。
/// Read a file line slice or symbol outline along with its disk BLAKE3 revision.
pub fn read_file(
    workspace_root: &Path,
    user_path: &str,
    opts: ReadOptions,
) -> Result<ReadResult, ToolsError> {
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let raw = fs::read(&wp.abs)?;
    let (blake3, rev_short) = compute_blake3(&raw);
    let text = String::from_utf8(raw.clone()).map_err(|_| {
        ToolsError::InvalidArgument(format!("file {} is not valid UTF-8", wp.display))
    })?;

    let lines = split_lines_preserve_ending(&text);
    let total_lines = lines.len();

    if let Some(s) = opts.start {
        if s == 0 {
            return Err(ToolsError::InvalidArgument(
                "start line must be >= 1".to_owned(),
            ));
        }
    }
    if let (Some(s), Some(e)) = (opts.start, opts.end) {
        if e < s {
            return Err(ToolsError::InvalidArgument(format!(
                "end line ({e}) must be >= start line ({s})"
            )));
        }
    }

    if opts.outline_only {
        let mut outline = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if is_outline_symbol(trimmed) {
                outline.push(OutlineEntry {
                    line: idx + 1,
                    text: strip_line_ending(line).to_owned(),
                });
            }
        }
        let numbered_content = outline
            .iter()
            .map(|o| format!("{}: {}", o.line, o.text))
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(ReadResult {
            path: wp.display,
            rev_short,
            blake3,
            bytes: raw.len() as u64,
            total_lines,
            start_line: 1,
            end_line: total_lines,
            content: String::new(),
            numbered_content,
            outline,
        });
    }

    if total_lines == 0 {
        return Ok(ReadResult {
            path: wp.display,
            rev_short,
            blake3,
            bytes: raw.len() as u64,
            total_lines: 0,
            start_line: 0,
            end_line: 0,
            content: String::new(),
            numbered_content: String::new(),
            outline: Vec::new(),
        });
    }

    let start_line = opts.start.unwrap_or(1).min(total_lines);
    let end_line = opts.end.unwrap_or(total_lines).min(total_lines).max(start_line);
    let slice = &lines[(start_line - 1)..end_line];
    let content = slice.concat();
    let numbered_content = format_numbered_slice(&lines, start_line, end_line);

    Ok(ReadResult {
        path: wp.display,
        rev_short,
        blake3,
        bytes: raw.len() as u64,
        total_lines,
        start_line,
        end_line,
        content,
        numbered_content,
        outline: Vec::new(),
    })
}

fn is_outline_symbol(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "pub fn ",
        "pub async fn ",
        "pub const fn ",
        "fn ",
        "async fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub trait ",
        "trait ",
        "impl ",
        "impl<",
        "pub mod ",
        "mod ",
        "pub type ",
        "type ",
        "export function ",
        "export async function ",
        "export class ",
        "export interface ",
        "export type ",
        "function ",
        "async function ",
        "class ",
        "interface ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

/// h.grep 调用参数 / Parameters for h.grep.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepOptions {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub context_lines: usize,
    #[serde(default)]
    pub max_matches: Option<usize>,
}

/// h.grep 上下文行 / Context line before or after a grep hit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepContextLine {
    pub line: usize,
    pub text: String,
}

/// h.grep 单条命中记录 / Single match returned by h.grep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
    pub rev_short: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<GrepContextLine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<GrepContextLine>,
}

/// h.grep 返回结果 / Output of h.grep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepResult {
    pub matches: Vec<GrepMatch>,
    pub total_matches: usize,
    pub truncated: bool,
}

/// 在工作区内按正则与 glob 过滤搜索文本行 / Search workspace files with regex and optional glob.
pub fn grep_workspace(
    workspace_root: &Path,
    pattern: &str,
    opts: GrepOptions,
) -> Result<GrepResult, ToolsError> {
    if pattern.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "grep pattern must be non-empty".to_owned(),
        ));
    }
    let regex = SimpleRegex::compile(pattern)?;
    let glob_pat = opts.glob.as_deref().map(parse_glob_pattern).transpose()?;
    let max_matches = opts.max_matches.unwrap_or(200).max(1);

    let search_base = match &opts.path {
        Some(p) => resolve_workspace_path(workspace_root, p)?,
        None => resolve_workspace_path(workspace_root, ".")?,
    };
    if !search_base.abs.exists() {
        return Err(ToolsError::NotFound {
            path: search_base.display,
        });
    }

    let root_canon = fs::canonicalize(workspace_root)?;
    let mut files = Vec::new();
    collect_files(&root_canon, &search_base.abs, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut matches = Vec::new();
    let mut truncated = false;

    for (rel_display, abs_path) in files {
        if let Some(ref g) = glob_pat {
            if !glob_matches(g, &rel_display) {
                continue;
            }
        }
        let Ok(meta) = fs::metadata(&abs_path) else {
            continue;
        };
        if meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        let Ok(raw) = fs::read(&abs_path) else {
            continue;
        };
        if raw.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&raw) else {
            continue;
        };
        let (_, rev_short) = compute_blake3(&raw);
        let lines: Vec<&str> = split_lines_preserve_ending(text)
            .into_iter()
            .map(strip_line_ending)
            .collect();

        for (idx, line_text) in lines.iter().enumerate() {
            if regex.is_match(line_text) {
                if matches.len() >= max_matches {
                    truncated = true;
                    break;
                }
                let mut before = Vec::new();
                let mut after = Vec::new();
                if opts.context_lines > 0 {
                    let b_start = idx.saturating_sub(opts.context_lines);
                    for bi in b_start..idx {
                        before.push(GrepContextLine {
                            line: bi + 1,
                            text: lines[bi].to_owned(),
                        });
                    }
                    let a_end = (idx + 1 + opts.context_lines).min(lines.len());
                    for ai in (idx + 1)..a_end {
                        after.push(GrepContextLine {
                            line: ai + 1,
                            text: lines[ai].to_owned(),
                        });
                    }
                }
                matches.push(GrepMatch {
                    path: rel_display.clone(),
                    line: idx + 1,
                    text: (*line_text).to_owned(),
                    rev_short: rev_short.clone(),
                    before,
                    after,
                });
            }
        }
        if truncated {
            break;
        }
    }

    let total_matches = matches.len();
    Ok(GrepResult {
        matches,
        total_matches,
        truncated,
    })
}

fn collect_files(
    root_canon: &Path,
    dir_or_file: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), ToolsError> {
    if dir_or_file.is_file() {
        let rel = dir_or_file
            .strip_prefix(root_canon)
            .unwrap_or(dir_or_file)
            .to_string_lossy()
            .replace('\\', "/");
        out.push((rel, dir_or_file.to_path_buf()));
        return Ok(());
    }
    if !dir_or_file.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir_or_file)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "target" | "node_modules" | ".venv"
        ) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(root_canon, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root_canon)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

/// h.edit 单块行锚点替换请求 / Single line-anchored edit hunk for h.edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditHunk {
    pub start: usize,
    pub end: usize,
    pub old_anchor: String,
    pub new_text: String,
}

/// 准备就绪的 h.edit 写盘计划（含写前/写后字节与 similar 内存 Diff）。
/// Prepared h.edit plan with before/after bytes and in-memory similar unified diff.
#[derive(Clone, Debug)]
pub struct PreparedEdit {
    pub wp: WorkspacePath,
    pub before_bytes: Vec<u8>,
    pub before_rev_short: String,
    pub before_blake3: String,
    pub after_bytes: Vec<u8>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

/// 校验 expected_rev 与行锚点唯一性，计算新内容与内存 unified diff。
/// Validate expected_rev and unique line-range anchors, then compute new bytes and unified diff.
pub fn prepare_edit(
    workspace_root: &Path,
    user_path: &str,
    edits: Vec<EditHunk>,
    expected_rev: &str,
) -> Result<PreparedEdit, ToolsError> {
    if edits.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "edits must contain at least one edit hunk".to_owned(),
        ));
    }
    if expected_rev.trim().is_empty() {
        return Err(ToolsError::InvalidArgument(
            "expected_rev must be non-empty".to_owned(),
        ));
    }

    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let before_bytes = fs::read(&wp.abs)?;
    let (before_blake3, before_rev_short) = compute_blake3(&before_bytes);
    let before_text = String::from_utf8(before_bytes.clone()).map_err(|_| {
        ToolsError::InvalidArgument(format!("file {} is not valid UTF-8", wp.display))
    })?;
    let lines = split_lines_preserve_ending(&before_text);
    let total_lines = lines.len();

    // 乐观并发校验（SPEC 1.8 STALE_REVISION）：若不匹配则返回真实 rev_short 与最新 15 行切片。
    // Optimistic concurrency check (SPEC 1.8 STALE_REVISION): return actual rev_short + 15-line slice.
    if expected_rev != before_rev_short && expected_rev != before_blake3 {
        let focus = edits[0].start.max(1);
        let slice_start = focus.saturating_sub(7).max(1);
        let slice_end = (slice_start + 14).min(total_lines.max(1));
        let numbered = if total_lines == 0 {
            String::new()
        } else {
            format_numbered_slice(&lines, slice_start, slice_end)
        };
        return Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!(
                "stale revision on {}: expected {}, actual {}",
                wp.display, expected_rev, before_rev_short
            ),
            json!({
                "path": wp.display,
                "expected_rev": expected_rev,
                "actual_rev_short": before_rev_short,
                "actual_blake3": before_blake3,
                "slice": {
                    "start_line": slice_start,
                    "end_line": slice_end,
                    "numbered_lines": numbered,
                }
            }),
        ));
    }

    // 校验所有块行号合法且互不重叠 / Validate all hunk bounds and ensure non-overlapping ranges.
    let mut indexed_edits: Vec<(usize, &EditHunk)> = edits.iter().enumerate().collect();
    indexed_edits.sort_by_key(|(_, h)| (h.start, h.end));
    for w in indexed_edits.windows(2) {
        let a = w[0].1;
        let b = w[1].1;
        if b.start <= a.end {
            return Err(ToolsError::InvalidArgument(format!(
                "overlapping edit ranges [{}, {}] and [{}, {}]",
                a.start, a.end, b.start, b.end
            )));
        }
    }

    let mut replacements: Vec<(usize, usize, String)> = Vec::with_capacity(indexed_edits.len());
    for (_, hunk) in &indexed_edits {
        if hunk.start == 0 || hunk.end < hunk.start || hunk.end > total_lines {
            let ctx_start = hunk.start.max(1).saturating_sub(3).max(1);
            let ctx_end = (hunk.end + 3).min(total_lines.max(1));
            let numbered = if total_lines == 0 {
                String::new()
            } else {
                format_numbered_slice(&lines, ctx_start, ctx_end)
            };
            return Err(ToolsError::rejected(
                RejectionCode::AnchorMismatch,
                format!(
                    "edit range [{}, {}] out of bounds for {} (total lines: {})",
                    hunk.start, hunk.end, wp.display, total_lines
                ),
                json!({
                    "path": wp.display,
                    "start": hunk.start,
                    "end": hunk.end,
                    "total_lines": total_lines,
                    "context_slice": numbered,
                }),
            ));
        }

        let range_text = lines[(hunk.start - 1)..hunk.end].concat();
        let match_count = if hunk.old_anchor.is_empty() {
            0
        } else {
            range_text.matches(&hunk.old_anchor).count()
        };

        if match_count != 1 {
            let ctx_start = hunk.start.saturating_sub(3).max(1);
            let ctx_end = (hunk.end + 3).min(total_lines);
            let numbered = format_numbered_slice(&lines, ctx_start, ctx_end);
            return Err(ToolsError::rejected(
                RejectionCode::AnchorMismatch,
                format!(
                    "anchor mismatch on {} lines [{}, {}]: matched {} times (must be exactly 1)",
                    wp.display, hunk.start, hunk.end, match_count
                ),
                json!({
                    "path": wp.display,
                    "start": hunk.start,
                    "end": hunk.end,
                    "match_count": match_count,
                    "context_slice": numbered,
                }),
            ));
        }

        let updated_slice = range_text.replacen(&hunk.old_anchor, &hunk.new_text, 1);
        replacements.push((hunk.start - 1, hunk.end, updated_slice));
    }

    // 顺序重组替换后的全文 / Reassemble updated text from non-overlapping line slices.
    let mut out_text = String::new();
    let mut cursor = 0usize;
    for (s_idx, e_idx, replacement) in replacements {
        for line in &lines[cursor..s_idx] {
            out_text.push_str(line);
        }
        out_text.push_str(&replacement);
        cursor = e_idx;
    }
    for line in &lines[cursor..] {
        out_text.push_str(line);
    }

    let after_bytes = out_text.as_bytes().to_vec();
    let (after_blake3, after_rev_short) = compute_blake3(&after_bytes);
    let unified_diff = build_unified_diff(&wp.display, &before_text, &out_text);

    Ok(PreparedEdit {
        wp,
        before_bytes,
        before_rev_short,
        before_blake3,
        after_bytes,
        after_rev_short,
        after_blake3,
        unified_diff,
    })
}

/// h.write 调用参数 / Parameters for h.write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteOptions {
    #[serde(default)]
    pub expected_rev: Option<String>,
    #[serde(default)]
    pub force: bool,
}

/// 准备就绪的 h.write 写盘计划 / Prepared h.write plan.
#[derive(Clone, Debug)]
pub struct PreparedWrite {
    pub wp: WorkspacePath,
    pub operation: ChangeOperation,
    pub before_bytes: Option<Vec<u8>>,
    pub before_rev_short: Option<String>,
    pub before_blake3: Option<String>,
    pub after_bytes: Vec<u8>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

/// 校验 h.write 乐观并发前提，计算内存 unified diff。
/// Validate h.write CAS preconditions and generate in-memory unified diff.
pub fn prepare_write(
    workspace_root: &Path,
    user_path: &str,
    content: &str,
    opts: WriteOptions,
) -> Result<PreparedWrite, ToolsError> {
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    let (operation, before_bytes, before_blake3, before_rev_short, before_text) = if wp.abs.exists()
    {
        let raw = fs::read(&wp.abs)?;
        let (full, short) = compute_blake3(&raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let lines = split_lines_preserve_ending(&text);
        let total_lines = lines.len();

        match opts.expected_rev.as_deref() {
            Some(exp) => {
                if exp != short && exp != full && !opts.force {
                    let slice_end = 15.min(total_lines.max(1));
                    let numbered = if total_lines == 0 {
                        String::new()
                    } else {
                        format_numbered_slice(&lines, 1, slice_end)
                    };
                    return Err(ToolsError::rejected(
                        RejectionCode::StaleRevision,
                        format!(
                            "stale revision on {}: expected {}, actual {}",
                            wp.display, exp, short
                        ),
                        json!({
                            "path": wp.display,
                            "expected_rev": exp,
                            "actual_rev_short": short,
                            "actual_blake3": full,
                            "slice": {
                                "start_line": 1,
                                "end_line": slice_end,
                                "numbered_lines": numbered,
                            }
                        }),
                    ));
                }
            }
            None if !opts.force => {
                // 目标文件已存在（可能由外部创建或修改）且未提供 expected_rev/force：拒绝盲覆盖。
                // Target exists without expected_rev or force: reject blind overwrite as STALE_REVISION.
                let slice_end = 15.min(total_lines.max(1));
                let numbered = if total_lines == 0 {
                    String::new()
                } else {
                    format_numbered_slice(&lines, 1, slice_end)
                };
                return Err(ToolsError::rejected(
                    RejectionCode::StaleRevision,
                    format!(
                        "refusing to overwrite existing file {} without matching expected_rev or force=true (actual rev: {})",
                        wp.display, short
                    ),
                    json!({
                        "path": wp.display,
                        "expected_rev": serde_json::Value::Null,
                        "actual_rev_short": short,
                        "actual_blake3": full,
                        "slice": {
                            "start_line": 1,
                            "end_line": slice_end,
                            "numbered_lines": numbered,
                        }
                    }),
                ));
            }
            None => {}
        }

        (
            ChangeOperation::Replace,
            Some(raw),
            Some(full),
            Some(short),
            text,
        )
    } else {
        if let Some(exp) = opts.expected_rev.as_deref() {
            if !opts.force {
                return Err(ToolsError::rejected(
                    RejectionCode::StaleRevision,
                    format!(
                        "stale revision on {}: expected {}, but file does not exist",
                        wp.display, exp
                    ),
                    json!({
                        "path": wp.display,
                        "expected_rev": exp,
                        "actual_rev_short": serde_json::Value::Null,
                        "actual_blake3": serde_json::Value::Null,
                    }),
                ));
            }
        }
        (ChangeOperation::Create, None, None, None, String::new())
    };

    let after_bytes = content.as_bytes().to_vec();
    let (after_blake3, after_rev_short) = compute_blake3(&after_bytes);
    let unified_diff = build_unified_diff(&wp.display, &before_text, content);

    Ok(PreparedWrite {
        wp,
        operation,
        before_bytes,
        before_rev_short,
        before_blake3,
        after_bytes,
        after_rev_short,
        after_blake3,
        unified_diff,
    })
}

/// 使用 similar crate 在内存中生成统一 Diff / Generate in-memory unified diff with similar crate.
pub fn build_unified_diff(path_display: &str, before: &str, after: &str) -> String {
    TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path_display}"), &format!("b/{path_display}"))
        .to_string()
}

/// 原子写入磁盘文件（同目录临时文件 + flush/sync + rename）。
/// Atomically write bytes to disk via sibling temp file + flush/sync + rename.
pub fn atomic_write_bytes(abs_path: &Path, bytes: &[u8]) -> Result<(), ToolsError> {
    let parent = abs_path.parent().ok_or_else(|| {
        ToolsError::InvalidArgument(format!("path {} has no parent directory", abs_path.display()))
    })?;
    fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".harness-tmp-{file_name}-{pid}-{seq}"));

    let write_res = (|| -> Result<(), ToolsError> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, abs_path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// 原子删除磁盘文件（不存在则忽略）/ Remove a file on disk if it exists.
pub fn atomic_remove_file(abs_path: &Path) -> Result<(), ToolsError> {
    match fs::remove_file(abs_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ToolsError::Io(err)),
    }
}

fn split_lines_preserve_ending(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn format_numbered_slice(lines: &[&str], start_1: usize, end_1: usize) -> String {
    if lines.is_empty() || start_1 > end_1 || start_1 > lines.len() {
        return String::new();
    }
    let s = start_1.max(1);
    let e = end_1.min(lines.len());
    (s..=e)
        .map(|ln| format!("{}: {}", ln, strip_line_ending(lines[ln - 1])))
        .collect::<Vec<_>>()
        .join("\n")
}

// --- 轻量自包含正则与 Glob 引擎（避免引入额外重依赖）/ Lightweight self-contained regex & glob engine ---

#[derive(Clone, Debug)]
enum Atom {
    Literal(char),
    Any,
    Digit,
    NonDigit,
    Word,
    NonWord,
    Space,
    NonSpace,
    Class { negated: bool, ranges: Vec<(char, char)> },
    Group(SimpleRegex),
}

#[derive(Clone, Debug)]
enum Quant {
    One,
    ZeroOrOne,
    ZeroOrMore,
    OneOrMore,
}

#[derive(Clone, Debug)]
struct Piece {
    atom: Atom,
    quant: Quant,
}

#[derive(Clone, Debug)]
struct Branch {
    anchor_start: bool,
    anchor_end: bool,
    pieces: Vec<Piece>,
}

#[derive(Clone, Debug)]
struct SimpleRegex {
    branches: Vec<Branch>,
}

impl SimpleRegex {
    fn compile(pattern: &str) -> Result<Self, ToolsError> {
        let chars: Vec<char> = pattern.chars().collect();
        let (re, pos) = Self::parse_expr(&chars, 0, false)?;
        if pos != chars.len() {
            return Err(ToolsError::InvalidArgument(format!(
                "unexpected ')' in regex pattern at position {pos}"
            )));
        }
        Ok(re)
    }

    fn parse_expr(chars: &[char], mut pos: usize, in_group: bool) -> Result<(Self, usize), ToolsError> {
        let mut branches = Vec::new();
        loop {
            let (branch, next_pos) = Self::parse_branch(chars, pos, in_group)?;
            branches.push(branch);
            pos = next_pos;
            if pos < chars.len() && chars[pos] == '|' {
                pos += 1;
                continue;
            }
            break;
        }
        Ok((Self { branches }, pos))
    }

    fn parse_branch(
        chars: &[char],
        mut pos: usize,
        in_group: bool,
    ) -> Result<(Branch, usize), ToolsError> {
        let mut anchor_start = false;
        let mut anchor_end = false;
        let mut pieces = Vec::new();

        if pos < chars.len() && chars[pos] == '^' {
            anchor_start = true;
            pos += 1;
        }

        while pos < chars.len() {
            let c = chars[pos];
            if c == '|' || (in_group && c == ')') {
                break;
            }
            if c == '$' && (pos + 1 == chars.len() || chars[pos + 1] == '|' || (in_group && chars[pos + 1] == ')')) {
                anchor_end = true;
                pos += 1;
                break;
            }

            let (atom, next_pos) = match c {
                '.' => (Atom::Any, pos + 1),
                '[' => Self::parse_class(chars, pos + 1)?,
                '(' => {
                    let (sub, p) = Self::parse_expr(chars, pos + 1, true)?;
                    if p >= chars.len() || chars[p] != ')' {
                        return Err(ToolsError::InvalidArgument(
                            "unclosed '(' in regex pattern".to_owned(),
                        ));
                    }
                    (Atom::Group(sub), p + 1)
                }
                '\\' => {
                    if pos + 1 >= chars.len() {
                        return Err(ToolsError::InvalidArgument(
                            "trailing '\\' in regex pattern".to_owned(),
                        ));
                    }
                    let esc = chars[pos + 1];
                    let atom = match esc {
                        'd' => Atom::Digit,
                        'D' => Atom::NonDigit,
                        'w' => Atom::Word,
                        'W' => Atom::NonWord,
                        's' => Atom::Space,
                        'S' => Atom::NonSpace,
                        'n' => Atom::Literal('\n'),
                        't' => Atom::Literal('\t'),
                        'r' => Atom::Literal('\r'),
                        other => Atom::Literal(other),
                    };
                    (atom, pos + 2)
                }
                '*' | '+' | '?' => {
                    return Err(ToolsError::InvalidArgument(format!(
                        "unexpected quantifier '{c}' in regex pattern"
                    )));
                }
                other => (Atom::Literal(other), pos + 1),
            };
            pos = next_pos;

            let quant = if pos < chars.len() {
                match chars[pos] {
                    '?' => {
                        pos += 1;
                        Quant::ZeroOrOne
                    }
                    '*' => {
                        pos += 1;
                        Quant::ZeroOrMore
                    }
                    '+' => {
                        pos += 1;
                        Quant::OneOrMore
                    }
                    _ => Quant::One,
                }
            } else {
                Quant::One
            };
            pieces.push(Piece { atom, quant });
        }

        Ok((
            Branch {
                anchor_start,
                anchor_end,
                pieces,
            },
            pos,
        ))
    }

    fn parse_class(chars: &[char], mut pos: usize) -> Result<(Atom, usize), ToolsError> {
        let mut negated = false;
        if pos < chars.len() && chars[pos] == '^' {
            negated = true;
            pos += 1;
        }
        let mut ranges = Vec::new();
        let mut first = true;
        while pos < chars.len() {
            if chars[pos] == ']' && !first {
                return Ok((Atom::Class { negated, ranges }, pos + 1));
            }
            first = false;
            let start_c = if chars[pos] == '\\' && pos + 1 < chars.len() {
                pos += 2;
                chars[pos - 1]
            } else {
                pos += 1;
                chars[pos - 1]
            };
            if pos + 1 < chars.len() && chars[pos] == '-' && chars[pos + 1] != ']' {
                pos += 1;
                let end_c = if chars[pos] == '\\' && pos + 1 < chars.len() {
                    pos += 2;
                    chars[pos - 1]
                } else {
                    pos += 1;
                    chars[pos - 1]
                };
                ranges.push((start_c, end_c));
            } else {
                ranges.push((start_c, start_c));
            }
        }
        Err(ToolsError::InvalidArgument(
            "unclosed '[' in regex pattern".to_owned(),
        ))
    }

    fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        self.branches.iter().any(|b| b.is_match(&chars))
    }

    fn match_at(&self, chars: &[char], pos: usize) -> Vec<usize> {
        let mut results = Vec::new();
        for b in &self.branches {
            b.match_at(chars, pos, &mut results);
        }
        results
    }
}

impl Branch {
    fn is_match(&self, chars: &[char]) -> bool {
        let starts: Box<dyn Iterator<Item = usize>> = if self.anchor_start {
            Box::new(std::iter::once(0))
        } else {
            Box::new(0..=chars.len())
        };
        for start in starts {
            let mut ends = Vec::new();
            self.match_pieces(chars, start, 0, &mut ends);
            if ends.iter().any(|&end| !self.anchor_end || end == chars.len()) {
                return true;
            }
        }
        false
    }

    fn match_at(&self, chars: &[char], pos: usize, out: &mut Vec<usize>) {
        if self.anchor_start && pos != 0 {
            return;
        }
        let mut ends = Vec::new();
        self.match_pieces(chars, pos, 0, &mut ends);
        for end in ends {
            if !self.anchor_end || end == chars.len() {
                out.push(end);
            }
        }
    }

    fn match_pieces(&self, chars: &[char], pos: usize, piece_idx: usize, out: &mut Vec<usize>) {
        if piece_idx == self.pieces.len() {
            out.push(pos);
            return;
        }
        let piece = &self.pieces[piece_idx];
        match piece.quant {
            Quant::One => {
                for next in piece.atom.match_once(chars, pos) {
                    self.match_pieces(chars, next, piece_idx + 1, out);
                }
            }
            Quant::ZeroOrOne => {
                for next in piece.atom.match_once(chars, pos) {
                    self.match_pieces(chars, next, piece_idx + 1, out);
                }
                self.match_pieces(chars, pos, piece_idx + 1, out);
            }
            Quant::ZeroOrMore => {
                self.match_rep(chars, pos, piece_idx, out, 0);
            }
            Quant::OneOrMore => {
                for next in piece.atom.match_once(chars, pos) {
                    self.match_rep(chars, next, piece_idx, out, 0);
                }
            }
        }
    }

    fn match_rep(
        &self,
        chars: &[char],
        pos: usize,
        piece_idx: usize,
        out: &mut Vec<usize>,
        depth: usize,
    ) {
        if depth > chars.len() + 1 {
            return;
        }
        let piece = &self.pieces[piece_idx];
        for next in piece.atom.match_once(chars, pos) {
            if next > pos {
                self.match_rep(chars, next, piece_idx, out, depth + 1);
            }
        }
        self.match_pieces(chars, pos, piece_idx + 1, out);
    }
}

impl Atom {
    fn match_once(&self, chars: &[char], pos: usize) -> Vec<usize> {
        if let Self::Group(sub) = self {
            return sub.match_at(chars, pos);
        }
        if pos >= chars.len() {
            return Vec::new();
        }
        let c = chars[pos];
        let matched = match self {
            Self::Literal(target) => c == *target,
            Self::Any => c != '\n',
            Self::Digit => c.is_ascii_digit(),
            Self::NonDigit => !c.is_ascii_digit(),
            Self::Word => c.is_ascii_alphanumeric() || c == '_',
            Self::NonWord => !(c.is_ascii_alphanumeric() || c == '_'),
            Self::Space => c.is_whitespace(),
            Self::NonSpace => !c.is_whitespace(),
            Self::Class { negated, ranges } => {
                let in_range = ranges.iter().any(|&(a, b)| c >= a && c <= b);
                if *negated { !in_range } else { in_range }
            }
            Self::Group(_) => unreachable!(),
        };
        if matched {
            vec![pos + 1]
        } else {
            Vec::new()
        }
    }
}

fn parse_glob_pattern(glob: &str) -> Result<Vec<String>, ToolsError> {
    if glob.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "glob pattern must be non-empty".to_owned(),
        ));
    }
    let normalized = glob.replace('\\', "/");
    if let (Some(open), Some(close)) = (normalized.find('{'), normalized.find('}')) {
        if open < close {
            let prefix = &normalized[..open];
            let suffix = &normalized[close + 1..];
            let alts = normalized[open + 1..close]
                .split(',')
                .map(|alt| format!("{prefix}{alt}{suffix}"))
                .collect();
            return Ok(alts);
        }
    }
    Ok(vec![normalized])
}

fn glob_matches(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| {
        if !p.contains('/') {
            let file_name = path.rsplit('/').next().unwrap_or(path);
            wildcard_match(p.as_bytes(), file_name.as_bytes())
                || wildcard_match(p.as_bytes(), path.as_bytes())
        } else {
            wildcard_match(p.as_bytes(), path.as_bytes())
        }
    })
}

fn wildcard_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi + 1 < pat.len() && pat[pi] == b'*' && pat[pi + 1] == b'*' {
            while pi < pat.len() && pat[pi] == b'*' {
                pi += 1;
            }
            if pi < pat.len() && pat[pi] == b'/' {
                if wildcard_match(&pat[pi + 1..], &text[ti..]) {
                    return true;
                }
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi + 1);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && (pat[pi] == b'*' || pat[pi] == b'/') {
        if pat[pi] == b'*' {
            pi += 1;
        } else {
            break;
        }
    }
    pi == pat.len()
}
