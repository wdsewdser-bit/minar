//! Loss-checked projection for classic tool results, not for gateway or audit consumers.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

use harness_types::HarnessFeatures;
use serde_json::{json, Map, Value};

use crate::exec::combine_streams;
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
    let omit = match tool_name {
        "read" | "h.read" => omitted_read_keys(raw),
        "bash" | "h.bash" => omitted_bash_keys(raw).unwrap_or_default(),
        _ => Vec::new(),
    };
    if !omit.iter().any(|key| raw.contains_key(*key)) {
        return Cow::Borrowed(raw_value);
    }
    Cow::Owned(Value::Object(
        raw.iter()
            .filter(|(key, _)| !omit.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

/// Most text of one read or grep, for the model as well as for a script that does not ask for more.
pub(crate) const MAX_BYTES: usize = 32 * 1024;

/// Limit only text sent to the model for a direct read. The full gateway
/// result, audit and JS helper stay lossless. A caller may explicitly request
/// one overlong line, so even classic clients without evidence_slice can finish.
pub fn classic_read_preview(tool: &str, input: &Value, raw: &Value) -> Option<Value> {
    if !matches!(tool, "read" | "h.read") {
        return None;
    }
    if input.get("force").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let numbered = raw.get("numbered_content")?.as_str()?;
    if numbered.len() <= MAX_BYTES {
        return None;
    }
    let map = raw.as_object()?;
    let is_outline = input.get("outline_only").and_then(Value::as_bool) == Some(true);
    if is_outline {
        raw.get("outline")?.as_array()?;
    } else {
        if input.get("start").and_then(Value::as_u64).is_some() && input.get("start") == input.get("end") {
            return None;
        }
        read_body_matches(map)?;
    }
    let line_number = |s: &str| s.split_once(": ")?.0.parse::<u64>().ok();
    let mut cut = MAX_BYTES;
    while !numbered.is_char_boundary(cut) {
        cut -= 1;
    }
    let (excerpt, next, partial) = match numbered[..cut].rfind('\n') {
        Some(i) => (&numbered[..i], line_number(&numbered[i + 1..])?, false),
        None => (&numbered[..cut], line_number(numbered)?, true),
    };
    let end = line_number(excerpt.rsplit('\n').next()?)?;
    let mut view = Value::Object(
        map.iter()
            .filter(|(k, _)| !matches!(k.as_str(), "content" | "numbered_content" | "outline"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    );
    view["numbered_content"] = json!(excerpt);
    view["end_line"] = json!(end);
    view["output_truncated"] = json!(true);
    view["next_start"] = json!(next);
    if partial {
        view["partial_line"] = json!(true);
        view["hint"] = json!("Read that line with start=end=next_start for the full text (omit outline_only).");
    } else {
        view["hint"] = json!("Continue with start=next_start (omit outline_only); check rev_short is unchanged.");
    }
    Some(view)
}

/// The hits of one file: by line number, whether the line is a hit, and its text.
struct FileHits<'a> {
    path: &'a str,
    rev_short: &'a str,
    lines: BTreeMap<u64, (bool, Cow<'a, str>)>,
}

/// A direct grep for the model: the hits of each file in one text, `12: hit` and `11- context` as grep prints them. The
/// limit of a read holds here too: as many whole hits as fit and a count of the rest, where a hit too wide for the room
/// left loses its context lines first. Scripts and the audit copy keep everything.
fn grep_by_file(raw: &Value) -> Option<Value> {
    let hits = raw.get("matches")?.as_array()?;
    let mut view: Map<String, Value> = raw
        .as_object()?
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "matches" | "skipped"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut room = MAX_BYTES - 1024; // counts and hint
    if let Some(files) = raw.get("skipped").and_then(Value::as_array) {
        let mut left = 4 * 1024;
        let fits = |file: &&Value| {
            let size = file.to_string().len() + 1;
            let fits = size <= left;
            left -= if fits { size } else { 0 };
            fits
        };
        let shown: Vec<_> = files.iter().take_while(fits).collect();
        if shown.len() < files.len() {
            view.insert("omitted_skipped".into(), json!(files.len() - shown.len()));
        }
        view.insert("skipped".into(), json!(shown));
        room -= 4 * 1024 - left;
    }
    // Its line number, its mark and the escaped line break count as well.
    let size = |text: &str| json!(text).to_string().len() + 12;
    let mut files: Vec<FileHits> = Vec::new();
    let (mut shown, mut bare) = (0, false);
    for hit in hits {
        let (path, rev_short, (line, text)) = (hit["path"].as_str()?, hit["rev_short"].as_str()?, numbered_line(hit)?);
        let same = files.last().filter(|file| file.path == path && file.rev_short == rev_short);
        let seen = |line: &u64| same.is_some_and(|file| file.lines.contains_key(line));
        let head = if same.is_some() { 0 } else { size(path) + size(rev_short) + 24 };
        let mut context = Vec::new();
        for side in ["before", "after"] {
            let lines = hit.get(side).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            context.extend(lines.iter().map(numbered_line).collect::<Option<Vec<_>>>()?);
        }
        context.retain(|(line, _)| !seen(line));
        let mut text = Cow::Borrowed(text);
        let mut needed = head + if seen(&line) { 0 } else { size(&text) };
        let wide: usize = context.iter().map(|(_, text)| size(text)).sum();
        if needed + wide <= room {
            needed += wide;
        } else {
            bare |= !context.is_empty();
            context.clear();
        }
        if needed > room {
            if shown > 0 {
                break;
            }
            text = Cow::Owned(crate::output_limit::clip(&text, 2_000));
            needed = head + size(&text);
        }
        if same.is_none() {
            files.push(FileHits { path, rev_short, lines: BTreeMap::new() });
        }
        let lines = &mut files.last_mut()?.lines;
        lines.extend(context.into_iter().map(|(line, text)| (line, (false, Cow::Borrowed(text)))));
        lines.insert(line, (true, text));
        room = room.saturating_sub(needed);
        shown += 1;
    }
    let missing = hits.len() - shown;
    if missing > 0 || bare {
        view.insert("returned_count".into(), json!(shown));
        view.insert("truncated".into(), json!(true));
        view.insert("omitted_matches".into(), json!(missing));
        view.insert(
            "hint".into(),
            json!(format!(
                "{missing} of {} matches not shown (32 KiB limit){}. Narrow path, glob or pattern, or lower context_lines.",
                hits.len(),
                if bare { "; some hits lost their context lines" } else { "" }
            )),
        );
    }
    let text = |file: &FileHits| {
        let line =
            |(line, (hit, text)): (&u64, &(bool, Cow<str>))| format!("{line}{} {text}", if *hit { ':' } else { '-' });
        file.lines.iter().map(line).collect::<Vec<_>>().join("\n")
    };
    let files = files.iter().map(|file| json!({"path": file.path, "rev_short": file.rev_short, "text": text(file)}));
    view.insert("matches".into(), files.collect());
    Some(Value::Object(view))
}

fn numbered_line(line: &Value) -> Option<(u64, &str)> {
    Some((line["line"].as_u64()?, line["text"].as_str()?))
}

/// Deduplicate safe results and append optional trace context and receipt facts.
pub fn project_tool_result_with_context<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    features: &HarnessFeatures,
    workspace_root: Option<&Path>,
) -> Cow<'a, Value> {
    if matches!(tool_name, "evidence_slice" | "h.evidence_slice") {
        return Cow::Borrowed(raw_value);
    }
    let compact = if features.compact_edit_ack {
        project_file_mutation_ack(tool_name, raw_value)
    } else {
        Cow::Borrowed(raw_value)
    };
    let base = match compact {
        Cow::Borrowed(_) => project_tool_result(tool_name, raw_value),
        owned => owned,
    };
    let base = match tool_name {
        "grep" | "h.grep" => grep_by_file(raw_value).map_or(base, Cow::Owned),
        _ => base,
    };
    let after_hint = strip_unreachable_evidence_hint(tool_name, features, base);
    let after_bundle = if features.trace_bundling {
        project_trace_bundle(tool_name, raw_value, after_hint, workspace_root)
    } else {
        after_hint
    };
    if !features.receipt_facts {
        return after_bundle;
    }
    project_receipt_facts_for_tool(tool_name, raw_value, after_bundle)
}

/// Project only successful write receipts; leave rejection details and the raw receipt untouched.
pub fn project_file_mutation_ack<'a>(tool_name: &str, raw: &'a Value) -> Cow<'a, Value> {
    if matches!(tool_name, "edit" | "h.edit" | "write" | "h.write") {
        if let (Some(path), Some(diff), Some(_)) =
            (raw["path"].as_str(), raw["unified_diff"].as_str(), raw["change_id"].as_str())
        {
            return Cow::Owned(compact_file_mutation_ack(path, raw["after_rev_short"].as_str(), diff));
        }
    }
    Cow::Borrowed(raw)
}

/// One bounded span on the new side, using the deletion position for removed
/// lines. No-op writes have no line range.
pub fn compact_file_mutation_ack(path: &str, rev: Option<&str>, diff: &str) -> Value {
    let mut ack = json!({ "path": path, "ok": true });
    if let Some(rev) = rev.filter(|s| !s.is_empty()) {
        ack["after_rev_short"] = json!(rev);
    }
    let mut next = None;
    let mut range: Option<[usize; 2]> = None;
    for line in diff.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            next = header.split_whitespace().nth(1).and_then(|new| new.strip_prefix('+')).and_then(|new| {
                let (start, count) = new.split_once(',').unwrap_or((new, "1"));
                let start = start.parse::<usize>().ok()?;
                Some(if count == "0" { start.saturating_add(1) } else { start })
            });
        } else if let Some(n) = next {
            let kind = line.as_bytes().first().copied();
            if matches!(kind, Some(b'+' | b'-')) {
                let bounds = range.get_or_insert([n, n]);
                bounds[0] = bounds[0].min(n);
                bounds[1] = bounds[1].max(n);
            }
            if matches!(kind, Some(b' ' | b'+')) {
                next = Some(n.saturating_add(1));
            }
        }
    }
    if let Some(range) = range {
        ack["line_range"] = json!(range);
    }
    ack
}

