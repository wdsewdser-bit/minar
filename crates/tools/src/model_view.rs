//! Loss-checked projection for classic tool results, not for gateway or audit consumers.

use std::borrow::Cow;
use std::path::Path;

use harness_types::{BlobRef, HarnessFeatures};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::exec::combine_streams;
use crate::output_summary::{append_bash_output_summary, project_bash_output_summary};
use crate::receipt_facts::project_receipt_facts_for_tool;
use crate::trace_bundling::project_trace_bundle;

/// Drop duplicate text only when the value proves it is safe. Borrow the exact
/// original on an unrecognized tool, unexpected shape or incomplete result.
pub fn project_tool_result<'a>(tool_name: &str, raw_value: &'a Value) -> Cow<'a, Value> {
    if matches!(tool_name, "evidence_slice" | "h.evidence_slice") {
        return Cow::Borrowed(raw_value);
    }
    let Some(raw) = raw_value.as_object() else {
        return Cow::Borrowed(raw_value);
    };
    let omit: &[&str] = match tool_name {
        "read" | "h.read" if read_body_matches(raw) == Some(()) => &["content"],
        "bash" | "h.bash" if bash_output_matches(raw) == Some(()) => &["stdout", "stderr"],
        _ => return Cow::Borrowed(raw_value),
    };
    Cow::Owned(Value::Object(
        raw.iter()
            .filter(|(key, _)| !omit.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

/// Apply P0a deduplication first, then (only when features.pytest_summary is enabled)
/// append P1b post-execution structured summary projection for bash/h.bash results.
pub fn project_tool_result_with_features<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    features: &HarnessFeatures,
) -> Cow<'a, Value> {
    project_tool_result_with_context(tool_name, raw_value, features, None)
}

/// Apply P0a deduplication, optional P1b pytest/compiler summary, and optional
/// P3 7.2 trace-bundled source context (only when features.trace_bundling is enabled).
pub fn project_tool_result_with_context<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    features: &HarnessFeatures,
    workspace_root: Option<&Path>,
) -> Cow<'a, Value> {
    if matches!(tool_name, "evidence_slice" | "h.evidence_slice") {
        return Cow::Borrowed(raw_value);
    }
    let base = project_tool_result(tool_name, raw_value);
    let after_hint = strip_unreachable_evidence_hint(tool_name, features, base);
    let after_fold = if features.failed_bash_fold {
        fold_failed_bash_streams(tool_name, raw_value, after_hint)
    } else {
        after_hint
    };
    let after_summary = if features.pytest_summary {
        project_bash_output_summary(tool_name, raw_value, after_fold)
    } else {
        after_fold
    };
    let after_bundle = if features.trace_bundling {
        project_trace_bundle(tool_name, raw_value, after_summary, workspace_root)
    } else {
        after_summary
    };
    if !features.receipt_facts {
        return after_bundle;
    }
    project_receipt_facts_for_tool(tool_name, raw_value, after_bundle, workspace_root)
}

/// JS 宿主视图投影：只追加结构化辅助字段（pytest_summary / trace_bundling / receipt_facts），
/// 绝不删除或改写 stdout/stderr/error_context/content 等原字段（双视图硬约束）。
pub fn project_tool_result_js_additive<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    features: &HarnessFeatures,
    workspace_root: Option<&Path>,
) -> Cow<'a, Value> {
    if matches!(tool_name, "evidence_slice" | "h.evidence_slice") {
        return Cow::Borrowed(raw_value);
    }
    let after_summary = if features.pytest_summary {
        append_bash_output_summary(tool_name, raw_value, Cow::Borrowed(raw_value))
    } else {
        Cow::Borrowed(raw_value)
    };
    let after_bundle = if features.trace_bundling {
        project_trace_bundle(tool_name, raw_value, after_summary, workspace_root)
    } else {
        after_summary
    };
    if !features.receipt_facts {
        return after_bundle;
    }
    project_receipt_facts_for_tool(tool_name, raw_value, after_bundle, workspace_root)
}

