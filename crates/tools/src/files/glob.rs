//! Path patterns of h.glob and h.grep.

use std::path::{Component, Path};

use harness_process::path_for_node;

use super::paths::{cached_workspace_roots, strip_prefix_case_aware};
use crate::ToolsError;

const MAX_GLOB_EXPANSIONS: usize = 256;

/// Matching is against paths relative to the workspace root, so a pattern written from the root ("./x" or an
/// absolute path) is rewritten to "./x". The mark stays because a bare "*.rs" matches names in any directory.
fn anchor_glob(workspace_root: &Path, pat: String) -> Result<String, ToolsError> {
    let path = Path::new(&pat);
    let rel = match path.components().next() {
        Some(Component::Prefix(_) | Component::RootDir) => {
            let (canon, lexical) = cached_workspace_roots(workspace_root)?;
            strip_prefix_case_aware(path, &canon).or_else(|()| strip_prefix_case_aware(path, &lexical))
        }
        Some(Component::CurDir) => strip_prefix_case_aware(path, Path::new("")),
        _ if path.components().any(|c| c == Component::ParentDir) => Err(()),
        _ => return Ok(pat),
    };
    rel.map(|parts| format!("./{}", parts.join("/"))).map_err(|()| ToolsError::PathEscape {
        path: pat,
        root: Some(path_for_node(workspace_root).display().to_string()),
    })
}

pub(super) fn parse_glob_pattern(workspace_root: &Path, glob: &str) -> Result<Vec<String>, ToolsError> {
    if glob.is_empty() {
        return Err(ToolsError::InvalidArgument("glob pattern must be non-empty".to_owned()));
    }
    let normalized = glob.replace('\\', "/");
    let mut work = vec![normalized];
    let mut expanded = Vec::new();

    while let Some(pat) = work.pop() {
        if let Some((open, close)) = find_innermost_brace_pair(&pat) {
            let prefix = &pat[..open];
            let suffix = &pat[close + 1..];
            for alt in pat[open + 1..close].split(',') {
                if work.len() + expanded.len() >= MAX_GLOB_EXPANSIONS {
                    return Err(ToolsError::InvalidArgument("glob brace expansion exceeded limit".to_owned()));
                }
                work.push(format!("{prefix}{alt}{suffix}"));
            }
        } else {
            expanded.push(anchor_glob(workspace_root, pat)?);
        }
    }
    Ok(expanded)
}

fn find_innermost_brace_pair(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut last_open = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'{' {
            last_open = Some(i);
        } else if b == b'}' {
            if let Some(open) = last_open {
                return Some((open, i));
            }
        }
    }
    None
}

pub(super) fn glob_matches(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| {
        if !p.contains('/') {
            let file_name = path.rsplit('/').next().unwrap_or(path);
            wildcard_match(p.as_bytes(), file_name.as_bytes())
        } else {
            wildcard_match(p.strip_prefix("./").unwrap_or(p).as_bytes(), path.as_bytes())
        }
    })
}

#[derive(Clone, Copy, Debug)]
enum GlobTok {
    DoubleStarSlash,
    DoubleStar,
    Star,
    Question,
    Lit(u8),
}

fn tokenize_glob(pat: &[u8]) -> Vec<GlobTok> {
    let mut toks = Vec::new();
    let mut i = 0usize;
    while i < pat.len() {
        if i + 1 < pat.len() && pat[i] == b'*' && pat[i + 1] == b'*' {
            while i < pat.len() && pat[i] == b'*' {
                i += 1;
            }
            if i < pat.len() && pat[i] == b'/' {
                i += 1;
                toks.push(GlobTok::DoubleStarSlash);
            } else {
                toks.push(GlobTok::DoubleStar);
            }
        } else if pat[i] == b'*' {
            while i < pat.len() && pat[i] == b'*' {
                i += 1;
            }
            toks.push(GlobTok::Star);
        } else if pat[i] == b'?' {
            i += 1;
            toks.push(GlobTok::Question);
        } else {
            toks.push(GlobTok::Lit(pat[i]));
            i += 1;
        }
    }
    toks
}