/// The view of a result for the script: adds the fields of trace_bundling and receipt_facts,
/// and never removes or changes stdout, stderr, error_context or content.
pub fn project_tool_result_js_additive<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    features: &HarnessFeatures,
    workspace_root: Option<&Path>,
) -> Cow<'a, Value> {
    if matches!(tool_name, "evidence_slice" | "h.evidence_slice") {
        return Cow::Borrowed(raw_value);
    }
    let after_bundle = if features.trace_bundling {
        project_trace_bundle(tool_name, raw_value, Cow::Borrowed(raw_value), workspace_root)
    } else {
        Cow::Borrowed(raw_value)
    };
    if !features.receipt_facts {
        return after_bundle;
    }
    project_receipt_facts_for_tool(tool_name, raw_value, after_bundle)
}

/// Detect lossy string coercion in the original console logs, not in return values.
pub(crate) fn object_object_log_hint(logs: &[String]) -> Option<String> {
    let count: usize = logs.iter().map(|log| log.matches("[object Object]").count()).sum();
    (count >= 3).then(|| format!(
        "hint: [object Object] is {count} times in the output. An object was turned into a string (join, template literal); use JSON.stringify(x) or console.log(x)."
    ))
}

/// Format a concise model-visible hint when runner dropped console calls due to log budget.
pub(crate) fn logs_truncated_hint(
    logs_truncated: Option<bool>,
    dropped_log_calls: Option<u64>,
    dropped_error_calls: Option<u64>,
) -> Option<String> {
    if logs_truncated != Some(true) {
        return None;
    }
    let dropped = dropped_log_calls.unwrap_or(0);
    let errors = dropped_error_calls.unwrap_or(0);
    Some(format!("[logs truncated: {dropped} console calls dropped, including {errors} console.error]"))
}

