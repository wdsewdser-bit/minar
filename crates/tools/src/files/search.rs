//! h.grep and h.glob: walk the workspace, then match names or lines.

use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::glob::{glob_matches, parse_glob_pattern};
use super::*;

const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;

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
    /// Cut longer lines around the hit. Scripts leave this unset, they may parse the whole line.
    #[serde(default)]
    pub max_line_chars: Option<usize>,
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
    pub returned_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedGrepFile>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedGrepFile {
    pub path: String,
    pub reason: String,
}

/// h.glob 选项 / Options for h.glob.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobOptions {
    pub path: Option<String>,
    pub max_files: Option<usize>,
}

/// h.glob 返回结果 / Output of h.glob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobResult {
    pub files: Vec<String>,
    pub returned_count: usize,
    pub truncated: bool,
}

/// 在工作区内按 glob 模式列举文件 / List workspace files matching a glob pattern.
pub fn glob_workspace(workspace_root: &Path, pattern: &str, opts: GlobOptions) -> Result<GlobResult, ToolsError> {
    glob_workspace_with_cancel(workspace_root, pattern, opts, None)
}

/// 可取消的工作区 glob 搜索 / Cancellable variant of glob_workspace.
pub fn glob_workspace_with_cancel(
    workspace_root: &Path,
    pattern: &str,
    opts: GlobOptions,
    cancel: Option<&CancelToken>,
) -> Result<GlobResult, ToolsError> {
    check_cancelled(cancel, "glob cancelled before execution")?;
    let glob_pat = parse_glob_pattern(workspace_root, pattern)?;
    let max_files = opts.max_files.unwrap_or(500).max(1);
    let search_base = match &opts.path {
        Some(p) => resolve_workspace_path(workspace_root, p)?,
        None => resolve_workspace_path(workspace_root, ".")?,
    };
    if !search_base.abs.exists() {
        return Err(ToolsError::NotFound { path: search_base.display });
    }
    let root_canon = strip_verbatim_prefix(&fs::canonicalize(workspace_root)?);
    let mut files = Vec::new();
    collect_files_with_cancel(&root_canon, &search_base.abs, Some(&glob_pat), &mut files, cancel)?;
    check_cancelled(cancel, "glob cancelled after directory walk")?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut matched = Vec::new();
    let mut truncated = false;
    for (idx, (rel_display, _)) in files.into_iter().enumerate() {
        if idx & 0x3f == 0 {
            check_cancelled(cancel, "glob cancelled during pattern match")?;
        }
        if matched.len() >= max_files {
            truncated = true;
            break;
        }
        matched.push(rel_display);
    }
    Ok(GlobResult { returned_count: matched.len(), files: matched, truncated })
}

/// Keep `max` characters of a longer line, a quarter of them before byte `at`, and count what was cut.
fn clip_grep_line(text: &str, at: usize, max: Option<usize>) -> String {
    let Some(max) = max.filter(|&n| text.len() > n && text.chars().nth(n).is_some()) else {
        return text.to_owned();
    };
    let start = text[..at].char_indices().rev().take(max / 4).last().map_or(at, |(i, _)| i);
    let end = text[start..].char_indices().nth(max).map_or(text.len(), |(i, _)| start + i);
    let note = |cut: &str| {
        if cut.is_empty() {
            String::new()
        } else {
            format!("[{} chars cut]", cut.chars().count())
        }
    };
    format!("{}{}{}", note(&text[..start]), &text[start..end], note(&text[end..]))
}

/// 在工作区内按正则与 glob 过滤搜索文本行 / Search workspace files with regex and optional glob.
pub fn grep_workspace(workspace_root: &Path, pattern: &str, opts: GrepOptions) -> Result<GrepResult, ToolsError> {
    grep_workspace_with_cancel(workspace_root, pattern, opts, None)
}

