//! h.grep and h.glob: walk the workspace, then match names or lines.

use std::collections::VecDeque;
use std::io::{self, BufRead, Read};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::mpsc::sync_channel;
use std::sync::Mutex;

use ignore::{DirEntry, WalkBuilder, WalkState};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::edit::strip_line_ending;
use super::glob::{glob_matches, parse_glob_pattern};
use super::paths::{resolve_workspace_path, WorkspacePath};
use super::read::{decode_again, without_bom, HashReader};
use super::{check_cancelled, file_step, is_skipped_dir};
use crate::output_limit::first_chars;
use crate::{CancelToken, ToolsError};

const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Threads of one search. Most of the time goes into opening files, so they help on a busy machine too.
const THREADS: usize = 4;
/// Fewer files than this are searched without threads.
const FEW_FILES: usize = 32;
/// Results that a thread may have ready before their turn.
const AHEAD: usize = 8;

/// Parameters for h.grep.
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

/// Context line before or after a grep hit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepContextLine {
    pub line: usize,
    pub text: String,
}

/// Single match returned by h.grep.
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

/// Output of h.grep.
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

/// Options for h.glob.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobOptions {
    pub path: Option<String>,
    pub max_files: Option<usize>,
}

/// Output of h.glob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobResult {
    pub files: Vec<String>,
    pub returned_count: usize,
    pub truncated: bool,
}

/// List workspace files matching a glob pattern.
pub fn glob_workspace(workspace_root: &Path, pattern: &str, opts: GlobOptions) -> Result<GlobResult, ToolsError> {
    glob_workspace_with_cancel(workspace_root, pattern, opts, None)
}

/// Cancellable variant of glob_workspace.
pub fn glob_workspace_with_cancel(
    workspace_root: &Path,
    pattern: &str,
    opts: GlobOptions,
    cancel: Option<&CancelToken>,
) -> Result<GlobResult, ToolsError> {
    check_cancelled(cancel, "glob cancelled before execution")?;
    let patterns = parse_glob_pattern(workspace_root, pattern)?;
    let max_files = opts.max_files.unwrap_or(500).max(1);
    let base = search_base(workspace_root, opts.path.as_deref())?;
    let found = find_files(&base, Some(&patterns), cancel)?;
    let truncated = found.len() > max_files;
    let files: Vec<String> = found.into_iter().take(max_files).map(|(name, _)| name).collect();
    Ok(GlobResult { returned_count: files.len(), files, truncated })
}

fn search_base(workspace_root: &Path, path: Option<&str>) -> Result<WorkspacePath, ToolsError> {
    let base = resolve_workspace_path(workspace_root, path.unwrap_or("."))?;
    if !base.abs.exists() {
        return Err(ToolsError::NotFound { path: base.display });
    }
    Ok(base)
}

/// Keep `max` characters of a longer line, a quarter of them before byte `at`, and count what was cut.
fn clip_grep_line(text: &str, at: usize, max: Option<usize>) -> String {
    let Some(max) = max.filter(|&n| text.len() > n && text.chars().nth(n).is_some()) else {
        return text.to_owned();
    };
    let start = text[..at].char_indices().rev().take(max / 4).last().map_or(at, |(i, _)| i);
    let end = start + first_chars(&text[start..], max).len();
    let note = |cut: &str| {
        if cut.is_empty() {
            String::new()
        } else {
            format!("[{} chars cut]", cut.chars().count())
        }
    };
    format!("{}{}{}", note(&text[..start]), &text[start..end], note(&text[end..]))
}

/// Search workspace files with regex and optional glob.
pub fn grep_workspace(workspace_root: &Path, pattern: &str, opts: GrepOptions) -> Result<GrepResult, ToolsError> {
    grep_workspace_with_cancel(workspace_root, pattern, opts, None)
}