/// Project run_code logs for model consumption; returns Cow::Borrowed when unchanged.
pub fn project_run_code_logs_for_model<'a>(
    logs: &'a [String],
    logs_truncated: Option<bool>,
    dropped_log_calls: Option<u64>,
    dropped_error_calls: Option<u64>,
    object_object_hint: bool,
) -> Cow<'a, [String]> {
    let mut projected = Cow::Borrowed(logs);
    if object_object_hint {
        if let Some(hint) = object_object_log_hint(logs) {
            projected.to_mut().push(hint);
        }
    }
    if let Some(hint) = logs_truncated_hint(logs_truncated, dropped_log_calls, dropped_error_calls) {
        projected.to_mut().push(hint);
    }
    projected
}

fn strip_unreachable_evidence_hint<'a>(
    tool_name: &str,
    features: &HarnessFeatures,
    current: Cow<'a, Value>,
) -> Cow<'a, Value> {
    if tool_name != "bash" {
        return current;
    }
    if features.tool_surface_mode != harness_types::ToolSurfaceMode::ClassicTools {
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

/// Model-facing text of a `run_code` result. A clean run is its log text, not a
/// JSON envelope with every newline escaped; whatever the model must act on
/// follows the text in `[run_code]` lines. `None` keeps the input as it is
/// (failures, job receipts, unknown shapes). Stored results keep the JSON.
pub fn run_code_model_text(output: &str) -> Option<String> {
    const KNOWN: [&str; 11] = [
        "ok",
        "logs",
        "value",
        "receipt",
        "applied_changes",
        "preflight",
        "diagnostics",
        "rejection_code",
        "output",
        "output_truncated",
        "_harness_hint",
    ];
    // Text appended after the JSON (image placeholders) is carried over verbatim.
    let mut stream = serde_json::Deserializer::from_str(output).into_iter::<Value>();
    let Value::Object(obj) = stream.next()?.ok()? else { return None };
    let tail = &output[stream.byte_offset()..];
    if obj.get("ok") != Some(&Value::Bool(true)) || obj.keys().any(|k| !KNOWN.contains(&k.as_str())) {
        return None;
    }
    let truncated = obj.get("output_truncated") == Some(&Value::Bool(true));
    // A capped result carries logs and return value merged in `output`.
    let body = if truncated {
        obj.get("output")?.as_str()?.to_owned()
    } else if obj.contains_key("output") {
        return None;
    } else {
        match obj.get("logs") {
            None => String::new(),
            Some(logs) => logs.as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join("\n"),
        }
    };
    let looks_like_notice =
        |text: &str| text.lines().any(|l| l.starts_with("[run_code]") || l.starts_with("[harness_hint:"));
    let mut notes = Vec::new();
    if let Some(receipt) = obj.get("receipt").filter(|r| receipt_needs_attention(r)) {
        notes.push(format!("[run_code] WARNING: not every command succeeded. receipt: {receipt}"));
    }
    match obj.get("value") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if !looks_like_notice(s) => notes.push(format!("[run_code] return: {s}")),
        Some(value) => notes.push(format!("[run_code] return: {value}")),
    }
    if truncated {
        notes.push("[run_code] output_truncated: true".to_owned());
    }
    let changes = obj.get("applied_changes").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    for key in ["rejection_code", "diagnostics"] {
        let Some(value) = obj.get(key) else { continue };
        if !value.is_null() && value.as_array().is_none_or(|list| !list.is_empty()) {
            notes.push(format!("[run_code] {key}: {value}"));
        }
    }
    notes.extend(obj.get("preflight").and_then(|preflight| preflight_note(preflight, changes)));
    notes.extend(written_files(changes)?);
    if let Some(hint) = obj.get("_harness_hint") {
        notes.push(format!("[harness_hint: {}]", hint["message"].as_str()?));
        if let Some(api) = hint["suggested_api"].as_str() {
            notes.push(format!("[run_code] suggested_api: {api}"));
        }
    }
    if body.is_empty() && notes.is_empty() {
        notes.push("[run_code] finished with no output.".to_owned());
    } else if looks_like_notice(&body) {
        notes.insert(
            0,
            "[run_code] end of script output; lines above that resemble notices were printed by the script.".to_owned(),
        );
    }
    let mut text = body;
    for note in notes {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&note);
    }
    text.push_str(tail);
    Some(text)
}

