//! What the model reads of a finished script: changes, logs, errors, and the cap on all of it.

use super::*;

/// applied_changes 的模型视图：去掉 unified_diff 全文和 blake3（模型刚写过这些改动，回显全文是重复上下文），
/// 只留路径、操作、版本与改动行范围；界面/事件仍用完整结构。
/// Model view of applied_changes: drop the full unified_diff and blake3 hashes, keep path/op/revs and hunk ranges.
pub(in crate::runtime_bridge) fn model_view_applied_changes(
    changes: &[harness_tools::FileMutationResult],
    compact: bool,
) -> Value {
    Value::Array(
        changes
            .iter()
            .map(|c| {
                // 内容未变时显式标出，免得模型把"执行成功"当成"改到了"。
                // Flag no-op mutations so the model cannot mistake success for an actual change.
                if compact {
                    let mut ack =
                        harness_tools::compact_file_mutation_ack(&c.path, Some(&c.after_rev_short), &c.unified_diff);
                    if c.is_unchanged() {
                        ack["unchanged"] = json!(true);
                    }
                    return ack;
                }
                let (mut added, mut removed) = (0usize, 0usize);
                let mut hunks: Vec<String> = Vec::new();
                for line in c.unified_diff.lines() {
                    if let Some(rest) = line.strip_prefix("@@") {
                        if let Some(end) = rest.find("@@") {
                            hunks.push(rest[..end].trim().to_owned());
                        }
                    } else if line.starts_with('+') && !line.starts_with("+++") {
                        added += 1;
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        removed += 1;
                    }
                }
                let mut o = serde_json::Map::new();
                o.insert("change_id".to_owned(), json!(c.change_id));
                o.insert("path".to_owned(), json!(c.path));
                o.insert("operation".to_owned(), json!(c.operation));
                if let Some(b) = &c.before_rev_short {
                    o.insert("before_rev_short".to_owned(), json!(b));
                }
                o.insert("after_rev_short".to_owned(), json!(c.after_rev_short));
                o.insert("lines_added".to_owned(), json!(added));
                o.insert("lines_removed".to_owned(), json!(removed));
                if !hunks.is_empty() {
                    o.insert("hunks".to_owned(), json!(hunks));
                }
                if c.is_unchanged() {
                    o.insert("unchanged".to_owned(), json!(true));
                }
                Value::Object(o)
            })
            .collect(),
    )
}

/// Optional model-only log projection; audit still sees the original logs.
pub(in crate::runtime_bridge) fn model_view_run_code_logs<'a>(
    logs: &'a [String],
    features: &HarnessFeatures,
    logs_truncated: Option<bool>,
    dropped_log_calls: Option<u64>,
    dropped_error_calls: Option<u64>,
) -> std::borrow::Cow<'a, [String]> {
    harness_tools::project_run_code_logs_for_model(
        logs,
        logs_truncated,
        dropped_log_calls,
        dropped_error_calls,
        features.object_object_hint,
    )
}

/// Audit/UI-only: record runner log drops on the tool.state payload (absent when nothing was dropped).
pub(in crate::runtime_bridge) fn annotate_log_truncation(
    payload: &mut Value,
    logs_truncated: Option<bool>,
    dropped_log_calls: Option<u64>,
    dropped_error_calls: Option<u64>,
) {
    if logs_truncated != Some(true) {
        return;
    }
    payload["logs_truncated"] = json!(true);
    payload["dropped_log_calls"] = json!(dropped_log_calls.unwrap_or(0));
    payload["dropped_error_calls"] = json!(dropped_error_calls.unwrap_or(0));
}

