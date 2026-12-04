use harness_types::ToolResultDisplay;
use serde_json::Value;

const MAX_DISPLAY_BODY_CHARS: usize = 16_000;

fn normalize_lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("\n…（输出已截断）");
            break;
        }
        out.push(ch);
    }
    out
}

fn first_line_preview(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut chars = line.chars();
    let preview: String = chars.by_ref().take(90).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

fn infer_language(path: &str) -> &'static str {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => "rust",
        Some("ts" | "tsx" | "mts" | "cts") => "typescript",
        Some("js" | "jsx" | "mjs" | "cjs") => "javascript",
        Some("json") => "json",
        Some("md" | "mdx") => "markdown",
        Some("toml") => "toml",
        Some("yaml" | "yml") => "yaml",
        Some("css" | "scss") => "css",
        Some("html" | "htm") => "html",
        Some("py") => "python",
        Some("sh" | "bash" | "zsh") => "shell",
        Some("ps1") => "powershell",
        Some("sql") => "sql",
        Some("go") => "go",
        Some("c" | "h") => "c",
        Some("cpp" | "cc" | "cxx" | "hpp") => "cpp",
        _ => "text",
    }
}

fn canonical_tool_name(name: &str) -> &str {
    name.strip_prefix("h.").unwrap_or(name)
}