/// Cancellable variant of grep_workspace.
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
    let glob = opts.glob.as_deref().map(|g| parse_glob_pattern(workspace_root, g)).transpose()?;
    let base = search_base(workspace_root, opts.path.as_deref())?;
    let files = find_files(&base, glob.as_deref(), cancel)?;
    let search = LineSearch {
        regex,
        max_matches: opts.max_matches.unwrap_or(200).max(1),
        any_size: base.abs.is_file(),
        opts,
        cancel,
    };
    search.files(&files, if files.len() < FEW_FILES { 1 } else { THREADS })
}

struct LineSearch<'a> {
    regex: Regex,
    opts: GrepOptions,
    max_matches: usize,
    /// The caller named one file, which may be larger than those of a search in a directory.
    any_size: bool,
    cancel: Option<&'a CancelToken>,
}

enum FileHits {
    /// The hits, and whether the file has more of them than the search may return.
    Found(Vec<GrepMatch>, bool),
    Skipped(&'static str),
}

impl LineSearch<'_> {
    /// Searches the files in their order and ends at the first hit that is too many.
    fn files(&self, files: &[(String, PathBuf)], threads: usize) -> Result<GrepResult, ToolsError> {
        let mut matches = Vec::new();
        let mut skipped = Vec::new();
        let end = map_in_order(
            files,
            threads,
            |(name, path)| self.file(name, path),
            |(name, _), hits| match hits {
                Ok(FileHits::Found(mut found, more)) => {
                    let room = self.max_matches - matches.len();
                    let too_many = more || found.len() > room;
                    found.truncate(room);
                    matches.append(&mut found);
                    if too_many {
                        ControlFlow::Break(Ok(()))
                    } else {
                        ControlFlow::Continue(())
                    }
                }
                Ok(FileHits::Skipped(reason)) => {
                    skipped.push(SkippedGrepFile { path: name.clone(), reason: reason.to_owned() });
                    ControlFlow::Continue(())
                }
                Err(error) => ControlFlow::Break(Err(error)),
            },
        );
        let truncated = match end {
            ControlFlow::Continue(()) => false,
            ControlFlow::Break(end) => end.map(|()| true)?,
        };
        Ok(GrepResult { returned_count: matches.len(), matches, skipped, truncated })
    }

    fn file(&self, name: &str, path: &Path) -> Result<FileHits, ToolsError> {
        file_step("grep_file");
        check_cancelled(self.cancel, "grep cancelled during file scan")?;
        let Ok(mut reader) = HashReader::open(path) else {
            return Ok(FileHits::Skipped("file unreadable"));
        };
        if !self.any_size && reader.get_ref().file.metadata().is_ok_and(|meta| meta.len() > MAX_GREP_FILE_BYTES) {
            return Ok(FileHits::Skipped("file exceeds recursive grep size limit"));
        }
        let GrepOptions { context_lines, max_line_chars, .. } = self.opts;
        let mut raw = Vec::new();
        let mut decoded = None;
        let mut before = VecDeque::new();
        let mut found: Vec<GrepMatch> = Vec::new();
        // Indices of matches that still need trailing context.
        let mut pending = VecDeque::<usize>::new();
        let mut line = 0;
        let mut more = false;
        loop {
            check_cancelled(self.cancel, "grep cancelled during line scan")?;
            let input: &mut dyn BufRead = match &mut decoded {
                Some(text) => text,
                None => &mut reader,
            };
            match input.take(MAX_GREP_FILE_BYTES + 1).read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(_) if raw.len() as u64 > MAX_GREP_FILE_BYTES => {
                    return Ok(FileHits::Skipped("line exceeds grep size limit"));
                }
                Err(_) => return Ok(FileHits::Skipped("file unreadable")),
                _ => {}
            }
            line += 1;
            let Ok(text) = std::str::from_utf8(&raw) else {
                if raw.contains(&0)
                    && !(line == 1 && (raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff])))
                {
                    return Ok(FileHits::Skipped("binary file"));
                }
                let Ok(text) = decode_again(&mut reader) else {
                    return Ok(FileHits::Skipped("unknown text encoding"));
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
                return Ok(FileHits::Skipped("binary file"));
            }
            let text = strip_line_ending(without_bom(line, text));
            while pending.front().is_some_and(|&i| line - found[i].line > context_lines) {
                pending.pop_front();
            }
            for &i in &pending {
                found[i].after.push(GrepContextLine { line, text: clip_grep_line(text, 0, max_line_chars) });
            }
            if !more && self.regex.is_match(text) {
                if found.len() >= self.max_matches {
                    more = true;
                } else {
                    if context_lines > 0 {
                        pending.push_back(found.len());
                    }
                    let at = if max_line_chars.is_some() { self.regex.find(text).map_or(0, |m| m.start()) } else { 0 };
                    found.push(GrepMatch {
                        path: name.to_owned(),
                        line,
                        text: clip_grep_line(text, at, max_line_chars),
                        rev_short: String::new(),
                        before: before.iter().cloned().collect(),
                        after: Vec::new(),
                    });
                }
            }
            if !more && context_lines > 0 {
                if before.len() == context_lines {
                    before.pop_front();
                }
                before.push_back(GrepContextLine { line, text: clip_grep_line(text, 0, max_line_chars) });
            }
            raw.clear();
            if more && pending.is_empty() {
                break;
            }
        }
        if !found.is_empty() {
            file_step("grep_file_searched");
            // The bytes that were searched were hashed on the way; the rest belongs to the revision too.
            if io::copy(&mut reader, &mut io::sink()).is_err() {
                return Ok(FileHits::Skipped("file unreadable"));
            }
            let hash = reader.get_ref().hash.finalize().to_hex();
            for hit in &mut found {
                hit.rev_short = hash[..8].to_owned();
            }
        }
        Ok(FileHits::Found(found, more))
    }
}

