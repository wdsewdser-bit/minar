//! High-confidence local evidence: no fuzzy grep, ledger anchors or head fallback.
use crate::prefetch::{HotFile, SliceCoordinate};
use harness_tools::files::{compute_blake3, resolve_workspace_path};
use regex::{Captures, Regex};
use std::{collections::BTreeSet, path::Path, sync::OnceLock};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SLICES: usize = 8;

fn file_requests(user: &str) -> impl Iterator<Item = Captures<'_>> {
    static REQUEST: OnceLock<Regex> = OnceLock::new();
    REQUEST.get_or_init(|| Regex::new(r#"(?ix)
        (?:
          (?: `(?P<backtick>[^`\r\n]+)` | "(?P<double>[^"\r\n]+)" | '(?P<single>[^'\r\n]+)'
              | (?P<bare>(?:[a-z]:)?[^\s`"'<>:：，。！？；、（）【】\[\](),;!?=]+?) )
          (?: :(?P<colon>[0-9]+)(?:[-–—](?P<colon_end>[0-9]+))?\b
              | [\t\x20]*(?:[,，][\t\x20]*)?(?:
                  前\s*(?P<head>[0-9]+)\s*行 | first\s+(?P<first>[0-9]+)\s+lines?\b
                  | (?:第\s*|lines?\s+)(?P<start>[0-9]+)(?:\s*[-–—~～到至]\s*(?P<end>[0-9]+))?\s*(?:行|\b)
              )
          )
          | (?P<quoted_coordinate>`[^`\r\n]+:[0-9]+(?:[-–—][0-9]+)?`
              | "[^"\r\n]+:[0-9]+(?:[-–—][0-9]+)?" | '[^'\r\n]+:[0-9]+(?:[-–—][0-9]+)?')
        )
    "#).expect("file and line request pattern")).captures_iter(user).filter(move |m| {
        let start = m.get(0).expect("full match").start();
        // Do not restart in the middle of a malformed path such as a drive/URL prefix.
        !user[..start].ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '\\' | ':' | '-'))
    })
}

pub fn has_explicit_request(user: &str) -> bool {
    file_requests(user).next().is_some()
}

pub fn locate(root: &Path, candidates: &[String], user: &str) -> Vec<SliceCoordinate> {
    locate_with_explicit_revisions(root, candidates, user).0
}

/// Explicit user paths may not be in the hot workset. Return their observed revisions so that
/// the runtime can apply the same revision check at injection time as it does for hot files.
pub fn locate_with_explicit_revisions(
    root: &Path,
    candidates: &[String],
    user: &str,
) -> (Vec<SliceCoordinate>, Vec<HotFile>) {
    let mut explicit = Vec::new();
    let mut revisions = Vec::new();
    let mut seen = BTreeSet::new();
    let mut requested = false;
    for m in file_requests(user).take(64) {
        requested = true;
        let field = |name| m.name(name).map(|x| x.as_str());
        let parse_line = |n: &str| {
            n.parse::<u32>()
                .ok()
                .filter(|n| (1..=1_000_000).contains(n))
        };
        let num = |name| field(name).and_then(parse_line);
        let quoted = field("quoted_coordinate").and_then(|q| q[1..q.len() - 1].rsplit_once(':'));
        let path = quoted
            .map(|(path, _)| path)
            .or_else(|| field("bare"))
            .or_else(|| field("backtick"))
            .or_else(|| field("double"))
            .or_else(|| field("single"))
            .unwrap();
        if path.len() > 512 {
            continue;
        }
        let (start, end) = if let Some((_, range)) = quoted {
            let mut parts = range.split(['-', '–', '—']);
            let start = parts.next().and_then(parse_line);
            let end = parts.next().map(parse_line).unwrap_or(start);
            (start, end)
        } else if field("head").is_some() || field("first").is_some() {
            (Some(1), num("head").or_else(|| num("first")))
        } else {
            let start = num("colon").or_else(|| num("start"));
            let end = if field("colon_end").is_some() {
                num("colon_end")
            } else if field("end").is_some() {
                num("end")
            } else {
                start
            };
            (start, end)
        };
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        if start > end {
            continue;
        }
        let Ok(mut wp) = resolve_workspace_path(root, path) else {
            continue;
        };
        // Preserve the unique hot-file basename shorthand, but never reinterpret a rejected path.
        if !path.contains(['/', '\\', ':']) && !wp.abs.is_file() {
            let mut by_name = candidates
                .iter()
                .filter(|p| p.rsplit(['/', '\\']).next() == Some(path));
            if let Some(candidate) = by_name.next() {
                if by_name.next().is_none() {
                    let Ok(resolved) = resolve_workspace_path(root, candidate) else {
                        continue;
                    };
                    wp = resolved;
                }
            }
        }
        if !std::fs::metadata(&wp.abs).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&wp.abs) else {
            continue;
        };
        let line_count = content.lines().count() as u32;
        if start > line_count || content.len() as u64 > MAX_FILE_BYTES {
            continue;
        }
        let end = end.min(line_count);
        if !seen.insert((wp.key, start, end)) {
            continue;
        }
        let (current_blob_hash, _) = compute_blake3(content.as_bytes());
        revisions.push(HotFile {
            path: wp.display.clone(),
            current_blob_hash,
        });
        explicit.push(SliceCoordinate {
            path: wp.display,
            start_line: start,
            end_line: end,
            reason: "precise user file:line".into(),
        });
        if explicit.len() >= MAX_SLICES {
            break;
        }
    }
    if requested {
        return (explicit, revisions);
    }
    (locate_definition(root, candidates, user), Vec::new())
}

fn locate_definition(root: &Path, candidates: &[String], user: &str) -> Vec<SliceCoordinate> {
    let terms = crate::prefetch_locate::terms(user, "");
    let mut definitions = Vec::new();
    let mut definition_hits = 0usize;
    for path in candidates.iter().take(64) {
        let Ok(p) = resolve_workspace_path(root, path) else {
            continue;
        };
        if !std::fs::metadata(&p.abs).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&p.abs) else {
            continue;
        };
        let lines: Vec<_> = content.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if ["//", "#", "/*", "*"]
                .iter()
                .any(|s| line.trim_start().starts_with(s))
            {
                continue;
            }
            let words: Vec<_> = line
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .filter(|s| !s.is_empty())
                .collect();
            for (at, pair) in words.windows(2).enumerate() {
                let qualifiers = words[..at].iter().all(|w| {
                    [
                        "pub",
                        "crate",
                        "self",
                        "super",
                        "async",
                        "unsafe",
                        "export",
                        "default",
                        "declare",
                        "abstract",
                        "public",
                        "private",
                        "protected",
                        "static",
                    ]
                    .contains(w)
                });
                if qualifiers
                    && !line[..line.find(pair[0]).unwrap_or(0)].contains(['"', '\''])
                    && [
                        "fn", "def", "class", "struct", "enum", "trait", "function", "const",
                        "type",
                    ]
                    .contains(&pair[0])
                    && terms.iter().any(|t| t.text == pair[1])
                {
                    definition_hits += 1;
                    definitions.push(SliceCoordinate {
                        path: path.clone(),
                        start_line: (i as u32 + 1).saturating_sub(12).max(1),
                        end_line: (i as u32 + 13).min(lines.len() as u32),
                        reason: format!("precise definition: {}", pair[1]),
                    });
                }
            }
        }
    }
    if definition_hits != 1 {
        return vec![];
    }
    definitions
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_request_without_hot_files() {
        let d = tempfile::tempdir().unwrap();
        let rel = "crates/server/src/rpc.rs";
        let file = d.path().join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "use std::path::Path;\r\n".repeat(100)).unwrap();
        let absolute = format!("\"{}\":12", file.display());
        let space_path = d.path().join("source code.rs");
        std::fs::write(&space_path, "// text\n".repeat(15)).unwrap();
        let quoted = format!("读 \"{}:5-8\"", space_path.display());
        let hit = locate(d.path(), &[], &quoted);
        assert_eq!(
            (&*hit[0].path, hit[0].start_line, hit[0].end_line),
            ("source code.rs", 5, 8)
        );
        let cases = [
            (
                "读一下 crates/server/src/rpc.rs 前 30 行，告诉我第一个 use 语句是什么",
                1,
                30,
            ),
            ("读 crates/server/../server/src/rpc.rs 第 40-60 行", 40, 60),
            ("读 crates/server/src/rpc.rs:80-92", 80, 92),
            (&absolute, 12, 12),
        ];
        for (user, start, end) in cases {
            let (slices, revisions) = locate_with_explicit_revisions(d.path(), &[], user);
            assert_eq!(slices.len(), 1, "{user}: {slices:?}");
            assert_eq!(
                (&*slices[0].path, slices[0].start_line, slices[0].end_line),
                (rel, start, end)
            );
            assert_eq!(revisions.len(), 1);
            assert_eq!(revisions[0].path, rel);
        }
    }

    #[test]
    fn explicit_paths_do_not_read_outside_workspace() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("workspace");
        let outside = d.path().join("secret.rs");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::fs::write(root.join("secret.rs"), "inside").unwrap();
        let requests = [
            "读 ../secret.rs:1".to_owned(),
            format!("读 \"{}\" 前 1 行", outside.display()),
        ];
        for user in requests {
            assert!(
                locate(&root, &["secret.rs".into()], &user).is_empty(),
                "{user}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape.rs")).unwrap();
            assert!(locate(&root, &[], "读 escape.rs:1").is_empty());
        }
    }

    #[test]
    fn exact_line_and_definition_not_helper_preview() {
        let d = tempfile::tempdir().unwrap();
        let s = (1..=600)
            .map(|i| {
                if i == 480 {
                    "fn dispatch_exact() {}\n".into()
                } else {
                    format!("// helper_{i}\n")
                }
            })
            .collect::<String>();
        std::fs::write(d.path().join("scheduler.rs"), s).unwrap();
        let c = vec!["scheduler.rs".into()];
        for q in ["scheduler.rs:480 怎么回事", "检查 dispatch_exact"] {
            let r = locate(d.path(), &c, q);
            assert_eq!(r.len(), 1);
            assert!(r[0].start_line <= 480 && r[0].end_line >= 480);
            assert!(r[0].start_line > 400);
        }
        for q in ["why crash", "helper_481", "scheduler.rs:9999"] {
            assert!(locate(d.path(), &c, q).is_empty());
        }
    }
    #[test]
    fn ambiguous_definitions_and_escape_do_not_count() {
        let d = tempfile::tempdir().unwrap();
        for p in ["a.rs", "b.rs"] {
            std::fs::write(d.path().join(p), "fn duplicated() {}\n").unwrap();
        }
        assert!(locate(d.path(), &["a.rs".into(), "b.rs".into()], "duplicated").is_empty());
        assert!(locate(d.path(), &["../secret.rs".into()], "secret.rs:1").is_empty());
        std::fs::write(
            d.path().join("a.rs"),
            "fn duplicated() {}\nfn duplicated() {}\n",
        )
        .unwrap();
        assert!(locate(d.path(), &["a.rs".into()], "duplicated").is_empty());
    }
}