fn build_read_display(obj: &serde_json::Map<String, Value>) -> Option<ToolResultDisplay> {
    let body_raw = obj
        .get("numbered_content")
        .and_then(Value::as_str)
        .or_else(|| obj.get("content").and_then(Value::as_str))?;
    let path = obj
        .get("path")
        .or_else(|| obj.get("file"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let start_line = obj.get("start_line").and_then(Value::as_u64);
    let end_line = obj.get("end_line").and_then(Value::as_u64);
    let line_part = match (start_line, end_line) {
        (Some(a), Some(b)) => format!("第 {a}–{b} 行"),
        (Some(a), None) => format!("第 {a}–? 行"),
        (None, Some(b)) => format!("第 1–{b} 行"),
        (None, None) => String::new(),
    };
    let summary = [path, line_part.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let body = truncate_chars(&normalize_lines(body_raw), MAX_DISPLAY_BODY_CHARS);
    let summary = if summary.is_empty() {
        first_line_preview(&body)
    } else {
        summary
    };
    let kind = if path.is_empty() {
        "text"
    } else {
        infer_language(path)
    };
    Some(ToolResultDisplay {
        summary,
        body,
        kind: kind.to_owned(),
    })
}

fn build_bash_display(obj: &serde_json::Map<String, Value>) -> ToolResultDisplay {
    let timed_out = obj.get("timed_out").and_then(Value::as_bool).unwrap_or(false);
    let cancelled = obj.get("cancelled").and_then(Value::as_bool).unwrap_or(false);
    let exit_code = obj.get("exit_code").and_then(Value::as_i64);
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    let summary = if timed_out {
        "执行超时".to_owned()
    } else if cancelled {
        "已取消".to_owned()
    } else if let Some(code) = exit_code {
        format!("退出码 {code}")
    } else if !status.is_empty() {
        status.to_owned()
    } else {
        "命令输出".to_owned()
    };

    // The provider-facing output can be compressed; keep captured diagnostics in the card.
    let stdout = obj.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = obj.get("stderr").and_then(Value::as_str).unwrap_or("");
    let output = obj.get("output").and_then(Value::as_str).unwrap_or("");
    let mut raw_body = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => {
            let separator = if stdout.ends_with('\n') { "" } else { "\n" };
            format!("{stdout}{separator}{stderr}")
        }
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (true, true) if !output.is_empty() => output.to_owned(),
        (true, true) => "(无输出)".to_owned(),
    };
    if let Some(warnings) = obj.get("warnings").and_then(Value::as_array) {
        for warning in warnings.iter().filter_map(Value::as_str) {
            if !raw_body.ends_with('\n') {
                raw_body.push('\n');
            }
            raw_body.push_str(warning);
        }
    }
    ToolResultDisplay {
        summary,
        body: truncate_chars(&normalize_lines(&raw_body), MAX_DISPLAY_BODY_CHARS),
        kind: "bash".to_owned(),
    }
}

fn build_grep_display(obj: &serde_json::Map<String, Value>) -> ToolResultDisplay {
    let matches = obj
        .get("matches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total_matches = obj
        .get("returned_count")
        .or_else(|| obj.get("total_matches"))
        .and_then(Value::as_u64)
        .unwrap_or(matches.len() as u64);
    let truncated = obj.get("truncated").and_then(Value::as_bool).unwrap_or(false);
    let mut summary = if total_matches == 0 {
        "未命中".to_owned()
    } else if truncated {
        format!("命中 {total_matches} 处（已截断）")
    } else {
        format!("命中 {total_matches} 处")
    };

    let skipped = obj.get("skipped").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    if !skipped.is_empty() {
        summary.push_str(&format!("（跳过 {} 个文件）", skipped.len()));
    }
    let mut sections = Vec::with_capacity(matches.len() + skipped.len());
    for file in skipped {
        let path = file["path"].as_str().unwrap_or("");
        let reason = file["reason"].as_str().unwrap_or("");
        sections.push(format!("跳过 {path}: {reason}"));
    }
    for m in matches {
        let path = m.get("path").and_then(Value::as_str).unwrap_or("");
        let line = m.get("line").and_then(Value::as_u64);
        let text = normalize_lines(m.get("text").and_then(Value::as_str).unwrap_or(""));
        let mut lines = Vec::new();
        if let Some(ln) = line {
            if !path.is_empty() {
                lines.push(format!("{path}:{ln}"));
            }
            if let Some(before) = m.get("before").and_then(Value::as_array) {
                for ctx in before {
                    if let (Some(cln), Some(ctext)) = (
                        ctx.get("line").and_then(Value::as_u64),
                        ctx.get("text").and_then(Value::as_str),
                    ) {
                        lines.push(format!("  {cln}: {}", normalize_lines(ctext).trim_end_matches('\n')));
                    }
                }
            }
            lines.push(format!("> {ln}: {}", text.trim_end_matches('\n')));
            if let Some(after) = m.get("after").and_then(Value::as_array) {
                for ctx in after {
                    if let (Some(cln), Some(ctext)) = (
                        ctx.get("line").and_then(Value::as_u64),
                        ctx.get("text").and_then(Value::as_str),
                    ) {
                        lines.push(format!("  {cln}: {}", normalize_lines(ctext).trim_end_matches('\n')));
                    }
                }
            }
        } else if !text.is_empty() {
            lines.push(text);
        }
        if !lines.is_empty() {
            sections.push(lines.join("\n"));
        }
    }
    let body = if sections.is_empty() {
        "(无匹配结果)".to_owned()
    } else {
        truncate_chars(&sections.join("\n\n"), MAX_DISPLAY_BODY_CHARS)
    };
    ToolResultDisplay {
        summary,
        body,
        kind: "grep".to_owned(),
    }
}

/// 从结构化工具返回值构造前端展示载荷（去掉哈希与转义，保留行号和摘要）。
/// Build a server-formatted ToolResultDisplay from a structured tool output value.
pub(crate) fn build_tool_display(name: &str, value: &Value) -> ToolResultDisplay {
    let tool = canonical_tool_name(name);
    if let Some(obj) = value.as_object() {
        match tool {
            "read" => {
                if let Some(d) = build_read_display(obj) {
                    return d;
                }
            }
            "bash" => return build_bash_display(obj),
            "grep" => return build_grep_display(obj),
            _ => {}
        }
        if let Some(d) = build_read_display(obj) {
            return d;
        }
    }
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return build_tool_display(name, &parsed);
            }
        }
        let body = truncate_chars(&normalize_lines(s), MAX_DISPLAY_BODY_CHARS);
        let summary = first_line_preview(&body);
        return ToolResultDisplay {
            summary: if summary.is_empty() {
                "完成".to_owned()
            } else {
                summary
            },
            body,
            kind: "text".to_owned(),
        };
    }
    let pretty = serde_json::to_string_pretty(value)
        .map(|s| normalize_lines(&s))
        .unwrap_or_else(|_| normalize_lines(&value.to_string()));
    let body = truncate_chars(&pretty, MAX_DISPLAY_BODY_CHARS);
    let summary = first_line_preview(&body);
    ToolResultDisplay {
        summary: if summary.is_empty() {
            "完成".to_owned()
        } else {
            summary
        },
        body,
        kind: "json".to_owned(),
    }
}

