//! Bounded, revision-aware workspace excerpts for the Claude continuation packet.

use std::collections::{hash_map::Entry, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::relative_path;

pub(super) const ANCHOR_BYTES: usize = 7_500;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_SCAN_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DISPLAY_TASKS: usize = 4;
const UNAVAILABLE: &str = "Anchor moved, ambiguous, or unavailable; inspect the file before editing.";
const STALE: &str = "Anchor revision changed; read the current file before editing.";

#[derive(Clone, Copy)]
struct Request<'a> {
    order: usize,
    path: &'a str,
    text: &'a str,
    rev: Option<&'a str>,
    task: Option<&'a str>,
}

struct Excerpt<'a> {
    first: Request<'a>,
    tasks: Vec<&'a str>,
    body: String,
}

pub(super) fn valid_revision(rev: &str) -> bool {
    matches!(rev.len(), 8 | 64) && rev.bytes().all(|c| c.is_ascii_hexdigit())
}

fn file_text(path: &Path, remaining: &mut u64) -> Result<String, &'static str> {
    let meta = path.metadata().map_err(|_| UNAVAILABLE)?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(UNAVAILABLE);
    }
    if meta.len() > *remaining {
        return Err("Anchor scan budget exhausted; inspect the relevant file.");
    }
    let file = std::fs::File::open(path).map_err(|_| UNAVAILABLE)?;
    // Keep the cap if the file grows after stat, and never read a non-regular file.
    if !file.metadata().map_err(|_| UNAVAILABLE)?.is_file() {
        return Err(UNAVAILABLE);
    }
    let limit = MAX_FILE_BYTES.min(*remaining);
    let mut bytes = Vec::new();
    let result = file.take(limit + 1).read_to_end(&mut bytes);
    *remaining = remaining.saturating_sub(bytes.len() as u64);
    result.map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > limit {
        return Err(UNAVAILABLE);
    }
    String::from_utf8(bytes).map_err(|_| UNAVAILABLE)
}

fn unique_line(content: &str, text: &str) -> Option<usize> {
    let pos = content.find(text)?;
    // Start after one character, rather than after the whole match: overlapping
    // occurrences are ambiguous too.
    let next = pos + text.chars().next()?.len_utf8();
    if content[next..].contains(text) {
        return None;
    }
    Some(content[..pos].bytes().filter(|b| *b == b'\n').count())
}

fn failure(req: Request<'_>, reason: &str) -> (usize, String) {
    let task = req.task.map(|id| format!(" task={id:?}")).unwrap_or_default();
    (req.order, format!("\n{:?}{task} {reason}\n", req.path))
}

pub(super) fn snippets(workspace: &Path, entries: &[Value]) -> String {
    let Ok(workspace) = workspace.canonicalize() else {
        // Treat invalid roots as unavailable, not as permission to read elsewhere.
        return String::new();
    };
    let mut resolved: HashMap<&str, Option<PathBuf>> = HashMap::new();
    // The Vec retains first-request priority independent of filesystem/hash order.
    let mut groups: Vec<(PathBuf, Vec<Request<'_>>)> = Vec::new();
    let mut group_indices = HashMap::new();
    let mut fragments = Vec::new();
    let mut order = 0;
    for entry in entries.iter().filter(|e| matches!(e["status"].as_str(), Some("in_progress" | "blocked"))) {
        for anchor in entry["anchors"].as_array().into_iter().flatten() {
            let (Some(path), Some(text)) = (anchor["path"].as_str(), anchor["text"].as_str()) else { continue };
            if text.trim().is_empty() || !relative_path(path) {
                continue;
            }
            order += 1;
            let req = Request { order, path, text, rev: anchor["rev"].as_str(), task: entry["task_id"].as_str() };
            let target = resolved
                .entry(path)
                .or_insert_with(|| workspace.join(path).canonicalize().ok().filter(|p| p.starts_with(&workspace)));
            let Some(target) = target else {
                fragments.push(failure(req, UNAVAILABLE));
                continue;
            };
            let idx = *group_indices.entry(target.clone()).or_insert_with(|| {
                groups.push((target.clone(), Vec::new()));
                groups.len() - 1
            });
            groups[idx].1.push(req);
        }
    }

    let mut remaining = MAX_SCAN_BYTES;
    for (path, requests) in groups {
        // Only one immutable byte snapshot per canonical path in this packet.
        let content = match file_text(&path, &mut remaining) {
            Ok(content) => content,
            Err(reason) => {
                fragments.extend(requests.into_iter().map(|req| failure(req, reason)));
                continue;
            }
        };
        let digest = blake3::hash(content.as_bytes()).to_hex();
        let rev = &digest.as_str()[..8];
        let lines: Vec<_> = content.lines().collect();
        let mut excerpts = HashMap::new();
        for req in requests {
            if req.rev.is_some_and(|stated| {
                !rev.eq_ignore_ascii_case(stated) && !digest.as_str().eq_ignore_ascii_case(stated)
            }) {
                fragments.push(failure(req, STALE));
                continue;
            }
            let Some(line) = unique_line(&content, req.text) else {
                fragments.push(failure(req, UNAVAILABLE));
                continue;
            };
            let start = line.saturating_sub(3);
            let end = (start + 9).min(lines.len());
            // This map is scoped to exactly one canonical path and observed revision.
            // Do not merge merely overlapping or text-equal ranges elsewhere.
            let excerpt = match excerpts.entry((start, end)) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let body = lines[start..end]
                        .iter()
                        .flat_map(|s| s.chars().take(160).chain(std::iter::once('\n')))
                        .collect();
                    e.insert(Excerpt { first: req, tasks: Vec::new(), body })
                }
            };
            if let Some(task) = req.task.filter(|task| !excerpt.tasks.contains(task)) {
                excerpt.tasks.push(task);
            }
        }
        for ((start, end), excerpt) in excerpts {
            let task_count = excerpt.tasks.len();
            let shown: Vec<_> = excerpt.tasks.into_iter().take(MAX_DISPLAY_TASKS).collect();
            let extra = if task_count > shown.len() {
                format!(" (+{} tasks)", task_count - shown.len())
            } else {
                String::new()
            };
            let text = format!(
                "\n{:?} lines {}-{end} (rev {rev}, tasks={}){extra}:\n{}\n",
                excerpt.first.path,
                start + 1,
                serde_json::json!(shown),
                excerpt.body,
            );
            fragments.push((excerpt.first.order, text));
        }
    }

    fragments.sort_unstable_by_key(|(order, _)| *order);
    bounded_section(fragments)
}

fn omitted_notice(n: usize) -> String {
    format!("\n{n} anchor record(s) omitted by the byte limit; use the ledger and reread as needed.\n")
}

fn bounded_section(fragments: Vec<(usize, String)>) -> String {
    // The omission notice must itself fit in the section budget.
    let total: usize = fragments.iter().map(|(_, text)| text.len()).sum();
    let limit = if total > ANCHOR_BYTES {
        ANCHOR_BYTES.saturating_sub(omitted_notice(fragments.len()).len())
    } else {
        ANCHOR_BYTES
    };
    let mut out = String::new();
    let mut omitted = 0;
    for (_, fragment) in fragments {
        if fragment.len() <= limit.saturating_sub(out.len()) {
            out.push_str(&fragment);
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        out.push_str(&omitted_notice(omitted));
    }
    out
}