/// 可取消的工作区正则搜索 / Cancellable variant of grep_workspace.
pub fn grep_workspace_with_cancel(
    workspace_root: &Path,
    pattern: &str,
    opts: GrepOptions,
    cancel: Option<&CancelToken>,
) -> Result<GrepResult, ToolsError> {
    check_cancelled(cancel, "grep cancelled before execution")?;
    if pattern.is_empty() {
        return Err(ToolsError::InvalidArgument("grep pattern must be non-empty".to_owned()));
    }
    let regex = Regex::new(pattern)
        .map_err(|e| ToolsError::InvalidArgument(format!("invalid regex pattern '{pattern}': {e}")))?;
    let glob_pat = opts.glob.as_deref().map(|g| parse_glob_pattern(workspace_root, g)).transpose()?;
    let max_matches = opts.max_matches.unwrap_or(200).max(1);

    let search_base = match &opts.path {
        Some(p) => resolve_workspace_path(workspace_root, p)?,
        None => resolve_workspace_path(workspace_root, ".")?,
    };
    if !search_base.abs.exists() {
        return Err(ToolsError::NotFound { path: search_base.display });
    }

    let root_canon = strip_verbatim_prefix(&fs::canonicalize(workspace_root)?);
    let mut files = Vec::new();
    collect_files_with_cancel(&root_canon, &search_base.abs, glob_pat.as_deref(), &mut files, cancel)?;
    check_cancelled(cancel, "grep cancelled after directory walk")?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let explicit_file = search_base.abs.is_file();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut skipped = Vec::new();

    for (rel_display, abs_path) in files {
        file_step("grep_file");
        check_cancelled(cancel, "grep cancelled during file scan")?;
        if glob_pat.as_ref().is_some_and(|g| !glob_matches(g, &rel_display)) {
            continue;
        }
        let scan = (|| -> Result<Result<(Vec<GrepMatch>, bool), &'static str>, ToolsError> {
            let Ok(meta) = fs::symlink_metadata(&abs_path) else {
                return Ok(Err("metadata unavailable"));
            };
            if is_reparse_or_symlink(&meta) {
                return Ok(Err("symbolic link or reparse point"));
            }
            if !explicit_file && meta.len() > MAX_GREP_FILE_BYTES {
                return Ok(Err("file exceeds recursive grep size limit"));
            }
            let Ok(file) = fs::File::open(&abs_path) else {
                return Ok(Err("file unreadable"));
            };
            let mut reader = BufReader::with_capacity(64 * 1024, file);
            let mut raw = Vec::new();
            let mut decoded = None;
            let mut before = std::collections::VecDeque::new();
            let mut found: Vec<GrepMatch> = Vec::new();
            // Indices of matches that still need trailing context.
            let mut pending = std::collections::VecDeque::<usize>::new();
            let mut line = 0;
            let mut more = false;
            loop {
                check_cancelled(cancel, "grep cancelled during line scan")?;
                let input: &mut dyn BufRead = match &mut decoded {
                    Some(text) => text,
                    None => &mut reader,
                };
                let mut bounded = input.take(MAX_GREP_FILE_BYTES + 1);
                match bounded.read_until(b'\n', &mut raw) {
                    Ok(0) => break,
                    Ok(_) if raw.len() as u64 > MAX_GREP_FILE_BYTES => return Ok(Err("line exceeds grep size limit")),
                    Err(_) => return Ok(Err("file unreadable")),
                    _ => {}
                }
                line += 1;
                let Ok(text) = std::str::from_utf8(&raw) else {
                    if raw.contains(&0)
                        && !(line == 1 && (raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff])))
                    {
                        return Ok(Err("binary file"));
                    }
                    let Ok(text) = decode_plain_again(&mut reader) else {
                        return Ok(Err("unknown text encoding"));
                    };
                    decoded = Some(text);
                    raw.clear();
                    before.clear();
                    found.clear();
                    pending.clear();
                    line = 0;
                    more = false;
                    continue;
                };
                if raw.contains(&0) {
                    return Ok(Err("binary file"));
                }
                let text = strip_line_ending(without_bom(line, text));
                while pending.front().is_some_and(|&i| line - found[i].line > opts.context_lines) {
                    pending.pop_front();
                }
                for &i in &pending {
                    found[i].after.push(GrepContextLine { line, text: clip_grep_line(text, 0, opts.max_line_chars) });
                }
                if !more && regex.is_match(text) {
                    if matches.len() + found.len() >= max_matches {
                        more = true;
                    } else {
                        if opts.context_lines > 0 {
                            pending.push_back(found.len());
                        }
                        let at =
                            if opts.max_line_chars.is_some() { regex.find(text).map_or(0, |m| m.start()) } else { 0 };
                        found.push(GrepMatch {
                            path: rel_display.clone(),
                            line,
                            text: clip_grep_line(text, at, opts.max_line_chars),
                            rev_short: String::new(),
                            before: before.iter().cloned().collect(),
                            after: Vec::new(),
                        });
                    }
                }
                if !more && opts.context_lines > 0 {
                    if before.len() == opts.context_lines {
                        before.pop_front();
                    }
                    before.push_back(GrepContextLine { line, text: clip_grep_line(text, 0, opts.max_line_chars) });
                }
                raw.clear();
                if more && pending.is_empty() {
                    break;
                }
            }
            if !found.is_empty() {
                // Only compute BLAKE3 on files that actually produced at least one match.
                file_step("grep_blake3_hash");
                use std::io::Seek;
                let mut file = reader.into_inner();
                if file.rewind().is_err() {
                    return Ok(Err("file unreadable"));
                }
                let mut hasher = blake3::Hasher::new();
                if io::copy(&mut file, &mut hasher).is_err() {
                    return Ok(Err("file unreadable"));
                }
                let hash = hasher.finalize().to_hex();
                let rev_short = hash[..8].to_owned();
                for hit in &mut found {
                    hit.rev_short = rev_short.clone();
                }
            }
            Ok(Ok((found, more)))
        })()?;
        match scan {
            Ok((found, more)) => {
                matches.extend(found);
                if more {
                    truncated = true;
                    break;
                }
            }
            Err(reason) => skipped.push(SkippedGrepFile { path: rel_display, reason: reason.to_owned() }),
        }
    }
    Ok(GrepResult { returned_count: matches.len(), matches, skipped, truncated })
}