/// 从错误文本构造展示载荷 / Build a ToolResultDisplay for a failed tool call.
pub(crate) fn build_tool_error_display(_name: &str, err: &str) -> ToolResultDisplay {
    let body = truncate_chars(&normalize_lines(err), MAX_DISPLAY_BODY_CHARS);
    let summary = first_line_preview(&body);
    ToolResultDisplay {
        summary: if summary.is_empty() {
            "执行失败".to_owned()
        } else {
            summary
        },
        body,
        kind: "text".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_display_keeps_line_numbers_and_strips_blake3_and_crlf() {
        let val = json!({
            "path": "src/rpc.rs",
            "rev_short": "e37b205c",
            "blake3": "e37b205cd5c8fcc23680cd69ece070aec84a9783f2ff5e8083017ad8680f15fc",
            "bytes": 27488,
            "total_lines": 100,
            "start_line": 1,
            "end_line": 2,
            "content": "a\r\nb",
            "numbered_content": "1: a\r\n2: b"
        });
        let d = build_tool_display("read", &val);
        assert_eq!(d.summary, "src/rpc.rs · 第 1–2 行");
        assert_eq!(d.body, "1: a\n2: b");
        assert_eq!(d.kind, "rust");
        assert!(!d.body.contains("blake3"));
        assert!(!d.body.contains("e37b205c"));
        assert!(!d.body.contains("\r\n"));
    }

    #[test]
    fn bash_display_strips_job_id_and_escapes() {
        let val = json!({
            "job_id": "job-1",
            "status": "succeeded",
            "exit_code": 0,
            "timed_out": false,
            "cancelled": false,
            "compressed": false,
            "stdout": "line1\r\nline2\r\n",
            "stderr": "",
            "output": "line1\r\nline2\r\n"
        });
        let d = build_tool_display("bash", &val);
        assert_eq!(d.summary, "退出码 0");
        assert_eq!(d.body, "line1\nline2\n");
        assert_eq!(d.kind, "bash");
        assert!(!d.body.contains("job-1"));
    }

    #[test]
    fn failed_bash_display_keeps_captured_diagnostics_and_warnings() {
        let val = json!({
            "status": "failed", "exit_code": 1,
            "stdout": "before\r\n", "stderr": "failed\r\n", "output": "compressed",
            "warnings": ["output capture truncated"]
        });
        let d = build_tool_display("bash", &val);
        assert_eq!(d.summary, "退出码 1");
        assert_eq!(d.body, "before\nfailed\noutput capture truncated");
    }

    #[test]
    fn grep_display_keeps_line_numbers_and_strips_rev_short() {
        let val = json!({
            "matches": [{
                "path": "src/scheduler.rs",
                "line": 480,
                "rev_short": "9a68979c",
                "text": "pub fn settle_timeout_window() {}\r\n",
                "before": [{"line": 479, "text": "// comment"}],
                "after": [{"line": 481, "text": "pub fn helper_481() {}"}]
            }],
            "returned_count": 1,
            "truncated": false
        });
        let d = build_tool_display("grep", &val);
        assert_eq!(d.summary, "命中 1 处");
        assert_eq!(d.kind, "grep");
        assert!(d.body.contains("src/scheduler.rs:480"));
        assert!(d.body.contains("  479: // comment"));
        assert!(d.body.contains("> 480: pub fn settle_timeout_window() {}"));
        assert!(d.body.contains("  481: pub fn helper_481() {}"));
        assert!(!d.body.contains("9a68979c"));
        assert!(!d.body.contains("\r\n"));
    }
}