/// Gives the results of `map` to `take` in the order of the items, until `take` breaks. A thread is at most AHEAD
/// results in front, so that an early end wastes little work and a slow item does not fill the memory.
fn map_in_order<T: Sync, R: Send, B>(
    items: &[T],
    threads: usize,
    map: impl Fn(&T) -> R + Sync,
    mut take: impl FnMut(&T, R) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if threads < 2 {
        return items.iter().try_for_each(|item| take(item, map(item)));
    }
    std::thread::scope(|scope| {
        let map = &map;
        let lanes: Vec<_> = (0..threads)
            .map(|lane| {
                let (sender, results) = sync_channel(AHEAD);
                scope
                    .spawn(move || items.iter().skip(lane).step_by(threads).all(|item| sender.send(map(item)).is_ok()));
                results
            })
            .collect();
        // The end of this closure drops the receivers, and with them the threads end.
        items.iter().zip(lanes.iter().cycle()).try_for_each(|(item, lane)| match lane.recv() {
            Ok(result) => take(item, result),
            // The thread panicked; the scope passes that on.
            Err(_) => ControlFlow::Continue(()),
        })
    })
}

/// Name (relative to the workspace) and path of every file below `base` that the ignore files and `glob` let
/// through, sorted by name. The walk does not enter links, so nothing outside of the workspace is found.
fn find_files(
    base: &WorkspacePath,
    glob: Option<&[String]>,
    cancel: Option<&CancelToken>,
) -> Result<Vec<(String, PathBuf)>, ToolsError> {
    let wanted = |name: &str| glob.is_none_or(|patterns| glob_matches(patterns, name));
    if base.abs.is_file() {
        let file = (base.display.clone(), base.abs.clone());
        return Ok(if wanted(&file.0) { vec![file] } else { Vec::new() });
    }
    let found = Mutex::new(Vec::new());
    let visit = |entry: Result<DirEntry, ignore::Error>| {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return WalkState::Quit;
        }
        if let Ok(entry) = entry {
            if entry.file_type().is_some_and(|kind| kind.is_file()) {
                let name = name_below(base, entry.path());
                if wanted(&name) {
                    found.lock().unwrap_or_else(|e| e.into_inner()).push((name, entry.into_path()));
                }
            }
        }
        WalkState::Continue
    };
    WalkBuilder::new(&base.abs)
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .filter_entry(|entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            entry.depth() == 0 || !(is_dir && entry.file_name().to_str().is_some_and(is_skipped_dir))
        })
        .threads(THREADS)
        .build_parallel()
        .run(|| Box::new(visit));
    check_cancelled(cancel, "workspace walk cancelled")?;
    let mut found = found.into_inner().unwrap_or_else(|e| e.into_inner());
    found.sort_unstable();
    Ok(found)
}