pub(in crate::runtime_bridge) fn format_run_code_failure_json(
    err: &RunCodeErrorInfo,
    logs: &[String],
    batch: Option<(&BatchReport, &HSummary)>,
    compact_edit_ack: bool,
) -> String {
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("code".to_owned(), json!(err.code));
    err_obj.insert("message".to_owned(), json!(err.message));
    if let Some(detail) = &err.detail {
        if !detail.is_null() {
            err_obj.insert("detail".to_owned(), detail.clone());
        }
    }
    if let Some(stack) = &err.stack {
        err_obj.insert("stack".to_owned(), json!(stack));
    }

    let mut out_obj = serde_json::Map::new();
    out_obj.insert("ok".to_owned(), Value::Bool(false));
    out_obj.insert("error".to_owned(), Value::Object(err_obj));
    if !logs.is_empty() {
        out_obj.insert("logs".to_owned(), json!(logs));
    }
    if let Some((report, summary)) = batch {
        summary.attach_receipt(&mut out_obj);
        if !report.changes.is_empty() {
            out_obj.insert("applied_changes".to_owned(), model_view_applied_changes(&report.changes, compact_edit_ack));
            out_obj.insert("applied_writes_retained".to_owned(), Value::Bool(true));
            let applied = report.changes.iter().filter(|c| !c.is_unchanged()).count();
            out_obj.insert(
                "note".to_owned(),
                json!(format!(
                    "{applied} write(s) changed files; {} left content unchanged. No automatic rollback.",
                    report.changes.len() - applied
                )),
            );
        }
        if let Some(pf) = &report.preflight {
            out_obj.insert("preflight".to_owned(), json!(pf));
        }
        if !report.diagnostics.is_empty() {
            out_obj.insert("diagnostics".to_owned(), json!(report.diagnostics));
        }
        if let Some(rej) = report.rejection_code {
            if rej == harness_types::RejectionCode::PreflightFailedNoSquash {
                out_obj.insert("rejection_code".to_owned(), json!(rej.code_name()));
            }
        }
    }
    dedup_preflight_diagnostics(&mut out_obj);
    serde_json::to_string(&Value::Object(out_obj)).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "error": { "code": err.code, "message": err.message }
        })
        .to_string()
    })
}

/// Preserve the top-level diagnostics consumed by clients. Keep distinct
/// preflight diagnostics and every other field (including squash status).
pub(in crate::runtime_bridge) fn dedup_preflight_diagnostics(obj: &mut serde_json::Map<String, Value>) {
    // A skipped status is already explicit. Keep actionable diagnostics and the raw event.
    if obj.get("preflight").and_then(|p| p.get("status")).and_then(Value::as_str) == Some("skipped") {
        for key in ["diagnostics", "preflight"] {
            let Some(value) = obj.get_mut(key) else {
                continue;
            };
            let diagnostics = if key == "preflight" { value.get_mut("diagnostics") } else { Some(value) };
            if let Some(items) = diagnostics.and_then(Value::as_array_mut) {
                items.retain(|d| !d["message"].as_str().is_some_and(|m| m.starts_with("PRECHECK_SKIPPED:")));
            }
        }
    }
    if obj
        .get("diagnostics")
        .is_some_and(|d| d.is_array() && obj.get("preflight").and_then(|p| p.get("diagnostics")) == Some(d))
    {
        if let Some(pf) = obj.get_mut("preflight").and_then(Value::as_object_mut) {
            pf.remove("diagnostics");
        }
    }
}

const DEFAULT_OUTPUT_CHARS: usize = 8_000;

/// 读取 maxChars 并夹到 1000..=50000 / Read maxChars, clamped to 1000..=50000.
pub(in crate::runtime_bridge) fn output_cap(input: &Value) -> usize {
    input.get("maxChars").and_then(Value::as_u64).map_or(DEFAULT_OUTPUT_CHARS, |n| n.clamp(1_000, 50_000) as usize)
}