fn is_foldable_failed_bash_obj(obj: &Map<String, Value>) -> bool {
    let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "failed" | "timed_out" | "cancelled") {
        return false;
    }
    let has_handle = obj
        .get("evidence_handle")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_blob = obj
        .get("output_ref")
        .and_then(|v| v.get("blake3"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_handle || !has_blob {
        return false;
    }
    obj.contains_key("stdout") || obj.contains_key("stderr")
}

/// 模型视图出口：在 failed_bash_fold 开启时，递归折叠 run_code 返回值中的失败 bash stdout/stderr。
/// 仅在存在可用 evidence_handle 与 output_ref.blake3 时折叠，否则 fail-open 保留原文。
pub fn fold_failed_bash_in_run_code_value(val: &mut Value) -> bool {
    match val {
        Value::Array(arr) => {
            let mut changed = false;
            for item in arr {
                if fold_failed_bash_in_run_code_value(item) {
                    changed = true;
                }
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            if is_foldable_failed_bash_obj(map) {
                map.remove("stdout");
                map.remove("stderr");
                changed = true;
            }
            for (_, v) in map.iter_mut() {
                if fold_failed_bash_in_run_code_value(v) {
                    changed = true;
                }
            }
            changed
        }
        _ => false,
    }
}

/// 模型视图出口：在 failed_bash_fold 开启时，折叠 run_code logs 中序列化了失败 bash 对象的 JSON 字符串。
pub fn fold_failed_bash_in_run_code_logs(logs: &[String]) -> Vec<String> {
    logs.iter()
        .map(|line| {
            let trimmed = line.trim();
            if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
                return line.clone();
            }
            if let Ok(mut parsed) = serde_json::from_str::<Value>(trimmed) {
                if fold_failed_bash_in_run_code_value(&mut parsed) {
                    if let Ok(folded) = serde_json::to_string(&parsed) {
                        return folded;
                    }
                }
            }
            line.clone()
        })
        .collect()
}

fn strip_unreachable_evidence_hint<'a>(
    tool_name: &str,
    features: &HarnessFeatures,
    current: Cow<'a, Value>,
) -> Cow<'a, Value> {
    if tool_name != "bash" {
        return current;
    }
    let evidence_slice_reachable = features.failed_bash_fold
        || features.tool_surface_mode != harness_types::ToolSurfaceMode::ClassicTools;
    if evidence_slice_reachable {
        return current;
    }
    let Some(obj) = current.as_object() else {
        return current;
    };
    if !obj.contains_key("evidence_hint") {
        return current;
    }
    let mut owned = current.into_owned();
    if let Some(m) = owned.as_object_mut() {
        m.remove("evidence_hint");
    }
    Cow::Owned(owned)
}