fn name_below(base: &WorkspacePath, path: &Path) -> String {
    let mut name = if base.display == "." { String::new() } else { base.display.clone() };
    for part in path.strip_prefix(&base.abs).unwrap_or(path).components() {
        if !name.is_empty() {
            name.push('/');
        }
        name.push_str(&part.as_os_str().to_string_lossy());
    }
    name
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::super::{compute_blake3, on_file_step};
    use super::*;

    #[test]
    fn a_search_ends_when_it_is_cancelled_during_the_walk_or_the_scan() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..FEW_FILES - 1 {
            fs::write(tmp.path().join(format!("f_{i:02}.rs")), b"needle line\n").unwrap();
        }
        let token = CancelToken::new();
        let cancel_at_the_third_file = token.clone();
        let scanned = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&scanned);
        let _hook = on_file_step(move |step| {
            if step == "grep_file" && count.fetch_add(1, AtomicOrdering::SeqCst) == 2 {
                cancel_at_the_third_file.cancel();
            }
        });
        let error = grep_workspace_with_cancel(tmp.path(), "needle", GrepOptions::default(), Some(&token)).unwrap_err();
        assert!(matches!(error, ToolsError::Cancelled(_)), "{error:?}");
        assert_eq!(scanned.load(AtomicOrdering::SeqCst), 3);

        let base = search_base(tmp.path(), None).unwrap();
        assert_eq!(find_files(&base, None, None).unwrap().len(), FEW_FILES - 1);
        assert!(matches!(find_files(&base, None, Some(&token)), Err(ToolsError::Cancelled(_))));
    }

    #[test]
    fn several_threads_find_what_one_finds_in_the_same_order() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..200 {
            let dir = tmp.path().join(format!("d{}", i % 7));
            fs::create_dir_all(&dir).unwrap();
            let text = match i % 5 {
                0 => "nothing\n".to_owned(),
                4 => "hit\0".to_owned(),
                hits => "before\nhit\nafter\n".repeat(hits),
            };
            fs::write(dir.join(format!("f{i}.txt")), text).unwrap();
        }
        let base = search_base(tmp.path(), None).unwrap();
        let files = find_files(&base, None, None).unwrap();
        let regex = Regex::new("hit").unwrap();
        for (max_matches, truncated) in [(1, true), (100, true), (239, true), (240, false), (241, false)] {
            let search = LineSearch {
                regex: regex.clone(),
                opts: GrepOptions { context_lines: 1, ..Default::default() },
                max_matches,
                any_size: false,
                cancel: None,
            };
            let one = search.files(&files, 1).unwrap();
            assert_eq!((one.returned_count, one.truncated), (max_matches.min(240), truncated));
            assert_eq!(one, search.files(&files, THREADS).unwrap(), "{max_matches}");
        }
    }

    #[test]
    fn the_revision_of_a_hit_is_that_of_the_searched_bytes() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("a.rs");
        let searched = b"line one\nneedle\nline three\n";
        fs::write(&file, searched).unwrap();
        let _hook = on_file_step(move |step| {
            if step == "grep_file_searched" {
                fs::write(&file, b"another program\n").unwrap();
            }
        });
        let result = grep_workspace(tmp.path(), "needle", GrepOptions::default()).unwrap();
        assert_eq!(result.matches[0].rev_short, compute_blake3(searched).1);
    }
}