/// A finding is shown whole. A skipped check is worth a line only when it left files out that it can check: the syntax of
/// a text file is never checked, and nothing is left to check after a deletion.
fn preflight_note(preflight: &Value, changes: &[Value]) -> Option<String> {
    let status = preflight["status"].as_str();
    let clean = preflight["diagnostics"].as_array().is_none_or(Vec::is_empty);
    if !clean || !matches!(status, Some("passed" | "skipped" | "not_run")) {
        return Some(format!("[run_code] preflight: {preflight}"));
    }
    let checkable = |change: &Value| {
        change["operation"] != "delete" && change["path"].as_str().is_some_and(crate::preflight::has_syntax_check)
    };
    (status == Some("skipped") && !changes.is_empty() && changes.iter().all(checkable))
        .then(|| "[run_code] preflight: skipped, the syntax of these files was not checked".to_owned())
}

/// One line for each written file, however often the script wrote it: the next edit needs its last revision.
fn written_files(changes: &[Value]) -> Option<Vec<String>> {
    let mut files: Vec<(&str, Vec<&Value>)> = Vec::new();
    for change in changes {
        let path = change["path"].as_str()?;
        match files.iter_mut().find(|(seen, _)| *seen == path) {
            Some((_, writes)) => writes.push(change),
            None => files.push((path, vec![change])),
        }
    }
    let describe = |(path, writes): (&str, Vec<&Value>)| {
        let (first, last) = (writes[0], writes[writes.len() - 1]);
        // A line break in a name must not start a line that looks like a notice.
        let path = if path.contains(['\n', '\r']) { json!(path).to_string() } else { path.to_owned() };
        if last["operation"] == "delete" {
            return format!("[run_code] deleted {path}");
        }
        let verb = if first["operation"] == "create" { "created" } else { "wrote" };
        let rev = last["after_rev_short"].as_str().map(|rev| format!(" rev {rev}")).unwrap_or_default();
        let sum = |key: &str| writes.iter().filter_map(|write| write[key].as_u64()).sum::<u64>();
        let extent = if writes.iter().all(|write| write["unchanged"] == true) {
            " (unchanged: it already had this content)".to_owned()
        } else if first["lines_added"].is_u64() {
            format!(" (+{} -{})", sum("lines_added"), sum("lines_removed"))
        } else if let (1, Some([from, to])) = (writes.len(), first["line_range"].as_array().map(Vec::as_slice)) {
            format!(" (lines {from}-{to})")
        } else {
            String::new()
        };
        format!("[run_code] {verb} {path}{rev}{extent}")
    };
    Some(files.into_iter().map(describe).collect())
}

/// Any command that did not plainly succeed, or a failed preflight.
fn receipt_needs_attention(receipt: &Value) -> bool {
    receipt["preflight"] == "failed"
        || receipt["steps"].as_array().is_some_and(|steps| {
            steps.iter().any(|step| {
                !matches!(step["status"].as_str(), Some("succeeded" | "passed"))
                    || step["exit_code"].as_i64().is_some_and(|code| code != 0)
            })
        })
}

/// What the model does not need of a file: its text without line numbers, its symbols a second time, and the long form of
/// the revision.
fn omitted_read_keys(raw: &Map<String, Value>) -> Vec<&'static str> {
    let text = |key: &str| raw.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut omit = Vec::new();
    if read_body_matches(raw) == Some(()) {
        omit.push("content");
    }
    if outline_text(raw).is_some_and(|symbols| symbols == text("numbered_content")) {
        omit.push("outline");
    }
    if !text("rev_short").is_empty() && text("blake3").starts_with(text("rev_short")) {
        omit.push("blake3");
    }
    omit
}

/// The symbols of a file as `numbered_content` lists them.
fn outline_text(raw: &Map<String, Value>) -> Option<String> {
    let line = |symbol: &Value| Some(format!("{}: {}", symbol["line"].as_u64()?, symbol["text"].as_str()?));
    Some(raw.get("outline")?.as_array()?.iter().map(line).collect::<Option<Vec<_>>>()?.join("\n"))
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
        let line = line.strip_suffix('\n').map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
        if number != start.checked_add(seen)?.to_string() || body != line {
            return None;
        }
        seen += 1;
    }
    (seen == count && numbered_lines.next().is_none()).then_some(())
}

const BASH_FLAGS: [&str; 8] = [
    "compressed",
    "timed_out",
    "cancelled",
    "stdout_truncated",
    "stderr_truncated",
    "stdout_lossy",
    "stderr_lossy",
    "cleanup_incomplete",
];