fn collect_files_with_cancel(
    root_canon: &Path,
    dir_or_file: &Path,
    glob_pat: Option<&[String]>,
    out: &mut Vec<(String, PathBuf)>,
    cancel: Option<&CancelToken>,
) -> Result<(), ToolsError> {
    check_cancelled(cancel, "workspace walk cancelled")?;
    let Ok(meta) = fs::symlink_metadata(dir_or_file) else {
        return Ok(());
    };
    if is_reparse_or_symlink(&meta) {
        return Ok(());
    }
    let Ok(canon) = fs::canonicalize(dir_or_file) else {
        return Ok(());
    };
    let clean_canon = strip_verbatim_prefix(&canon);
    let Ok(rel_parts) = strip_prefix_case_aware(&clean_canon, root_canon) else {
        return Ok(());
    };
    let rel_display = rel_parts.join("/");

    if meta.is_file() {
        if glob_pat.is_none_or(|pat| glob_matches(pat, &rel_display)) {
            out.push((rel_display, clean_canon));
        }
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }

    // 使用 ignore crate 遍历目录与 .gitignore 过滤，绝不跟随软链/Windows reparse point，并做 canonicalize 域校验。
    // Walk directories via ignore crate (.gitignore honored, follow_links=false + reparse check + canonicalize check).
    let cancel_filter = cancel.cloned();
    let mut builder = WalkBuilder::new(&clean_canon);
    builder
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .filter_entry(move |entry| {
            if cancel_filter.as_ref().is_some_and(CancelToken::is_cancelled) {
                return false;
            }
            if entry.depth() == 0 {
                return true;
            }
            if entry.path_is_symlink() {
                return false;
            }
            match entry.file_type() {
                Some(ft) if ft.is_dir() => {
                    if entry.file_name().to_str().is_some_and(is_skipped_dir) {
                        return false;
                    }
                    let Ok(entry_meta) = fs::symlink_metadata(entry.path()) else {
                        return false;
                    };
                    if is_reparse_or_symlink(&entry_meta) {
                        return false;
                    }
                    #[cfg(windows)]
                    if is_directory_link(entry.path(), &entry_meta) {
                        return false;
                    }
                    true
                }
                Some(ft) if ft.is_file() => true,
                _ => {
                    let Ok(entry_meta) = fs::symlink_metadata(entry.path()) else {
                        return false;
                    };
                    !is_reparse_or_symlink(&entry_meta)
                }
            }
        });

    for entry_res in builder.build() {
        file_step("walk_entry");
        check_cancelled(cancel, "workspace walk cancelled")?;
        let Ok(entry) = entry_res else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        // Apply glob filter BEFORE symlink_metadata / fs::canonicalize to avoid syscalls on non-matching files.
        if let Some(pat) = glob_pat {
            let path_clean = strip_verbatim_prefix(path);
            let Ok(rel_parts) = strip_prefix_case_aware(&path_clean, root_canon) else {
                continue;
            };
            let rel_candidate = rel_parts.join("/");
            if !glob_matches(pat, &rel_candidate) {
                continue;
            }
        }
        file_step("walk_stat_and_canon");
        let Ok(entry_meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if is_reparse_or_symlink(&entry_meta) || !entry_meta.is_file() {
            continue;
        }
        let Ok(file_canon) = fs::canonicalize(path) else {
            continue;
        };
        let file_clean = strip_verbatim_prefix(&file_canon);
        let Ok(parts) = strip_prefix_case_aware(&file_clean, root_canon) else {
            continue;
        };
        let rel_display = parts.join("/");
        if let Some(pat) = glob_pat {
            if !glob_matches(pat, &rel_display) {
                continue;
            }
        }
        out.push((rel_display, file_clean));
    }
    Ok(())
}

fn decode_plain_again(reader: &mut BufReader<fs::File>) -> Result<io::Cursor<Vec<u8>>, ToolsError> {
    use std::io::Seek;
    let file = reader.get_mut();
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let (text, _) = crate::text_codec::decode(&bytes)?;
    Ok(io::Cursor::new(text.into_bytes()))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::super::{compute_blake3, on_file_step};
    use super::*;

    #[test]
    fn glob_aborts_early_when_cancelled_mid_walk() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..30 {
            let p = tmp.path().join(format!("dir_{i:02}/f_{i:02}.rs"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"fn sample() {}\n").unwrap();
        }

        let token = CancelToken::new();
        let tok_clone = token.clone();
        let visited = Arc::new(AtomicUsize::new(0));
        let visited_clone = Arc::clone(&visited);
        let _hook = on_file_step(move |step| {
            if step == "walk_entry" && visited_clone.fetch_add(1, AtomicOrdering::SeqCst) == 3 {
                tok_clone.cancel();
            }
        });

        let err = glob_workspace_with_cancel(tmp.path(), "**/*.rs", GlobOptions::default(), Some(&token))
            .expect_err("mid-walk cancellation must abort glob");
        assert!(matches!(err, ToolsError::Cancelled(_)), "unexpected err: {err:?}");
        assert!(
            visited.load(AtomicOrdering::SeqCst) < 15,
            "walk should stop early after cancellation, visited={}",
            visited.load(AtomicOrdering::SeqCst)
        );
    }

    #[test]
    fn grep_aborts_early_when_cancelled_mid_walk_and_mid_scan() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..30 {
            let p = tmp.path().join(format!("pkg/f_{i:02}.rs"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"needle line\n").unwrap();
        }

        // Case A: cancelled mid-directory-walk
        {
            let token = CancelToken::new();
            let tok_clone = token.clone();
            let walk_hits = Arc::new(AtomicUsize::new(0));
            let walk_clone = Arc::clone(&walk_hits);
            let _hook = on_file_step(move |step| {
                if step == "walk_entry" && walk_clone.fetch_add(1, AtomicOrdering::SeqCst) == 3 {
                    tok_clone.cancel();
                }
            });

            let err = grep_workspace_with_cancel(tmp.path(), "needle", GrepOptions::default(), Some(&token))
                .expect_err("mid-walk cancellation must abort grep");
            assert!(matches!(err, ToolsError::Cancelled(_)), "unexpected err: {err:?}");
            assert!(walk_hits.load(AtomicOrdering::SeqCst) < 15);
        }

        // Case B: walk finishes, then cancelled mid-file-scan
        {
            let token = CancelToken::new();
            let tok_clone = token.clone();
            let scanned = Arc::new(AtomicUsize::new(0));
            let scanned_clone = Arc::clone(&scanned);
            let _hook = on_file_step(move |step| {
                if step == "grep_file" && scanned_clone.fetch_add(1, AtomicOrdering::SeqCst) == 2 {
                    tok_clone.cancel();
                }
            });

            let err = grep_workspace_with_cancel(tmp.path(), "needle", GrepOptions::default(), Some(&token))
                .expect_err("mid-scan cancellation must abort grep");
            assert!(matches!(err, ToolsError::Cancelled(_)), "unexpected err: {err:?}");
            assert_eq!(scanned.load(AtomicOrdering::SeqCst), 3);
        }
    }

    #[test]
    fn glob_filters_before_symlink_metadata_and_canonicalize() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..20 {
            fs::write(tmp.path().join(format!("note_{i:02}.txt")), b"noise\n").unwrap();
        }
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        fs::write(tmp.path().join("src/a.rs"), b"pub fn a() {}\n").unwrap();
        fs::write(tmp.path().join("src/b.rs"), b"pub fn b() {}\n").unwrap();

        let stat_hits = Arc::new(AtomicUsize::new(0));
        let stat_clone = Arc::clone(&stat_hits);
        let _hook = on_file_step(move |step| {
            if step == "walk_stat_and_canon" {
                stat_clone.fetch_add(1, AtomicOrdering::SeqCst);
            }
        });

        let res = glob_workspace(tmp.path(), "**/*.rs", GlobOptions::default()).unwrap();
        assert_eq!(res.files, vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]);
        assert_eq!(
            stat_hits.load(AtomicOrdering::SeqCst),
            2,
            "glob must filter out non-matching .txt files before symlink_metadata/canonicalize"
        );

        stat_hits.store(0, AtomicOrdering::SeqCst);
        let grep_res =
            grep_workspace(tmp.path(), "pub fn", GrepOptions { glob: Some("**/*.rs".into()), ..Default::default() })
                .unwrap();
        assert_eq!(grep_res.returned_count, 2);
        assert_eq!(
            stat_hits.load(AtomicOrdering::SeqCst),
            2,
            "grep with glob must also filter non-matching files before stat/canonicalize"
        );
    }

    #[test]
    fn grep_skips_blake3_hashing_on_zero_match_files() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..10 {
            let content = if i == 4 {
                "line one\nUNIQUE_MATCH_NEEDLE\nline three\n"
            } else {
                "just ordinary text without the token\n"
            };
            fs::write(tmp.path().join(format!("f_{i:02}.rs")), content.as_bytes()).unwrap();
        }

        let hash_hits = Arc::new(AtomicUsize::new(0));
        let hash_clone = Arc::clone(&hash_hits);
        let _hook = on_file_step(move |step| {
            if step == "grep_blake3_hash" {
                hash_clone.fetch_add(1, AtomicOrdering::SeqCst);
            }
        });

        let res = grep_workspace(tmp.path(), "UNIQUE_MATCH_NEEDLE", GrepOptions::default()).unwrap();
        assert_eq!(res.returned_count, 1);
        assert_eq!(res.matches[0].path, "f_04.rs");
        assert_eq!(res.matches[0].rev_short, compute_blake3(b"line one\nUNIQUE_MATCH_NEEDLE\nline three\n").1);
        assert_eq!(
            hash_hits.load(AtomicOrdering::SeqCst),
            1,
            "only the 1 matching file should be BLAKE3-hashed; 0-match files must be skipped"
        );
    }
}
