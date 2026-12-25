//! JSON with comments, and the search for JSON files that a program left broken.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::de::IgnoredAny;

use super::PreflightDiagnostic;

// A relaxed parse must not turn a broken strict-JSON file (e.g. package.json)
// into Skipped + allow_squash. Limit this fallback to known JSONC consumers.
pub(super) fn jsonc_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    let name = name.to_ascii_lowercase();
    name.starts_with("tsconfig.")
        || name.starts_with("jsconfig.")
        || (path.parent().and_then(Path::file_name).is_some_and(|s| s == ".vscode")
            && matches!(name.as_str(), "settings.json" | "launch.json" | "tasks.json" | "extensions.json"))
}

/// JSON files modified since `since` that do not parse even with comments and trailing commas allowed.
/// Bounded in time, file size and count, and honors .gitignore: a cheap reminder, not a full check.
pub fn broken_json_since(root: &Path, since: std::time::SystemTime) -> Vec<PreflightDiagnostic> {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    const MAX_FOUND: usize = 5;
    let deadline = Instant::now() + Duration::from_millis(500);
    let walk = ignore::WalkBuilder::new(root)
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .git_global(false)
        .filter_entry(|e| !e.file_name().to_str().is_some_and(crate::files::is_skipped_dir))
        .build();
    let mut found = Vec::new();
    for entry in walk {
        if found.len() == MAX_FOUND || Instant::now() >= deadline {
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file())
            || !entry.path().extension().is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_BYTES || !meta.modified().is_ok_and(|t| t >= since) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Err(err) = serde_json::from_slice::<IgnoredAny>(&strip_jsonc(text)) {
            let path = entry.path().strip_prefix(root).unwrap_or(entry.path());
            found.push(PreflightDiagnostic {
                tier: 1,
                path: Some(path.to_string_lossy().replace('\\', "/")),
                line: Some(err.line()),
                message: format!("invalid JSON (changed while a shell command ran): {err}"),
            });
        }
    }
    found
}

/// Blank comments and trailing commas without joining adjacent tokens,
/// modifying quoted text, or moving diagnostic byte offsets/line numbers.
pub(super) fn strip_jsonc(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let mut trailing_comma = None;
    let mut previous = None;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let Some(length) = text[i + 2..].find("*/") else {
                    // Leave the unclosed comment in place for serde's diagnostic.
                    break;
                };
                let end = i + 2 + length + 2;
                for byte in &mut out[i..end] {
                    if !matches!(*byte, b'\n' | b'\r') {
                        *byte = b' ';
                    }
                }
                i = end;
                continue;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'}' | b']' => {
                if let Some(index) = trailing_comma {
                    out[index] = b' ';
                }
            }
            _ => {}
        }
        trailing_comma = (b == b',' && !matches!(previous, None | Some(b'{' | b'[' | b','))).then_some(i);
        previous = Some(b);
        i += 1;
    }
    out
}
