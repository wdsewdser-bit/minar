//! Trace-Bundled Evidence (P3 7.2):
//! Automatically extracts bounded, version-tagged source context around
//! in-workspace stack frames when a command fails, while folding external
//! dependency frames and rejecting out-of-workspace paths.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use harness_types::BlobRef;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::combine_streams;
use crate::files::{compute_blake3, resolve_workspace_path};
use crate::output_limit::first_chars;
use crate::output_summary::{strip_ansi, MAX_FAILURE_SNIPPET_CHARS};

pub(crate) const DEFAULT_TRACE_MAX_FRAMES: usize = 5;
pub(crate) const DEFAULT_TRACE_CONTEXT_RADIUS: usize = 3;
pub(crate) const DEFAULT_TRACE_MAX_TOTAL_LINES: usize = 40;
pub(crate) const DEFAULT_TRACE_MAX_TOTAL_BYTES: usize = 4096;
pub(crate) const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TraceBundleOptions {
    pub max_frames: usize,
    pub context_radius: usize,
    pub max_total_lines: usize,
    pub max_total_bytes: usize,
}

impl Default for TraceBundleOptions {
    fn default() -> Self {
        Self {
            max_frames: DEFAULT_TRACE_MAX_FRAMES,
            context_radius: DEFAULT_TRACE_CONTEXT_RADIUS,
            max_total_lines: DEFAULT_TRACE_MAX_TOTAL_LINES,
            max_total_bytes: DEFAULT_TRACE_MAX_TOTAL_BYTES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TraceFrameSnippet {
    pub path: String,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub rev_short: String,
    pub start_line: usize,
    pub end_line: usize,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TraceBundle {
    pub frames: Vec<TraceFrameSnippet>,
    pub folded_external_frames: usize,
    pub rejected_outside_frames: usize,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<BlobRef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedTraceFrame {
    pub raw_path: String,
    pub line: usize,
    pub symbol: Option<String>,
}

/// How runtimes and compilers name a place in the source. The first pattern that fits counts.
fn frame_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        const FILE: &str = r#"(?<path>(?:file:///?)?(?:[A-Za-z]:)?[^\s:*?"<>|]+)"#;
        const SOURCE: &str = r#"(?<path>(?:[A-Za-z]:)?[^\s:*?"<>|]+?\.(?:py|rs|js|ts|mjs|cjs|jsx|tsx|go|java))"#;
        [
            // Python: File "a.py", line 3, in f
            r#"^\s*File "(?<path>[^"]+)", line (?<line>\d+)(?:, in (?<symbol>\S+))?"#.to_owned(),
            // pytest, Go and compilers: a.py:3: in f | a_test.go:3: text | a.go:3 +0x1d
            format!(r"^\s*{SOURCE}:(?<line>\d+)(?::\d+)?(?::\s*in\s+(?<symbol>\S+)|:|\s\+0x)"),
            // TypeScript: a.ts(3,5): error
            format!(r"^\s*{SOURCE}\((?<line>\d+),\d+\):"),
            // Rust: thread 'main' panicked at a.rs:3:5:
            format!(r"\bpanicked at {SOURCE}:(?<line>\d+):\d+:?$"),
            // Rust backtraces and rustc: at a.rs:3:5 | --> a.rs:3:5
            format!(r"^\s*(?:at|-->)\s+{FILE}:(?<line>\d+)(?::\d+)?$"),
            // JavaScript: at async f (file:///D:/a.mjs:3:5)
            format!(r"^\s*at\s+(?:async\s+)?(?:(?<symbol>[^(]+?)\s+\()?{FILE}:(?<line>\d+)(?::\d+)?\)?$"),
        ]
        .map(|pattern| Regex::new(&pattern).expect("a valid pattern"))
        .into()
    })
}

/// The path in a file URL; anything else is a path already.
fn path_of_url(raw: &str) -> &str {
    let path = raw.strip_prefix("file://").unwrap_or(raw);
    match path.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => &path[1..],
        _ => path,
    }
}

pub(crate) fn extract_trace_frames(output: &str) -> Vec<ParsedTraceFrame> {
    let mut frames = Vec::new();
    let mut seen = HashSet::new();
    for text in strip_ansi(output).lines() {
        let Some(place) = frame_patterns().iter().find_map(|pattern| pattern.captures(text.trim_end())) else {
            continue;
        };
        let Some(line) = place["line"].parse().ok().filter(|line| *line > 0) else { continue };
        let raw_path = path_of_url(&place["path"]).to_owned();
        if seen.insert((raw_path.clone(), line)) {
            let symbol = place.name("symbol").map(|symbol| symbol.as_str().to_owned());
            frames.push(ParsedTraceFrame { raw_path, line, symbol });
        }
    }
    frames
}

fn is_external_dependency_path(raw_path: &str) -> bool {
    let norm = raw_path.replace('\\', "/").to_ascii_lowercase();
    norm.contains("/site-packages/")
        || norm.contains("/dist-packages/")
        || norm.contains("/node_modules/")
        || norm.contains("/.venv/")
        || norm.contains("/venv/")
        || norm.contains("/.cargo/registry/")
        || norm.contains("/.rustup/toolchains/")
        || norm.starts_with("site-packages/")
        || norm.starts_with("node_modules/")
        || norm.starts_with(".venv/")
        || norm.starts_with("<")
}

fn bundle_frames(
    workspace_root: &Path,
    parsed_frames: Vec<ParsedTraceFrame>,
    evidence_ref: Option<BlobRef>,
    opts: &TraceBundleOptions,
) -> Option<TraceBundle> {
    if parsed_frames.is_empty() {
        return None;
    }

    let mut frames = Vec::new();
    let mut folded_external_frames = 0usize;
    let mut rejected_outside_frames = 0usize;
    let mut total_lines = 0usize;
    let mut total_bytes = 0usize;
    let mut truncated = false;
    let mut dedup_resolved = HashSet::new();

    for frame in parsed_frames {
        if is_external_dependency_path(&frame.raw_path) {
            folded_external_frames += 1;
            continue;
        }

        let resolved = match resolve_workspace_path(workspace_root, &frame.raw_path) {
            Ok(wp) => wp,
            Err(_) => {
                rejected_outside_frames += 1;
                continue;
            }
        };

        if is_external_dependency_path(&resolved.display) {
            folded_external_frames += 1;
            continue;
        }

        if !resolved.abs.is_file() {
            continue;
        }
        let Ok(meta) = fs::metadata(&resolved.abs) else {
            continue;
        };
        if meta.len() > MAX_SOURCE_FILE_BYTES {
            continue;
        }

        if !dedup_resolved.insert((resolved.display.clone(), frame.line)) {
            continue;
        }

        if frames.len() >= opts.max_frames || total_lines >= opts.max_total_lines || total_bytes >= opts.max_total_bytes
        {
            truncated = true;
            break;
        }

        let Ok(raw_bytes) = fs::read(&resolved.abs) else {
            continue;
        };
        let (_, rev_short) = compute_blake3(&raw_bytes);
        let text = String::from_utf8_lossy(&raw_bytes);
        let all_lines: Vec<&str> = text.lines().collect();
        if all_lines.is_empty() || frame.line > all_lines.len() {
            continue;
        }

        let start_line = frame.line.saturating_sub(opts.context_radius).max(1);
        let end_line_target = (frame.line + opts.context_radius).min(all_lines.len());

        let mut snippet_lines = Vec::new();
        let mut actual_end = start_line.saturating_sub(1);
        let mut frame_bytes = 0usize;

        for line_no in start_line..=end_line_target {
            if total_lines + snippet_lines.len() >= opts.max_total_lines {
                truncated = true;
                break;
            }
            let raw_src = all_lines[line_no - 1].trim_end_matches('\r');
            let shown = first_chars(raw_src, MAX_FAILURE_SNIPPET_CHARS);
            let cut = if shown.len() < raw_src.len() { "…" } else { "" };
            let formatted = format!("{line_no}: {shown}{cut}");
            let line_bytes = formatted.len() + 1;
            if total_bytes + frame_bytes + line_bytes > opts.max_total_bytes {
                truncated = true;
                break;
            }
            frame_bytes += line_bytes;
            actual_end = line_no;
            snippet_lines.push(formatted);
        }

        if snippet_lines.is_empty() {
            truncated = true;
            break;
        }

        total_lines += snippet_lines.len();
        total_bytes += frame_bytes;
        frames.push(TraceFrameSnippet {
            path: resolved.display,
            line: frame.line,
            symbol: frame.symbol,
            rev_short,
            start_line,
            end_line: actual_end,
            lines: snippet_lines,
        });
    }

    if frames.is_empty() && folded_external_frames == 0 && rejected_outside_frames == 0 {
        return None;
    }

    Some(TraceBundle {
        frames,
        folded_external_frames,
        rejected_outside_frames,
        total_lines,
        total_bytes,
        truncated,
        evidence_ref,
    })
}

pub(crate) fn project_trace_bundle<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    base: Cow<'a, Value>,
    workspace_root: Option<&Path>,
) -> Cow<'a, Value> {
    let Some(root) = workspace_root else {
        return base;
    };
    let Some(raw) = raw_value.as_object() else {
        return base;
    };

    let (frames, evidence_ref) = match tool_name {
        "bash" | "h.bash" => {
            let status = raw.get("status").and_then(Value::as_str);
            let exit_code = raw.get("exit_code").and_then(Value::as_i64);
            let failed = status != Some("succeeded") || exit_code != Some(0);
            if !failed {
                return base;
            }
            let combined = match (raw.get("stdout").and_then(Value::as_str), raw.get("stderr").and_then(Value::as_str))
            {
                (Some(out), Some(err)) => combine_streams(out, err),
                _ => raw.get("output").and_then(Value::as_str).unwrap_or_default().to_owned(),
            };
            let ev_ref = raw.get("output_ref").and_then(|v| BlobRef::deserialize(v).ok());
            (extract_trace_frames(&combined), ev_ref)
        }
        "verify_targets" | "h.verify_targets" => {
            let status = raw.get("status").and_then(Value::as_str);
            let failed = status != Some("passed");
            if !failed {
                return base;
            }
            let mut frames = Vec::new();
            if let Some(arr) = raw.get("failure_snippets").and_then(Value::as_array) {
                for item in arr {
                    // The structured location already carries the verified
                    // workspace base. A quoted assertion in the free-form
                    // snippet is not another location, even if it looks like one.
                    let path = item.get("path").or_else(|| item.get("file")).and_then(Value::as_str);
                    let line = item
                        .get("line")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|&n| n > 0);
                    if let (Some(path), Some(line)) = (path, line) {
                        frames.push(ParsedTraceFrame { raw_path: path.to_owned(), line, symbol: None });
                    } else if let Some(msg) = item.get("message").and_then(Value::as_str) {
                        // Older receipts carried unstructured trace text here.
                        frames.extend(extract_trace_frames(msg));
                    }
                }
            }
            let ev_ref =
                raw.get("evidence_ref").or_else(|| raw.get("output_ref")).and_then(|v| BlobRef::deserialize(v).ok());
            (frames, ev_ref)
        }
        _ => return base,
    };

    let Some(bundle) = bundle_frames(root, frames, evidence_ref, &TraceBundleOptions::default()) else {
        return base;
    };
    let Ok(bundle_val) = serde_json::to_value(bundle) else {
        return base;
    };

    let mut view = base.into_owned();
    if let Some(result) = view.as_object_mut() {
        result.insert("trace_bundle".to_owned(), bundle_val);
    }
    Cow::Owned(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A workspace with one file of 14 numbered lines.
    fn workspace_with(file: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, (1..=14).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
        root
    }

    #[test]
    fn a_bundle_shows_source_of_the_workspace_and_only_counts_the_rest() {
        let root = workspace_with("src/app.py");
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.py");
        fs::write(&secret, "TOKEN = 'do-not-leak'\n").unwrap();
        let output = format!(
            "  File \"{}\", line 1, in <module>\n  File \"/usr/lib/python3/site-packages/pkg/helper.py\", line 12, in \
             wrap\n  File \"src/app.py\", line 7, in divide\nZeroDivisionError: division by zero\n",
            secret.display()
        );
        let output_ref = BlobRef::from_bytes(output.as_bytes(), "text/plain; charset=utf-8");
        let raw = json!({"status": "failed", "exit_code": 1, "stdout": "", "stderr": output, "output_ref": output_ref});
        let view = project_trace_bundle("bash", &raw, Cow::Borrowed(&raw), Some(root.path()));
        let bundle: TraceBundle = serde_json::from_value(view["trace_bundle"].clone()).unwrap();
        assert_eq!((bundle.folded_external_frames, bundle.rejected_outside_frames), (1, 1));
        assert_eq!(bundle.evidence_ref, Some(output_ref));
        let [frame] = &bundle.frames[..] else { panic!("{bundle:?}") };
        assert_eq!((frame.path.as_str(), frame.line, frame.symbol.as_deref()), ("src/app.py", 7, Some("divide")));
        assert_eq!(frame.rev_short, compute_blake3(&fs::read(root.path().join("src/app.py")).unwrap()).1);
        assert_eq!(frame.lines, (4..=10).map(|i| format!("{i}: line {i}")).collect::<Vec<_>>());
        assert!(!view.to_string().replace(raw["stderr"].as_str().unwrap(), "").contains("do-not-leak"));

        // What a command that succeeded writes about errors is no error of its own.
        let fine = json!({"status": "succeeded", "exit_code": 0, "stdout": "", "stderr": raw["stderr"]});
        assert_eq!(project_trace_bundle("bash", &fine, Cow::Borrowed(&fine), Some(root.path())).as_ref(), &fine);
    }

    #[test]
    fn the_place_of_a_failed_test_is_not_read_from_its_message() {
        let root = workspace_with("tests/test_calc.py");
        let raw = json!({"status": "failed", "failure_snippets": [
            {"id": "tests/test_calc.py::test_x", "path": "tests/test_calc.py", "line": 12, "snippet": "assert 1 == 2"},
            {"id": "tests/test_calc.py::test_y", "path": "tests/test_calc.py",
             "snippet": "tests/test_calc.py:1: an assertion string, not a frame"}]});
        let view = project_trace_bundle("verify_targets", &raw, Cow::Borrowed(&raw), Some(root.path()));
        let bundle: TraceBundle = serde_json::from_value(view["trace_bundle"].clone()).unwrap();
        let [frame] = &bundle.frames[..] else { panic!("{bundle:?}") };
        assert_eq!((frame.path.as_str(), frame.line), ("tests/test_calc.py", 12));
        assert!(frame.lines.contains(&"12: line 12".to_owned()), "{frame:?}");
    }

    #[test]
    fn a_bundle_stays_within_its_limits() {
        let root = tempfile::tempdir().unwrap();
        let mut source = String::new();
        let mut trace = String::from("Traceback (most recent call last):\n");
        for i in 1..=20 {
            source.push_str(&format!("x_{i} = '{}'\n", "a".repeat(120)));
            trace.push_str(&format!("  File \"big.py\", line {i}, in fn_{i}\n"));
        }
        fs::write(root.path().join("big.py"), source).unwrap();
        // Every line has 132 bytes with its number.
        for ((max_frames, context_radius, max_total_lines, max_total_bytes), frames, lines) in
            [((2, 0, 99, 9999), 2, 2), ((9, 2, 6, 9999), 2, 6), ((9, 0, 99, 512), 3, 3), ((99, 0, 99, 9999), 20, 20)]
        {
            let limits = TraceBundleOptions { max_frames, context_radius, max_total_lines, max_total_bytes };
            let bundle = bundle_frames(root.path(), extract_trace_frames(&trace), None, &limits).unwrap();
            assert_eq!((bundle.frames.len(), bundle.total_lines), (frames, lines), "{limits:?}");
            assert!(bundle.total_bytes <= max_total_bytes, "{limits:?}: {}", bundle.total_bytes);
            assert_eq!(bundle.truncated, frames < 20, "{limits:?}");
        }
    }

    #[test]
    fn the_places_of_every_runtime_are_found() {
        for (text, path, line, symbol) in [
            ("  File \"/a/b.py\", line 3, in f", "/a/b.py", 3, Some("f")),
            ("tests/test_a.py:7: in test_x", "tests/test_a.py", 7, Some("test_x")),
            ("tests/test_a.py:7: AssertionError", "tests/test_a.py", 7, None),
            ("    a_test.go:12: want 1, got 2", "a_test.go", 12, None),
            ("\t/a/main.go:12 +0x1d", "/a/main.go", 12, None),
            ("src/a.ts(3,5): error TS2322: no", "src/a.ts", 3, None),
            ("thread 'main' panicked at src/main.rs:5:9:", "src/main.rs", 5, None),
            ("             at ./src/main.rs:5:9", "./src/main.rs", 5, None),
            ("  --> src/lib.rs:8:1", "src/lib.rs", 8, None),
            ("    at foo (file:///D:/a/b.mjs:3:4)", "D:/a/b.mjs", 3, Some("foo")),
            ("    at async foo (file:///home/a/b.mjs:3:4)", "/home/a/b.mjs", 3, Some("foo")),
            ("    at new Foo (/a/b.js:3:4)", "/a/b.js", 3, Some("new Foo")),
            (r"    at Object.<anonymous> (D:\a\(b)\c.js:3:4)", r"D:\a\(b)\c.js", 3, Some("Object.<anonymous>")),
            ("    at D:/a/b.js:3:4", "D:/a/b.js", 3, None),
        ] {
            let frame = ParsedTraceFrame { raw_path: path.into(), line, symbol: symbol.map(str::to_owned) };
            assert_eq!(extract_trace_frames(text), [frame], "{text}");
        }
        for text in ["    at node:internal/modules/run_main:170:5", "12:30:45 started", "panicked at noon"] {
            assert_eq!(extract_trace_frames(text), [], "{text}");
        }
    }
}