/// What the model does not need of a command: references (`evidence_handle` leads to the same text), flags that are off,
/// and text that the rest of the result says as well. `None` for a value that is no such result.
fn omitted_bash_keys(raw: &Map<String, Value>) -> Option<Vec<&'static str>> {
    let text = |key: &str| raw.get(key).and_then(Value::as_str);
    let (stdout, stderr, output) = (text("stdout")?, text("stderr")?, text("output")?);
    let mut omit = vec!["output_ref", "output_meta_ref"];
    omit.extend(BASH_FLAGS.into_iter().filter(|flag| raw.get(*flag) == Some(&Value::Bool(false))));
    if text("status") != Some("succeeded") {
        // The output of a failed command is an extract of its streams.
        if !stdout.is_empty() || !stderr.is_empty() {
            omit.push("output");
        }
    } else if output_is_complete(raw, &combine_streams(stdout, stderr), output) == Some(true) {
        omit.extend(["stdout", "stderr"]);
    }
    Some(omit)
}

/// Whether `output` is both streams in full, followed by the warnings.
fn output_is_complete(raw: &Map<String, Value>, combined: &str, output: &str) -> Option<bool> {
    let mut rest = output.strip_prefix(combined)?;
    if let Some(warnings) = raw.get("warnings") {
        for warning in warnings.as_array()? {
            rest = rest.strip_prefix("\n[warning: ")?.strip_prefix(warning.as_str()?)?.strip_prefix(']')?;
        }
    }
    Some(!combined.is_empty() && rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view<'a>(tool: &str, raw: &'a Value, features: &HarnessFeatures) -> Cow<'a, Value> {
        project_tool_result_with_context(tool, raw, features, None)
    }

    #[test]
    fn object_object_hint_counts_occurrences_not_log_entries() {
        let twice = "[object Object]\n[object Object]".to_owned();
        assert_eq!(object_object_log_hint(&[]), None);
        assert_eq!(object_object_log_hint(std::slice::from_ref(&twice)), None);
        assert_eq!(
            object_object_log_hint(&[twice.clone(), "x=[object Object]".to_owned()]).as_deref(),
            Some("hint: [object Object] is 3 times in the output. An object was turned into a string (join, template literal); use JSON.stringify(x) or console.log(x)."),
        );
        assert!(object_object_log_hint(&[twice.clone(), twice]).unwrap().contains("4 times"));
    }

    #[test]
    fn compact_write_projection_preserves_raw_receipt_and_errors() {
        let raw = json!({
            "path": "a.txt", "change_id": "change-1", "before_rev_short": "from",
            "after_rev_short": "to", "after_blake3": "hash",
            "unified_diff": "--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n a\n-b\n++++actual content\n c\n@@ -10 +10,0 @@\n-z\n",
        });
        assert!(matches!(view("edit", &raw, &HarnessFeatures::default()), Cow::Borrowed(_)));
        let features = HarnessFeatures { compact_edit_ack: true, ..HarnessFeatures::default() };
        for tool in ["write", "h.write", "edit", "h.edit"] {
            assert_eq!(
                view(tool, &raw, &features).as_ref(),
                &json!({"path":"a.txt", "ok":true, "after_rev_short":"to", "line_range":[2,11]})
            );
        }
        let off = HarnessFeatures { compact_edit_ack: false, ..features };
        assert!(matches!(view("edit", &raw, &off), Cow::Borrowed(_)));
        assert_eq!(raw["change_id"], "change-1");
        let error = json!({"code":"STALE_REVISION", "detail":{"actual_rev_short":"latest"}});
        assert!(matches!(project_file_mutation_ack("h.edit", &error), Cow::Borrowed(_)));
        assert_eq!(compact_file_mutation_ack("zero", None, ""), json!({"path":"zero", "ok":true}));
    }

    #[test]
    fn classic_read_preview_bounds_only_model_view_with_real_line_continuations() {
        let long = "中".repeat(14_000);
        let raw = json!({"path":"a", "rev_short":"abcd", "start_line":3, "end_line":4,
            "content":format!("short\n{long}"), "numbered_content":format!("3: short\n4: {long}")});
        let view = classic_read_preview("read", &json!({}), &raw).unwrap();
        assert_eq!(view["numbered_content"], "3: short");
        assert_eq!(view["end_line"], 3);
        assert_eq!(view["next_start"], 4);
        assert_eq!(view["rev_short"], "abcd");
        assert!(view.get("content").is_none());
        assert!(raw["content"].as_str().unwrap().ends_with(&long));
        let single = json!({"start_line":4, "end_line":4, "content":long, "numbered_content":format!("4: {long}")});
        let partial = classic_read_preview("read", &json!({"start":4}), &single).unwrap();
        assert_eq!(partial["partial_line"], true);
        assert_eq!(partial["next_start"], 4);
        assert!(partial["numbered_content"].as_str().unwrap().ends_with('中'));
        assert!(classic_read_preview("read", &json!({"start":4,"end":4}), &single).is_none());
        assert!(classic_read_preview("other", &json!({}), &raw).is_none());
        let outline = json!({"outline":[{},{}],"numbered_content":format!("3: x\n52: {long}")});
        let outline = classic_read_preview("read", &json!({"outline_only":true}), &outline).unwrap();
        assert_eq!(outline["next_start"], 52);
        assert!(outline.get("outline").is_none());
    }

    fn grep_hit(path: &str, line: usize, text: &str) -> Value {
        json!({"path":path, "line":line, "text":text, "rev_short":"abcd1234"})
    }

    #[test]
    fn a_direct_grep_lists_the_lines_of_each_file_once() {
        let mut first = grep_hit("a.rs", 7, "fn a() {");
        first["after"] = json!([{"line":8, "text":"    let b = 1;"}, {"line":9, "text":"    b"}]);
        let mut second = grep_hit("a.rs", 9, "    b");
        second["before"] = first["after"].clone();
        let raw = json!({"matches":[first, second, grep_hit("b.rs", 1, "b")], "returned_count":3, "truncated":false});
        for tool in ["grep", "h.grep"] {
            assert_eq!(
                view(tool, &raw, &HarnessFeatures::default()).into_owned(),
                json!({"matches":[
                    {"path":"a.rs", "rev_short":"abcd1234", "text":"7: fn a() {\n8-     let b = 1;\n9:     b"},
                    {"path":"b.rs", "rev_short":"abcd1234", "text":"1: b"},
                ], "returned_count":3, "truncated":false})
            );
        }
        for unknown in [json!({"matches":[{"path":"a.rs"}]}), json!({"error":"gone"})] {
            let shown = view("grep", &unknown, &HarnessFeatures::default());
            assert!(matches!(shown, Cow::Borrowed(_)), "{shown}");
        }
    }

    #[test]
    fn direct_grep_output_is_capped_and_counts_what_is_missing() {
        let grep = |raw: &Value| {
            let shown = view("grep", raw, &HarnessFeatures::default()).into_owned();
            assert!(shown.to_string().len() <= 32 * 1024, "{} bytes", shown.to_string().len());
            shown
        };
        let file = |i: usize| format!("src/file{i}.rs");
        let many: Vec<_> = (0..200).map(|i| grep_hit(&file(i), i, &"x\"".repeat(100))).collect();
        let capped = grep(&json!({"matches":many, "returned_count":200, "truncated":false}));
        let shown = capped["matches"].as_array().unwrap();
        assert!(shown.len() > 60, "{} shown", shown.len());
        assert_eq!(shown.last().unwrap()["path"], file(shown.len() - 1));
        assert_eq!(
            (&capped["returned_count"], &capped["truncated"], &capped["omitted_matches"]),
            (&json!(shown.len()), &json!(true), &json!(200 - shown.len()))
        );
        let hint = capped["hint"].as_str().unwrap();
        assert!(hint.starts_with(&format!("{} of 200 matches", 200 - shown.len())), "{hint}");

        // Neither wide context nor a long list of skipped files may push the hit itself out.
        let mut wide = grep_hit("a.rs", 60, "needle");
        wide["before"] = (0..50).map(|i| json!({"line":i, "text":"y".repeat(2_000)})).collect();
        let skipped: Vec<_> =
            (0..5_000).map(|i| json!({"path":format!("assets/{i}.bin"), "reason":"binary file"})).collect();
        let raw = json!({"matches":[wide, grep_hit("a.rs", 61, "needle")], "returned_count":2, "truncated":false,
            "skipped":skipped});
        let capped = grep(&raw);
        assert_eq!(capped["matches"][0]["text"], "60: needle\n61: needle");
        assert_eq!((&capped["omitted_matches"], &capped["truncated"]), (&json!(0), &json!(true)));
        assert!(capped["hint"].as_str().unwrap().contains("some hits lost their context lines"));
        let listed = capped["skipped"].as_array().unwrap().len();
        assert!(listed > 20);
        assert_eq!(capped["omitted_skipped"], 5_000 - listed);

        // One hit that is too wide on its own is cut, not dropped.
        let huge = grep(&json!({"matches":[grep_hit("a.rs", 1, &"z".repeat(100_000))], "returned_count":1}));
        assert!(huge["matches"][0]["text"].as_str().unwrap().starts_with("1: zzz"));
        assert!(huge["omitted_matches"].is_null(), "{huge}");
    }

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
            "output_ref":{"blake3":"0f"}, "output_meta_ref":{"blake3":"0e"}, "duration_ms":5})
    }

    /// The keys of a command that reach the model, without those that always do.
    fn kept_of_bash(raw: &Value) -> Vec<String> {
        let view = project_tool_result("bash", raw).into_owned();
        let always = ["job_id", "status", "exit_code", "duration_ms"];
        view.as_object().unwrap().keys().filter(|key| !always.contains(&key.as_str())).cloned().collect()
    }

    fn assert_passthrough(name: &str, raw: &Value) {
        assert!(matches!(project_tool_result(name, raw), Cow::Borrowed(value) if std::ptr::eq(value, raw)));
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
        assert_eq!(project_tool_result("read", &final_newline).as_ref(), &expected);
    }

    #[test]
    fn a_read_names_its_symbols_and_its_revision_once() {
        let kept = |change: &dyn Fn(&mut Value)| {
            let mut raw = read_fixture();
            raw["blake3"] = json!(format!("12345678{}", "0".repeat(56)));
            change(&mut raw);
            let view = project_tool_result("read", &raw).into_owned();
            ["content", "outline", "blake3"].into_iter().filter(|key| view.get(key).is_some()).collect::<Vec<_>>()
        };
        let symbols = |raw: &mut Value| {
            raw["content"] = json!("");
            raw["numbered_content"] = json!("3: fn a() {\n9: fn b() {");
            raw["outline"] = json!([{"line":3, "text":"fn a() {"}, {"line":9, "text":"fn b() {"}]);
        };
        assert!(kept(&|_| {}).is_empty());
        assert_eq!(kept(&symbols), ["content"]);
        let one_missing = |raw: &mut Value| {
            symbols(raw);
            raw["outline"].as_array_mut().unwrap().pop();
        };
        assert_eq!(kept(&one_missing), ["content", "outline"]);
        assert_eq!(kept(&|raw| raw["blake3"] = json!("0".repeat(64))), ["blake3"]);
    }

    #[test]
    fn read_keeps_outline_empty_or_disagreeing_body() {
        let mut raw = read_fixture();
        for content in ["", "first\n\n  中文: value\nlast\r", "first\n\n  中文: value\nLAST"] {
            raw["content"] = json!(content);
            assert_passthrough("read", &raw);
        }
        for numbered in [json!(""), json!("3: first\n4: \n5:   中文: value"), json!(42)] {
            let mut raw = read_fixture();
            raw["numbered_content"] = numbered;
            assert_passthrough("read", &raw);
        }
    }

    #[test]
    fn a_finished_command_is_its_output_with_the_flags_that_are_on() {
        let raw = bash_fixture();
        assert_eq!(kept_of_bash(&raw), ["output"]);
        for name in ["bash", "h.bash"] {
            assert_eq!(project_tool_result(name, &raw)["output"], raw["output"]);
        }
        let mut warned = raw.clone();
        warned["warnings"] = json!(["one", "two"]);
        warned["output"] = json!("build complete\nlint notice\n[warning: one]\n[warning: two]");
        assert_eq!(kept_of_bash(&warned), ["output", "warnings"]);
        for flag in BASH_FLAGS {
            let mut raw = raw.clone();
            raw[flag] = json!(true);
            assert!(kept_of_bash(&raw).contains(&flag.to_owned()), "{flag}");
        }
    }

    #[test]
    fn source_and_facts_are_added_only_with_their_features() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.py"), "one\ntwo\n").unwrap();
        let mut raw = bash_fixture();
        raw["status"] = json!("failed");
        raw["exit_code"] = json!(1);
        raw["stdout"] = json!("  File \"a.py\", line 2, in f\n=== 1 failed, 2 passed in 0.05s ===\n");
        let view = |features: &HarnessFeatures| {
            project_tool_result_with_context("bash", &raw, features, Some(root.path())).into_owned()
        };
        let plain = project_tool_result("bash", &raw).into_owned();
        assert_eq!(view(&HarnessFeatures::default()), plain);

        let both = HarnessFeatures { trace_bundling: true, receipt_facts: true, ..HarnessFeatures::default() };
        let mut result = view(&both);
        let mut added = |name: &str| result.as_object_mut().unwrap().remove(name).unwrap();
        assert_eq!(added("trace_bundle")["frames"][0]["lines"], json!(["1: one", "2: two"]));
        assert_eq!(added("receipt_facts")["verified_coverage"][0]["counts"]["passed"], 2);
        assert_eq!(result, plain);
    }

    #[test]
    fn a_command_that_did_not_succeed_shows_its_streams_once() {
        for status in ["failed", "timed_out", "cancelled"] {
            let mut raw = bash_fixture();
            raw["status"] = json!(status);
            assert_eq!(kept_of_bash(&raw), ["stderr", "stdout"], "{status}");
            // Without any stream the output says why there is no text.
            raw["stdout"] = json!("");
            raw["stderr"] = json!("");
            assert_eq!(kept_of_bash(&raw), ["output", "stderr", "stdout"], "{status}");
        }
    }

    #[test]
    fn text_that_is_not_a_repetition_stays() {
        for (field, value) in [
            ("output", json!("build complete")),
            ("output", json!("build complete\nlint notice extra")),
            ("stdout", json!("changed by the script")),
            ("warnings", json!(["missing notice"])),
            ("warnings", Value::Null),
        ] {
            let mut raw = bash_fixture();
            raw[field] = value;
            assert!(kept_of_bash(&raw).starts_with(&["output".to_owned(), "stderr".into(), "stdout".into()]), "{raw}");
        }
        let mut other = bash_fixture();
        other["stdout"] = json!(7);
        assert_passthrough("bash", &other);
        assert_passthrough("read", &json!({"error":"gone"}));
        assert_passthrough("read", &json!("raw text"));
        assert_passthrough("run_code", &read_fixture());
    }
}

