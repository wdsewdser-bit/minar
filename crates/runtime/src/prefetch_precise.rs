//! High-confidence local evidence: no fuzzy grep, ledger anchors or head fallback.
use crate::prefetch::SliceCoordinate;
use std::path::Path;
pub fn locate(root: &Path, candidates: &[String], user: &str) -> Vec<SliceCoordinate> {
    let mut explicit = Vec::new();
    for path in candidates {
        let normalized = path.replace('\\', "/");
        let base = normalized.rsplit('/').next().unwrap_or(path);
        for name in [path.as_str(), base] {
            if name == base
                && candidates
                    .iter()
                    .filter(|p| p.replace('\\', "/").rsplit('/').next() == Some(base))
                    .count()
                    != 1
            {
                continue;
            }
            for (i, _) in user.match_indices(&format!("{name}:")) {
                let n = user[i + name.len() + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>();
                if let Ok(n) = n {
                    if n > 0 && n <= 1_000_000 {
                        explicit.push((path.clone(), n));
                    }
                }
            }
        }
    }
    let terms = crate::prefetch_locate::terms(user, "");
    let mut definitions = Vec::new();
    let mut definition_hits = 0usize;
    for path in candidates.iter().take(64) {
        let Ok(p) = harness_tools::files::resolve_workspace_path(root, path) else {
            continue;
        };
        if !std::fs::metadata(&p.abs).is_ok_and(|m| m.is_file() && m.len() <= 2 * 1024 * 1024) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&p.abs) else {
            continue;
        };
        let lines: Vec<_> = content.lines().collect();
        for (p, n) in &explicit {
            if p == path && (*n as usize) <= lines.len() {
                definitions.push(SliceCoordinate {
                    path: path.clone(),
                    start_line: n.saturating_sub(12).max(1),
                    end_line: (n + 12).min(lines.len() as u32),
                    reason: "precise user file:line".into(),
                });
            }
        }
        if !explicit.is_empty() {
            continue;
        }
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
    definitions.sort_by(|a, b| (&a.path, a.start_line).cmp(&(&b.path, b.start_line)));
    definitions.dedup_by(|a, b| a.path == b.path && a.start_line == b.start_line);
    if explicit.is_empty() && definition_hits != 1 {
        return vec![];
    }
    definitions.truncate(8);
    definitions
}
#[cfg(test)]
mod tests {
    use super::*;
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
        std::fs::write(d.path().join("a.rs"),"fn duplicated() {}\nfn duplicated() {}\n").unwrap();
        assert!(locate(d.path(), &["a.rs".into()], "duplicated").is_empty());
    }
}