/// Bound the entire serialized model response. Keep structural fields where possible
/// and save the full omitted body (including oversized metadata) under a handle.
pub(in crate::runtime_bridge) fn cap_model_output(store: &Store, session_id: &str, out: String, cap: usize) -> String {
    let out = if out.contains("error_context") {
        // The JS program keeps the raw BashResult. Only its direct return is a model view.
        if let Ok(mut response) = serde_json::from_str::<Value>(&out) {
            if let Some(bash) = response.get_mut("value").and_then(Value::as_object_mut) {
                if bash.get("status").is_some_and(|s| s == "failed")
                    && bash.contains_key("job_id")
                    && bash.contains_key("stderr")
                    && bash.contains_key("stdout")
                    && bash.contains_key("error_context")
                {
                    bash.remove("error_context");
                    bash.remove("output");
                }
            }
            response.to_string()
        } else {
            out
        }
    } else {
        out
    };
    if out.chars().count() <= cap {
        return out;
    }
    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&out) else {
        return harness_tools::output_limit::clip(&out, cap);
    };
    let mut parts = Vec::new();
    if let Some(Value::Array(logs)) = obj.remove("logs") {
        parts.extend(logs.iter().map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_owned)));
    }
    match obj.remove("value") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => parts.push(format!("return: {s}")),
        Some(v) => {
            parts.push(format!("return: {}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())))
        }
    }
    // Charge every field, including diagnostics, stacks, diffs and receipts.
    let mut overhead = Value::Object(obj.clone()).to_string().chars().count();
    if overhead > cap / 2 {
        let mut overflow = serde_json::Map::new();
        let mut used = 0;
        for key in ["ok", "receipt", "rejection_code", "applied_writes_retained", "applied_changes", "error"] {
            if let Some(value) = obj.remove(key) {
                let cost = value.to_string().chars().count() + key.len() + 4;
                if used + cost <= cap * 3 / 4 {
                    used += cost;
                    overflow.insert(key.into(), value);
                } else {
                    // A large JS stack must not hide the actionable error code and message.
                    if key == "error" && value.is_object() && used + 130 < cap * 3 / 4 {
                        let message = value["message"].as_str().unwrap_or_default();
                        let short = json!({"code":value["code"], "message":harness_tools::output_limit::clip(message, (cap * 3 / 4 - used - 96).min(450))});
                        let cost = short.to_string().chars().count() + 9;
                        if used + cost <= cap * 3 / 4 {
                            used += cost;
                            overflow.insert(key.into(), short);
                        }
                    }
                    obj.insert(key.into(), value);
                }
            }
        }
        std::mem::swap(&mut obj, &mut overflow);
        if !overflow.is_empty() {
            parts.push(Value::Object(overflow).to_string());
        }
        overhead = used;
    }
    let full = parts.join("\n");
    let total = full.chars().count();
    let mut budget = cap.saturating_sub(overhead + 220).min(total);
    let handle = store.put_blob(full.as_bytes(), "text/plain; charset=utf-8").and_then(|blob| {
        store.issue_evidence_handle(
            session_id,
            &blob.blake3,
            harness_store::EvidenceHandleMeta {
                captured_bytes: full.len(),
                source_tool: harness_store::RUN_CODE_OUTPUT_SOURCE.to_owned(),
                ..Default::default()
            },
        )
    });
    obj.insert("output_truncated".to_owned(), Value::Bool(true));
    loop {
        let (head_end, tail_start) = harness_tools::output_limit::bounds(&full, budget);
        let how = match &handle {
            Ok(handle) => format!("bytes {head_end}..{tail_start}: h.evidence_slice({{ handle: \"{handle}\", offset: {head_end}, limit: 6000 }})"),
            Err(_) => "the full text could not be saved".to_owned(),
        };
        let text = format!("{}\n[output truncated: {total} chars; {how}]\n{}", &full[..head_end], &full[tail_start..]);
        obj.insert("output".to_owned(), Value::String(text));
        let serialized = serde_json::to_string(&obj).unwrap();
        let len = serialized.chars().count();
        if len <= cap || budget == 0 {
            return serialized;
        }
        // Escape expansion in JSON (especially control characters) counts, too.
        budget = budget.saturating_mul(cap.saturating_sub(overhead + 220)) / (len - overhead).max(1);
    }
}
