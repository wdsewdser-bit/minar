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
    let classic = features.tool_surface_mode == harness_types::ToolSurfaceMode::ClassicTools;
    if tool_name != "bash" || !classic || current.get("evidence_hint").is_none() {
        return current;
    }
    let mut owned = current.into_owned();
    if let Some(m) = owned.as_object_mut() {
        m.remove("evidence_hint");
    }
    Cow::Owned(owned)
}

/// Model-facing text of a `run_code` result. It is the log text, not a
/// JSON envelope with every newline escaped; whatever the model must act on
/// follows the text in `[run_code]` lines, the error of a failed run first. `None` keeps the input as it is
/// (job receipts, unknown shapes). Stored results keep the JSON.
pub fn run_code_model_text(output: &str) -> Option<String> {
    const KNOWN: [&str; 14] = [
        "ok",
        "error",
        "applied_writes_retained",
        "note",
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
    let is_done = obj.get("ok")?.as_bool()?;
    if is_done == obj.contains_key("error") || obj.keys().any(|k| !KNOWN.contains(&k.as_str())) {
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
    if let Some(error) = obj.get("error") {
        let (code, message) = (error["code"].as_str()?, error["message"].as_str()?);
        let message = if looks_like_notice(message) { json!(message).to_string() } else { message.to_owned() };
        notes.push(format!("[run_code] failed: {code}: {message}"));
        // The places in the script, or the line that is no JavaScript.
        let places = error["stack"].as_str().unwrap_or_default().lines();
        notes.extend(places.map(|place| format!("    {place}")));
        if let Some(detail) = error.get("detail") {
            notes.push(format!("[run_code] detail: {detail}"));
        }
    }
    if let Some(problems) = obj.get("receipt").and_then(failed_commands) {
        notes.push(format!("[run_code] WARNING: not every command succeeded: {problems}"));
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
    if !is_done && !changes.is_empty() {
        notes.push("[run_code] these writes stay, nothing was rolled back".to_owned());
    }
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

/// One line for all written files, however often the script wrote them: what was done, and how many lines came and went.
fn written_files(changes: &[Value]) -> Option<Option<String>> {
    let mut files: Vec<(&str, Vec<&Value>)> = Vec::new();
    for change in changes {
        let path = change["path"].as_str()?;
        match files.iter_mut().find(|(seen, _)| *seen == path) {
            Some((_, writes)) => writes.push(change),
            None => files.push((path, vec![change])),
        }
    }
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for (path, writes) in files {
        let (first, last) = (writes[0], writes[writes.len() - 1]);
        let done = if last["operation"] == "delete" {
            "deleted"
        } else if writes.iter().all(|write| write["unchanged"] == true) {
            "unchanged"
        } else if first["operation"] == "create" {
            "created"
        } else {
            "wrote"
        };
        // A line break in a name must not start a line that looks like a notice, and a comma must not make two names of it.
        let mut file = if path.contains(['\n', '\r', ',']) { json!(path).to_string() } else { path.to_owned() };
        if matches!(done, "created" | "wrote") && first["lines_added"].is_u64() {
            let sum = |key: &str| writes.iter().filter_map(|write| write[key].as_u64()).sum::<u64>();
            file.push_str(&format!(" +{} -{}", sum("lines_added"), sum("lines_removed")));
        }
        match groups.iter_mut().find(|(word, _)| *word == done) {
            Some((_, names)) => names.push(file),
            None => groups.push((done, vec![file])),
        }
    }
    let said: Vec<_> = groups.iter().map(|(done, names)| format!("{done} {}", names.join(", "))).collect();
    Some((!said.is_empty()).then(|| format!("[run_code] {}", said.join("; "))))
}

/// What did not plainly succeed: the commands by their place among the `h` calls of the script, and the preflight.
fn failed_commands(receipt: &Value) -> Option<String> {
    let steps = receipt["steps"].as_array().map_or(&[][..], Vec::as_slice);
    let mut problems: Vec<_> = steps
        .iter()
        .filter_map(|step| {
            let outcome = match (step["status"].as_str().unwrap_or("unknown"), step["exit_code"].as_i64()) {
                ("succeeded" | "passed", None | Some(0)) => return None,
                ("succeeded" | "passed" | "failed", Some(code)) => format!("exit {code}"),
                (status, _) => status.to_owned(),
            };
            Some(step["h_call"].as_u64().map_or(outcome.clone(), |place| format!("h call {place} {outcome}")))
        })
        .collect();
    if problems.len() == steps.len() && receipt["omitted_steps"].as_u64().is_some_and(|more| more > 0) {
        problems.push("and more".to_owned());
    }
    if receipt["preflight"] == "failed" {
        problems.push("preflight failed".to_owned());
    }
    (!problems.is_empty()).then(|| problems.join(", "))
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
mod run_code_text_tests;
#[cfg(test)]
mod tests;