#[cfg(test)]
mod run_code_text_tests {
    use super::run_code_model_text;
    use serde_json::{json, Value};

    fn view(value: Value) -> Option<String> {
        run_code_model_text(&value.to_string())
    }

    #[test]
    fn clean_run_is_the_log_text() {
        let step = json!({"h_call":1,"tool":"bash","status":"succeeded","exit_code":0,"output_saved":true});
        assert_eq!(
            view(json!({"ok":true,"value":null,"logs":["a \"q\"\nb","c"],"receipt":{"steps":[step]}})).unwrap(),
            "a \"q\"\nb\nc"
        );
        assert_eq!(view(json!({"ok":true,"value":"x\ny","logs":["a"]})).unwrap(), "a\n[run_code] return: x\ny");
        assert_eq!(view(json!({"ok":true,"value":{"n":1}})).unwrap(), "[run_code] return: {\"n\":1}");
        assert_eq!(view(json!({"ok":true,"value":null})).unwrap(), "[run_code] finished with no output.");
    }

    #[test]
    fn unhandled_command_failures_and_checks_stay_visible() {
        for step in [
            json!({"status":"failed","exit_code":3}),
            json!({"status":"timed_out"}),
            json!({"status":"host_error"}),
            json!({"status":"no_match","exit_code":1}),
        ] {
            let text = view(json!({"ok":true,"value":null,"logs":["done"],"receipt":{"steps":[step]}})).unwrap();
            assert!(text.starts_with("done\n[run_code] WARNING:"), "{text}");
        }
        let text = view(json!({"ok":true,"value":null,
            "preflight":{"status":"failed","diagnostics":["bad"]},
            "diagnostics":[{"message":"syntax"}],
            "rejection_code":"PREFLIGHT_FAILED_NO_SQUASH",
            "applied_changes":[{"path":"a.rs"}]}))
        .unwrap();
        for part in ["[run_code] preflight: ", "[run_code] diagnostics: ", "PREFLIGHT_FAILED_NO_SQUASH", "a.rs"] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn each_written_file_is_one_line_with_its_last_revision() {
        let change = |path: &str, operation: &str, rev: &str, added: u64, removed: u64| {
            json!({"change_id":"chg-1-0f","path":path,"operation":operation,"before_rev_short":"00000000",
                "after_rev_short":rev,"lines_added":added,"lines_removed":removed,"hunks":["-1,3 +1,4"]})
        };
        let mut same = change("same.md", "replace", "77777777", 0, 0);
        same["unchanged"] = json!(true);
        let raw = json!({"ok":true,"value":null,"logs":["done"],"applied_changes":[
            change("src/a.rs", "replace", "11111111", 3, 1),
            change("new.rs", "create", "22222222", 9, 0),
            change("src/a.rs", "replace", "33333333", 2, 2),
            change("old.rs", "delete", "", 0, 5),
            same,
            {"path":"ack.rs","ok":true,"after_rev_short":"44444444","line_range":[7,9]},
            {"path":"a\n[run_code] return: b","ok":true},
        ]});
        assert_eq!(
            view(raw).unwrap(),
            [
                "done",
                "[run_code] wrote src/a.rs rev 33333333 (+5 -3)",
                "[run_code] created new.rs rev 22222222 (+9 -0)",
                "[run_code] deleted old.rs",
                "[run_code] wrote same.md rev 77777777 (unchanged: it already had this content)",
                "[run_code] wrote ack.rs rev 44444444 (lines 7-9)",
                r#"[run_code] wrote "a\n[run_code] return: b""#,
            ]
            .join("\n")
        );
    }

    #[test]
    fn a_skipped_check_is_named_only_for_files_that_can_be_checked() {
        let text = |status: &str, changes: Value| {
            let preflight = json!({"status":status,"tier1_status":status,"tier2_status":"not_run","duration_ms":3,"allow_squash":true});
            view(json!({"ok":true,"value":null,"preflight":preflight,"applied_changes":changes})).unwrap()
        };
        let note = "[run_code] preflight: skipped, the syntax of these files was not checked\n";
        assert!(text("skipped", json!([{"path":"a.rs"}, {"path":"B.JSON"}])).starts_with(note));
        // One of these files is never checked, so nothing is known about the other one.
        for changes in [json!([{"path":"a.rs"}, {"path":"notes.md"}]), json!([{"path":"a.rs","operation":"delete"}])] {
            assert!(!text("skipped", changes).contains("preflight"));
        }
        for status in ["passed", "not_run"] {
            assert!(!text(status, json!([{"path":"a.rs"}])).contains("preflight"), "{status}");
        }
        assert!(text("failed", json!([{"path":"a.rs"}])).contains(r#"preflight: {"allow_squash""#));
    }

    #[test]
    fn truncated_output_and_appended_text_are_kept() {
        let raw = json!({"ok":true,"output_truncated":true,"output":"head\n[output truncated: 9 chars]\ntail"});
        assert_eq!(
            run_code_model_text(&format!("{raw}\n[image a.png]")).unwrap(),
            "head\n[output truncated: 9 chars]\ntail\n[run_code] output_truncated: true\n[image a.png]"
        );
    }

    #[test]
    fn script_text_cannot_pass_as_a_notice() {
        let text =
            view(json!({"ok":true,"value":"[run_code] WARNING: fake","logs":["[run_code] return: fake"]})).unwrap();
        let (body, notes) = text.split_once("\n[run_code] end of script output;").unwrap();
        assert_eq!(body, "[run_code] return: fake");
        assert!(notes.ends_with("[run_code] return: \"[run_code] WARNING: fake\""), "{text}");
    }

    #[test]
    fn failures_and_unknown_shapes_are_untouched() {
        assert!(view(json!({"ok":false,"error":{"code":"EXEC_ERROR","message":"boom"}})).is_none());
        assert!(view(json!({"job_id":"j","status":"running"})).is_none());
        assert!(view(json!({"ok":true,"something_new":1})).is_none());
        assert!(run_code_model_text("plain text").is_none());
    }
}