fn fold_failed_bash_streams<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    current: Cow<'a, Value>,
) -> Cow<'a, Value> {
    if !matches!(tool_name, "bash" | "h.bash") {
        return current;
    }
    let Some(raw) = raw_value.as_object() else {
        return current;
    };
    let status = raw.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "failed" | "timed_out" | "cancelled") {
        return current;
    }
    let has_handle = raw
        .get("evidence_handle")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_blob = raw
        .get("output_ref")
        .and_then(|v| v.get("blake3"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_handle || !has_blob {
        return current;
    }
    let Some(cur_obj) = current.as_object() else {
        return current;
    };
    if !cur_obj.contains_key("stdout") && !cur_obj.contains_key("stderr") {
        return current;
    }
    let mut owned = current.into_owned();
    if let Some(obj) = owned.as_object_mut() {
        obj.remove("stdout");
        obj.remove("stderr");
    }
    Cow::Owned(owned)
}

fn read_body_matches(raw: &Map<String, Value>) -> Option<()> {
    let content = raw.get("content")?.as_str()?;
    let numbered = raw.get("numbered_content")?.as_str()?;
    let start = raw.get("start_line")?.as_u64()?;
    let end = raw.get("end_line")?.as_u64()?;
    // Ordinary read slices the same lines for both fields. Outline and empty
    // reads have no duplicated body. Normalize LF/CRLF, but keep a bare final CR.
    if content.is_empty() || numbered.is_empty() || start == 0 {
        return None;
    }
    let count = end.checked_sub(start)?.checked_add(1)?;
    let mut numbered_lines = numbered.split('\n');
    let mut seen = 0;
    for line in content.split_inclusive('\n') {
        let (number, body) = numbered_lines.next()?.split_once(": ")?;
        let line = line
            .strip_suffix('\n')
            .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
        if number != start.checked_add(seen)?.to_string() || body != line {
            return None;
        }
        seen += 1;
    }
    (seen == count && numbered_lines.next().is_none()).then_some(())
}

fn bash_output_matches(raw: &Map<String, Value>) -> Option<()> {
    if raw.get("status")?.as_str()? != "succeeded"
        || raw.get("exit_code")?.as_i64()? != 0
        || [
            "compressed",
            "timed_out",
            "cancelled",
            "stdout_truncated",
            "stderr_truncated",
            "stdout_lossy",
            "stderr_lossy",
            "cleanup_incomplete",
        ]
        .iter()
        .any(|&flag| raw.get(flag).and_then(Value::as_bool) != Some(false))
    {
        return None;
    }
    let reference = BlobRef::deserialize(raw.get("output_ref")?).ok()?;
    let combined = combine_streams(raw.get("stdout")?.as_str()?, raw.get("stderr")?.as_str()?);
    if combined.is_empty()
        || reference != BlobRef::from_bytes(combined.as_bytes(), "text/plain; charset=utf-8")
    {
        return None;
    }
    // exec adds warnings after the uncompressed combined text. Check the
    // exact suffix, not substring membership (which can hide missing lines).
    let mut suffix = raw.get("output")?.as_str()?.strip_prefix(&combined)?;
    if let Some(warnings) = raw.get("warnings") {
        for warning in warnings.as_array()? {
            suffix = suffix
                .strip_prefix("\n[warning: ")?
                .strip_prefix(warning.as_str()?)?
                .strip_prefix(']')?;
        }
    }
    suffix.is_empty().then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read_fixture() -> Value {
        json!({"path":"sample.rs", "start_line":3, "end_line":6, "total_lines":8,
            "content":"first\r\n\r\n  中文: value\nlast", "rev_short":"12345678",
            "numbered_content":"3: first\n4: \n5:   中文: value\n6: last"})
    }

    fn bash_fixture() -> Value {
        json!({"job_id":"test", "status":"succeeded", "exit_code":0, "compressed":false,
            "timed_out":false,"cancelled":false,"stdout_truncated":false,"stderr_truncated":false,
            "stdout_lossy":false,"stderr_lossy":false,"cleanup_incomplete":false,
            "stdout":"build complete\r\n", "stderr":"lint notice\n", "output":"build complete\nlint notice",
            "output_ref":BlobRef::from_bytes(b"build complete\nlint notice", "text/plain; charset=utf-8")})
    }

    fn assert_passthrough(name: &str, raw: &Value) {
        assert!(
            matches!(project_tool_result(name, raw), Cow::Borrowed(value) if std::ptr::eq(value, raw))
        );
    }

    #[test]
    fn read_deduplicates_only_matching_numbered_lines() {
        let raw = read_fixture();
        let mut expected = raw.clone();
        expected.as_object_mut().unwrap().remove("content");
        for name in ["read", "h.read"] {
            assert_eq!(project_tool_result(name, &raw).as_ref(), &expected);
        }
        assert!(raw["content"].is_string());
        let mut final_newline = raw;
        final_newline["content"] = json!("first\r\n\r\n  中文: value\nlast\n");
        assert_eq!(
            project_tool_result("read", &final_newline).as_ref(),
            &expected
        );
    }

    #[test]
    fn read_keeps_outline_empty_or_disagreeing_body() {
        let mut raw = read_fixture();
        for content in [
            "",
            "first\n\n  中文: value\nlast\r",
            "first\n\n  中文: value\nLAST",
        ] {
            raw["content"] = json!(content);
            assert_passthrough("read", &raw);
        }
        for numbered in [
            json!(""),
            json!("3: first\n4: \n5:   中文: value"),
            json!(42),
        ] {
            let mut raw = read_fixture();
            raw["numbered_content"] = numbered;
            assert_passthrough("read", &raw);
        }
    }

    #[test]
    fn bash_deduplicates_complete_unfolded_output_even_with_warnings() {
        let mut raw = bash_fixture();
        for warnings in [false, true] {
            if warnings {
                raw["warnings"] = json!(["one", "two"]);
                raw["output"] =
                    json!("build complete\nlint notice\n[warning: one]\n[warning: two]");
            }
            let mut expected = raw.clone();
            expected.as_object_mut().unwrap().remove("stdout");
            expected.as_object_mut().unwrap().remove("stderr");
            for name in ["bash", "h.bash"] {
                assert_eq!(project_tool_result(name, &raw).as_ref(), &expected);
            }
        }
    }

    #[test]
    fn bash_keeps_folded_failed_timed_out_and_cancelled_results() {
        let mut raw = bash_fixture();
        raw["compressed"] = json!(true);
        assert_passthrough("bash", &raw);
        for status in ["failed", "timed_out", "cancelled"] {
            let mut raw = bash_fixture();
            raw["status"] = json!(status);
            assert_passthrough("bash", &raw);
        }
    }

    #[test]
    fn projection_fails_open_on_loss_unknown_or_malformed_evidence() {
        for flag in [
            "stdout_truncated",
            "stderr_truncated",
            "stdout_lossy",
            "stderr_lossy",
            "cleanup_incomplete",
            "timed_out",
            "cancelled",
        ] {
            let mut raw = bash_fixture();
            raw[flag] = json!(true);
            assert_passthrough("bash", &raw);
        }
        for field in [
            "output_ref",
            "stdout",
            "stderr",
            "compressed",
            "stdout_lossy",
        ] {
            let mut raw = bash_fixture();
            raw.as_object_mut().unwrap().remove(field);
            assert_passthrough("bash", &raw);
        }
        for (field, value) in [
            ("output", json!("build complete")),
            ("output", json!("build complete\nlint notice extra")),
            ("output_ref", json!({})),
            (
                "output_ref",
                json!(BlobRef::from_bytes(b"other", "text/plain; charset=utf-8")),
            ),
            ("status", json!("unknown")),
            ("warnings", json!(["missing notice"])),
        ] {
            let mut raw = bash_fixture();
            raw[field] = value;
            assert_passthrough("bash", &raw);
        }
        assert_passthrough("read", &json!({"error":"gone"}));
        assert_passthrough("read", &json!("raw text"));
        assert_passthrough("run_code", &read_fixture());
    }
}