/// Exact path glob matching: '*' and '?' never cross '/'; only '**' / '**/' spans directories.
fn wildcard_match(pat: &[u8], text: &[u8]) -> bool {
    // Fast path for the most common patterns: `*.ext` and `**/*.ext` with literal suffix.
    if let Some(suffix) = pat.strip_prefix(b"**/*") {
        if !suffix.iter().any(|&b| b == b'*' || b == b'?' || b == b'/') {
            return text.ends_with(suffix);
        }
    } else if let Some(suffix) = pat.strip_prefix(b"*") {
        if !suffix.iter().any(|&b| b == b'*' || b == b'?' || b == b'/') {
            return text.ends_with(suffix) && !text[..text.len() - suffix.len()].contains(&b'/');
        }
    }

    let toks = tokenize_glob(pat);
    let m = toks.len();
    let n = text.len();
    let mut next_row = vec![false; n + 1];
    let mut curr_row = vec![false; n + 1];
    next_row[n] = true;

    for i in (0..m).rev() {
        match toks[i] {
            GlobTok::DoubleStarSlash => {
                // in_seg: inside a folder name, which is consumed up to the next '/' before the later tokens go on,
                // so that '**/' matches whole folder names only and never stops in the middle of a file name.
                let mut in_seg = false;
                for j in (0..=n).rev() {
                    in_seg = j < n && if text[j] == b'/' { next_row[j + 1] || curr_row[j + 1] } else { in_seg };
                    curr_row[j] = next_row[j] || in_seg;
                }
            }
            GlobTok::DoubleStar => {
                for j in (0..=n).rev() {
                    curr_row[j] = next_row[j] || (j < n && curr_row[j + 1]);
                }
            }
            GlobTok::Star => {
                for j in (0..=n).rev() {
                    curr_row[j] = next_row[j] || (j < n && text[j] != b'/' && curr_row[j + 1]);
                }
            }
            GlobTok::Question => {
                curr_row[n] = false;
                for j in 0..n {
                    curr_row[j] = text[j] != b'/' && next_row[j + 1];
                }
            }
            GlobTok::Lit(c) => {
                curr_row[n] = false;
                for j in 0..n {
                    curr_row[j] = text[j] == c && next_row[j + 1];
                }
            }
        }
        std::mem::swap(&mut curr_row, &mut next_row);
    }

    next_row[0]
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::super::{glob_workspace, GlobOptions};
    use super::*;

    #[test]
    fn double_star_slash_matches_only_whole_directory_segments() {
        let m = |pat: &str, path: &str| glob_matches(&[pat.to_owned()], path);
        assert!(!m("**/test_*.py", "src/mytest_x.py"));
        assert!(!m("**/index.ts", "src/reindex.ts"));
        assert!(!m("**/Cargo.toml", "xCargo.toml"));
        assert!(!m("src/**/b.rs", "src/a/xb.rs"));
        assert!(m("**/test_*.py", "test_a.py"));
        assert!(m("**/test_*.py", "a/b/test_a.py"));
        assert!(m("src/**/b.rs", "src/b.rs"));
        assert!(m("src/**/b.rs", "src/a/c/b.rs"));
        assert!(m("**/*.rs", "a/b.rs"));
        assert!(m("a/**/", "a/b/"));

        let tmp = TempDir::new().expect("tempdir");
        for rel in ["src/mytest_x.py", "tests/test_a.py"] {
            let p = tmp.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"pass\n").unwrap();
        }
        let res = glob_workspace(tmp.path(), "**/test_*.py", GlobOptions::default()).unwrap();
        assert_eq!(res.files, vec!["tests/test_a.py".to_owned()]);
    }
}
