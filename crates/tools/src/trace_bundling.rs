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
use serde_json::{Map, Value};

use crate::exec::combine_streams;
use crate::files::{compute_blake3, resolve_workspace_path};
use crate::output_summary::{strip_ansi, MAX_FAILURE_SNIPPET_CHARS};

pub const DEFAULT_TRACE_MAX_FRAMES: usize = 5;
pub const DEFAULT_TRACE_CONTEXT_RADIUS: usize = 3;
pub const DEFAULT_TRACE_MAX_TOTAL_LINES: usize = 40;
pub const DEFAULT_TRACE_MAX_TOTAL_BYTES: usize = 4096;
pub const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceBundleOptions {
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
pub struct TraceFrameSnippet {
    pub path: String,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub rev_short: String,
    pub blake3: String,
    pub start_line: usize,
    pub end_line: usize,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceBundle {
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
pub struct ParsedTraceFrame {
    pub raw_path: String,
    pub line: usize,
    pub symbol: Option<String>,
}

fn py_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\s*File "([^"]+)", line (\d+)(?:, in (\S+))?"#).expect("valid regex")
    })
}

fn pytest_or_file_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^((?:[A-Za-z]:)?[^\s:*?"<>|]+?\.(?:py|rs|js|ts|mjs|cjs|jsx|tsx|go|java)):(\d+)(?::\d+)?(?::\s*in\s+(\S+)|:)"#,
        )
        .expect("valid regex")
    })
}

fn rust_trace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\s*(?:at|-->)\s+((?:[A-Za-z]:)?[^\s:*?"<>|]+):(\d+)(?::\d+)?$"#)
            .expect("valid regex")
    })
}

fn js_stack_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^\s*at\s+(?:([^\s(]+)\s+\()?((?:[A-Za-z]:)?[^\s():*?"<>|]+):(\d+)(?::\d+)?\)?$"#,
        )
        .expect("valid regex")
    })
}

pub fn extract_trace_frames(output: &str) -> Vec<ParsedTraceFrame> {
    let clean = strip_ansi(output);
    let mut frames = Vec::new();
    let mut seen = HashSet::new();

    for raw_line in clean.lines() {
        let trimmed = raw_line.trim_end();
        let parsed = if let Some(caps) = py_file_re().captures(trimmed) {
            Some((
                caps[1].to_owned(),
                caps[2].parse::<usize>().ok(),
                caps.get(3).map(|m| m.as_str().to_owned()),
            ))
        } else if let Some(caps) = pytest_or_file_line_re().captures(trimmed) {
            Some((
                caps[1].to_owned(),
                caps[2].parse::<usize>().ok(),
                caps.get(3).map(|m| m.as_str().to_owned()),
            ))
        } else if let Some(caps) = rust_trace_re().captures(trimmed) {
            Some((caps[1].to_owned(), caps[2].parse::<usize>().ok(), None))
        } else if let Some(caps) = js_stack_re().captures(trimmed) {
            Some((
                caps[2].to_owned(),
                caps[3].parse::<usize>().ok(),
                caps.get(1).map(|m| m.as_str().to_owned()),
            ))
        } else {
            None
        };

        if let Some((raw_path, Some(line), symbol)) = parsed {
            if line == 0 {
                continue;
            }
            let key = (raw_path.clone(), line);
            if seen.insert(key) {
                frames.push(ParsedTraceFrame {
                    raw_path,
                    line,
                    symbol,
                });
            }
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

pub fn build_trace_bundle(
    workspace_root: &Path,
    output: &str,
    evidence_ref: Option<BlobRef>,
    opts: &TraceBundleOptions,
) -> Option<TraceBundle> {
    bundle_frames(workspace_root, extract_trace_frames(output), evidence_ref, opts)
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

        if frames.len() >= opts.max_frames
            || total_lines >= opts.max_total_lines
            || total_bytes >= opts.max_total_bytes
        {
            truncated = true;
            break;
        }

        let Ok(raw_bytes) = fs::read(&resolved.abs) else {
            continue;
        };
        let (blake3, rev_short) = compute_blake3(&raw_bytes);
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
            let clamped: String = if raw_src.chars().count() > MAX_FAILURE_SNIPPET_CHARS {
                let mut s: String = raw_src.chars().take(MAX_FAILURE_SNIPPET_CHARS).collect();
                s.push('…');
                s
            } else {
                raw_src.to_owned()
            };
            let formatted = format!("{line_no}: {clamped}");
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
            blake3,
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

pub fn project_trace_bundle<'a>(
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
            let combined = match (
                raw.get("stdout").and_then(Value::as_str),
                raw.get("stderr").and_then(Value::as_str),
            ) {
                (Some(out), Some(err)) => combine_streams(out, err),
                _ => raw
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            let ev_ref = raw
                .get("output_ref")
                .and_then(|v| BlobRef::deserialize(v).ok());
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
                    let line = item.get("line").and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0);
                    if let (Some(path), Some(line)) = (path, line) {
                        frames.push(ParsedTraceFrame {
                            raw_path: path.to_owned(),
                            line,
                            symbol: None,
                        });
                    } else if let Some(msg) = item.get("message").and_then(Value::as_str) {
                        // Older receipts carried unstructured trace text here.
                        frames.extend(extract_trace_frames(msg));
                    }
                }
            }
            let ev_ref = raw
                .get("evidence_ref")
                .or_else(|| raw.get("output_ref"))
                .and_then(|v| BlobRef::deserialize(v).ok());
            (frames, ev_ref)
        }
        _ => return base,
    };

    let Some(bundle) = bundle_frames(root, frames, evidence_ref, &TraceBundleOptions::default())
    else {
        return base;
    };
    let Ok(bundle_val) = serde_json::to_value(bundle) else {
        return base;
    };

    let mut obj: Map<String, Value> = match base {
        Cow::Borrowed(v) => v.as_object().cloned().unwrap_or_default(),
        Cow::Owned(Value::Object(map)) => map,
        Cow::Owned(other) => {
            let mut map = Map::new();
            map.insert("value".to_owned(), other);
            map
        }
    };
    obj.insert("trace_bundle".to_owned(), bundle_val);
    Cow::Owned(Value::Object(obj))
}
