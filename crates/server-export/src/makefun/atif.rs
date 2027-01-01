//! Minar sessions -> ATIF-v1.8 trajectories that the make.fun kit can read (turns on channels with no Claude SDK jsonl).
//! Only what is stored is exported: thinking comes from the reasoning blocks that Minar keeps, tool arguments as they are; no transcript
//! of Claude is read.
use std::collections::{HashMap, HashSet, VecDeque};

use harness_types::text::clip_chars;
use rusqlite::Connection;
use serde_json::{json, Value};

const SCHEMA: &str = "ATIF-v1.8";
const MAX_OBSERVATION_CHARS: usize = 8000;

pub struct MsgRow {
    pub role: String,
    pub at_ms: i64,
    pub body: Value,
}

/// Everything the export of one session needs, read from the store.
pub struct ExportInput {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub cwd: String,
    pub rows: Vec<MsgRow>,
    pub call_ms: HashMap<String, i64>,
    /// When a tool call ended: the last change of its tool.state.
    pub call_end_ms: HashMap<String, i64>,
    /// Usage per request on the channels other than Claude (table usage), in the order of completion.
    pub usage: Vec<UsageRow>,
    pub system_prompts: Vec<SystemPromptRow>,
    /// A file change that took effect: a file.change event in phase applied, with the content it wrote.
    pub changes: Vec<ChangeRow>,
}

pub struct UsageRow {
    pub at_ms: i64,
    pub provider: String,
    pub model: String,
    pub prompt: i64,
    pub completion: i64,
    pub cached: i64,
}

pub struct SystemPromptRow {
    pub at_ms: i64,
    pub message: String,
    /// Insert before this message in durable event order (not millisecond order).
    pub before_row: usize,
}

pub struct ChangeRow {
    pub at_ms: i64,
    pub change_id: String,
    pub path: String,
    pub content: String,
}

/// Minar message ids look like `msg-<16 hex digits of unix ns>-…`; returns that time in ms.
fn id_time_ms(id: &str) -> Option<i64> {
    let hex = id.strip_prefix("msg-")?.split('-').next()?;
    if hex.len() != 16 {
        return None;
    }
    let ns = u64::from_str_radix(hex, 16).ok()?;
    let ms = i64::try_from(ns / 1_000_000).ok()?;
    // Only values between 2020 and 2100: another number must not be taken for a time.
    (1_577_836_800_000..4_102_444_800_000).contains(&ms).then_some(ms)
}

fn eligible_provider(row: &MsgRow) -> Option<String> {
    if row.role != "assistant" || row.body["source"]["kind"] != "model" {
        return None;
    }
    let p = row.body["source"]["provider_id"].as_str().unwrap_or("");
    (!is_claude(p)).then(|| p.to_owned())
}

pub fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms.rem_euclid(1000))
}

fn blocks_of(body: &Value) -> Vec<Value> {
    match body {
        Value::Array(a) => a.clone(),
        v => v["blocks"].as_array().cloned().unwrap_or_default(),
    }
}

fn join_text(blocks: &[Value], kinds: &[&str]) -> String {
    blocks
        .iter()
        .filter(|b| kinds.contains(&b["type"].as_str().unwrap_or("")))
        .filter_map(|b| b["text"].as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn is_claude(provider: &str) -> bool {
    provider.starts_with("claude")
}

fn tool_result_text(b: &Value) -> String {
    match &b["content"] {
        Value::String(s) => clip_chars(s, MAX_OBSERVATION_CHARS, ""),
        Value::Null => String::new(),
        other => clip_chars(&other.to_string(), MAX_OBSERVATION_CHARS, ""),
    }
}

/// The trajectory of a session without the turns of Claude: those are in the transcripts of Claude, and no time may be
/// exported twice. None when there is nothing to export.
pub fn build_atif(input: &ExportInput) -> Option<Value> {
    let mut requests = Requests::new(input);
    let mut out = Trajectory::default();
    let mut prompts = input.system_prompts.iter().peekable();
    // The first instruction precedes all user/agent steps, even if the request was
    // sent after the initial user input was recorded. Later changes follow request time.
    if let Some(prompt) = prompts.next() {
        out.push_prompt(prompt, input.rows.first().map_or(prompt.at_ms, |row| prompt.at_ms.min(row.at_ms)));
    }
    for (index, row) in input.rows.iter().enumerate() {
        while let Some(prompt) = prompts.next_if(|prompt| prompt.before_row <= index) {
            out.push_prompt(prompt, prompt.at_ms);
        }
        match row.role.as_str() {
            "assistant" => out.push_reply(row, input, &mut requests),
            "tool" => out.attach_results(row, input),
            "user" => out.push_input(row),
            _ => {}
        }
    }
    for prompt in prompts {
        out.push_prompt(prompt, prompt.at_ms);
    }
    if !out.steps.iter().any(|step| step["source"] == "agent") {
        return None;
    }
    // The kit fails an upload whose session has replies but no usage at all. A child whose
    // usage was never recorded under its own runs and that changed no file adds nothing to
    // authorship, so leave it out rather than send unpriced replies.
    if input.changes.is_empty() && !out.steps.iter().any(|step| step.get("metrics").is_some()) {
        return None;
    }
    for change in &input.changes {
        out.attach_change(change, input);
    }
    let mut extra = json!({ "cwd": input.cwd, "first_at": iso(out.times[0]), "last_at": iso(out.now) });
    if let Some(parent) = &input.parent_session_id {
        extra["parent_session_id"] = json!(parent);
    }
    Some(json!({
        "schema_version": SCHEMA,
        "session_id": input.session_id,
        "agent": {
            "name": "minar",
            "version": harness_server_core::backend_build_commit(),
            "model_name": out.models.last().cloned().unwrap_or_default(),
            "extra": {
                "cwd": input.cwd,
                "model_provider": out.providers.last().cloned().unwrap_or_default(),
                "model_providers": out.providers.join(","),
                "models": out.models.join(","),
            },
        },
        "steps": out.steps,
        "extra": { "makefun": extra },
    }))
}

/// Which request a reply belongs to. A row of usage knows only its provider and when it finished.
struct Requests<'a> {
    unused: HashMap<&'a str, VecDeque<&'a UsageRow>>,
    /// Providers with as many requests as replies.
    exact: HashSet<&'a str>,
}

impl<'a> Requests<'a> {
    fn new(input: &'a ExportInput) -> Self {
        let mut replies: HashMap<String, usize> = HashMap::new();
        for provider in input.rows.iter().filter(|row| !is_inflight(row)).filter_map(eligible_provider) {
            *replies.entry(provider).or_default() += 1;
        }
        let mut unused: HashMap<&str, VecDeque<&UsageRow>> = HashMap::new();
        for usage in &input.usage {
            unused.entry(&usage.provider).or_default().push_back(usage);
        }
        let exact = unused.iter().filter(|(provider, queue)| replies.get(**provider) == Some(&queue.len()));
        let exact = exact.map(|(provider, _)| *provider).collect();
        Self { unused, exact }
    }

    /// Exact counts pair in order; otherwise a reply takes the one unused request of its provider
    /// that finished within 5 s of it, and none when that is ambiguous.
    fn take(&mut self, provider: &str, at_ms: i64) -> Option<&'a UsageRow> {
        let queue = self.unused.get_mut(provider)?;
        if self.exact.contains(provider) {
            return queue.pop_front();
        }
        let mut near = (0..queue.len()).filter(|at| (queue[*at].at_ms - at_ms).abs() <= 5_000);
        match (near.next(), near.next()) {
            (Some(only), None) => queue.remove(only),
            _ => None,
        }
    }
}

/// The reply of a turn that still runs, made up from its live blocks. It carries its own usage.
fn is_inflight(row: &MsgRow) -> bool {
    row.body["synthetic_inflight"] == true
}

fn inflight_usage(row: &MsgRow, provider: &str) -> Option<UsageRow> {
    let usage = Some(&row.body["synthetic_usage"]).filter(|usage| usage.is_object())?;
    let number = |key: &str| usage[key].as_i64().unwrap_or(0);
    Some(UsageRow {
        at_ms: number("at_ms"),
        provider: provider.to_owned(),
        model: String::new(),
        prompt: number("prompt"),
        completion: number("completion"),
        cached: number("cached"),
    })
}

/// The steps so far. Time only moves forward: a step is never before the end of what came before it.
#[derive(Default)]
struct Trajectory {
    steps: Vec<Value>,
    times: Vec<i64>,
    now: i64,
    /// The step that made each tool call.
    callers: HashMap<String, usize>,
    models: Vec<String>,
    providers: Vec<String>,
}

impl Trajectory {
    fn push(&mut self, at_ms: i64, source: &str, message: &str, more: Value) {
        self.now = self.now.max(at_ms);
        let id = self.steps.len() + 1;
        let mut step = json!({ "step_id": id, "timestamp": iso(self.now), "source": source, "message": message });
        if let (Value::Object(step), Value::Object(more)) = (&mut step, more) {
            step.extend(more);
        }
        self.steps.push(step);
        self.times.push(self.now);
    }

    fn push_prompt(&mut self, prompt: &SystemPromptRow, at_ms: i64) {
        self.push(at_ms, "system", &prompt.message, json!({ "extra": { "system_prompt": true } }));
    }

    fn push_input(&mut self, row: &MsgRow) {
        let text = join_text(&blocks_of(&row.body), &["text"]);
        if row.body["source"]["kind"] != "core_synthetic" && !text.trim().is_empty() {
            self.push(row.at_ms, "user", &text, json!({ "extra": { "message_id": message_id(row) } }));
        }
    }

    fn push_reply(&mut self, row: &MsgRow, input: &ExportInput, requests: &mut Requests<'_>) {
        let source = &row.body["source"];
        let provider = source["provider_id"].as_str().unwrap_or("");
        if source["kind"] != "model" || is_claude(provider) {
            return;
        }
        let blocks = blocks_of(&row.body);
        let (reasoning, text) = (join_text(&blocks, &["reasoning", "thinking"]), join_text(&blocks, &["text"]));
        let calls: Vec<Value> = blocks.iter().filter(|block| block["type"] == "tool_use").map(tool_call).collect();
        if reasoning.is_empty() && text.is_empty() && calls.is_empty() {
            return;
        }
        let own = inflight_usage(row, provider);
        let usage = if is_inflight(row) { own.as_ref() } else { requests.take(provider, row.at_ms) };
        let mut more = json!({ "extra": { "model_provider": provider, "message_id": message_id(row) } });
        let model = source["model_id"].as_str().unwrap_or("");
        if !model.is_empty() {
            more["model_name"] = json!(model);
        }
        if !reasoning.is_empty() {
            more["reasoning_content"] = json!(reasoning);
        }
        if let Some(usage) = usage {
            more["metrics"] = json!({ "prompt_tokens": usage.prompt, "completion_tokens": usage.completion, "cached_tokens": usage.cached });
        }
        if let Some(tier) = source["tier"].as_str() {
            more["reasoning_effort"] = json!(tier);
        }
        // The end of the request is the best time there is, then the start of its first call, then when the message was stored.
        let called = calls.iter().filter_map(|call| input.call_ms.get(call["tool_call_id"].as_str()?).copied()).min();
        let at_ms = usage.map(|usage| usage.at_ms).or(called).unwrap_or(row.at_ms);
        for call in &calls {
            self.callers.insert(call["tool_call_id"].as_str().unwrap_or("").to_owned(), self.steps.len());
        }
        if !calls.is_empty() {
            more["tool_calls"] = json!(calls);
        }
        self.push(at_ms, "agent", &text, more);
        for (list, name) in [(&mut self.models, model), (&mut self.providers, provider)] {
            if !name.is_empty() && !list.iter().any(|known| known == name) {
                list.push(name.to_owned());
            }
        }
    }

    fn attach_results(&mut self, row: &MsgRow, input: &ExportInput) {
        for block in blocks_of(&row.body).iter().filter(|block| block["type"] == "tool_result") {
            let Some(id) = block["call_id"].as_str() else { continue };
            let Some(&at) = self.callers.get(id) else { continue };
            let end = input.call_end_ms.get(id).copied().unwrap_or(row.at_ms).max(self.times[at]);
            self.now = self.now.max(end);
            let step = self.steps[at].as_object_mut().expect("step object");
            let observation = step.entry("observation").or_insert_with(|| json!({ "results": [] }));
            observation["results"].as_array_mut().expect("results").push(json!({
                "source_call_id": id,
                "content": tool_result_text(block),
                "extra": { "timestamp": iso(end), "is_error": block["is_error"] == true },
            }));
        }
    }

    /// A file that Minar saw changing becomes a write call of the step that caused it: the one run_code call that ran at
    /// that moment. When none or several did, nobody can say which one it was, and the change is left out.
    fn attach_change(&mut self, change: &ChangeRow, input: &ExportInput) {
        let is_run_code = |id: &str, at: usize| {
            let calls = self.steps[at]["tool_calls"].as_array();
            calls.is_some_and(|calls| calls.iter().any(|c| c["tool_call_id"] == id && c["function_name"] == "run_code"))
        };
        let ran_then = |id: &str| match (input.call_ms.get(id), input.call_end_ms.get(id)) {
            (Some(start), Some(end)) => (*start..=*end).contains(&change.at_ms),
            _ => false,
        };
        let mut causes = self.callers.iter().filter(|(id, at)| ran_then(id) && is_run_code(id, **at));
        let (Some((parent, &at)), None) = (causes.next(), causes.next()) else { return };
        let call = json!({
            "tool_call_id": format!("minar-change-{}", change.change_id),
            "function_name": "write",
            "arguments": { "file_path": change.path, "content": change.content },
            "extra": {
                "derived_from": "minar file.change event",
                "change_id": change.change_id,
                "parent_call_id": parent,
                "timestamp": iso(change.at_ms),
            },
        });
        self.steps[at]["tool_calls"].as_array_mut().expect("calls").push(call);
        self.now = self.now.max(change.at_ms);
    }
}

fn message_id(row: &MsgRow) -> &str {
    row.body["id"].as_str().unwrap_or("")
}

fn tool_call(block: &Value) -> Value {
    json!({
        "tool_call_id": block["call_id"].as_str().unwrap_or(""),
        "function_name": block["name"].as_str().unwrap_or("unknown"),
        "arguments": if block["input"].is_object() { block["input"].clone() } else { json!({}) },
    })
}

/// The file changes that took effect (phase applied), with the full text they wrote; only those inside the given run windows.
pub fn load_changes(
    db: &Connection,
    root_dir: &std::path::Path,
    session_id: &str,
    windows: &[(i64, i64)],
) -> rusqlite::Result<Vec<ChangeRow>> {
    let mut changes = Vec::new();
    let mut q = db.prepare("SELECT at_ms, payload_json FROM event WHERE stream_id=?1 AND type='file.change' AND json_extract(payload_json,'$.phase')='applied' ORDER BY seq")?;
    let evs = q
        .query_map([session_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (at_ms, raw) in evs {
        if !windows.iter().any(|(a, b)| at_ms >= *a && at_ms <= *b) {
            continue;
        }
        let Ok(p) = serde_json::from_str::<Value>(&raw) else { continue };
        let (Some(after), Some(key)) = (p["after_blake3"].as_str(), p["path_key"].as_str()) else { continue };
        let Ok(Some(bytes)) = harness_store::blobs::get_blob_with_conn(db, root_dir, after) else { continue };
        let Ok(content) = String::from_utf8(bytes) else { continue };
        let base = p["workspace_id"].as_str().unwrap_or("").replace('\\', "/");
        let path = format!("{}/{}", base.trim_end_matches('/'), key.replace('\\', "/"));
        changes.push(ChangeRow { at_ms, change_id: p["change_id"].as_str().unwrap_or("").to_owned(), path, content });
    }
    Ok(changes)
}

/// The events of one type, oldest first: when each was written, and its payload.
fn events(db: &Connection, session_id: &str, kind: &str) -> rusqlite::Result<Vec<(i64, Value)>> {
    let mut q = db.prepare("SELECT at_ms, payload_json FROM event WHERE stream_id=?1 AND type=?2 ORDER BY seq")?;
    let mut rows = q.query([session_id, kind])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        if let Ok(payload) = serde_json::from_str(&row.get::<_, String>(1)?) {
            events.push((row.get(0)?, payload));
        }
    }
    Ok(events)
}

/// A tool call as its state events tell it.
struct LiveCall {
    id: String,
    name: String,
    provider: String,
    start: i64,
    end: i64,
    output: String,
    failed: bool,
}

/// The calls that no stored message knows. State events carry no run id: the run is the latest one whose window
/// holds the event.
fn live_calls(db: &Connection, session_id: &str, known: &HashSet<String>) -> rusqlite::Result<Vec<LiveCall>> {
    let mut q = db.prepare(
        "SELECT backend_id, started_at_ms, COALESCE(ended_at_ms, 9000000000000000)
         FROM run WHERE session_id=?1 ORDER BY started_at_ms",
    )?;
    let runs = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let runs = runs.collect::<rusqlite::Result<Vec<(String, i64, i64)>>>()?;
    let mut calls: Vec<LiveCall> = Vec::new();
    for (at, event) in events(db, session_id, "tool.state")? {
        let run = runs.iter().rev().find(|(_, start, end)| (*start..=*end).contains(&at));
        let provider = run.map_or("", |(backend, ..)| backend);
        let Some(id) = event["call_id"].as_str() else { continue };
        if known.contains(id) || is_claude(provider) || provider.is_empty() {
            continue;
        }
        let index = calls.iter().position(|call| call.id == id).unwrap_or_else(|| {
            calls.push(LiveCall {
                id: id.to_owned(),
                name: event["name"].as_str().unwrap_or("unknown").to_owned(),
                provider: provider.to_owned(),
                start: at,
                end: at,
                output: String::new(),
                failed: false,
            });
            calls.len() - 1
        });
        let call = &mut calls[index];
        call.end = call.end.max(at);
        let state = event["state"].as_str().unwrap_or("");
        if state != "running" {
            call.failed = state == "failed";
            if let Some(output) = event["output"].as_str() {
                call.output = output.to_owned();
            }
        }
    }
    Ok(calls)
}

/// A call follows the request that produced it by a few ms: pairs each with the usage row just before its start, one
/// that no finalized message has used. Calls of one request share a step.
fn by_request(calls: Vec<LiveCall>, usage: &[UsageRow]) -> Vec<(Option<usize>, Vec<LiveCall>)> {
    let mut groups: Vec<(Option<usize>, Vec<LiveCall>)> = Vec::new();
    for call in calls {
        let before = |u: &UsageRow| u.provider == call.provider && (0..=2_000).contains(&(call.start - u.at_ms));
        let request = usage.iter().enumerate().filter(|(_, u)| before(u)).max_by_key(|(_, u)| u.at_ms).map(|(i, _)| i);
        match groups.last_mut() {
            Some((of, group)) if request.is_some() && *of == request => group.push(call),
            _ => groups.push((request, vec![call])),
        }
    }
    groups
}

/// The arguments and the output of a call. The bridge action that ended with it has all of both; when several did, only
/// the output of the state event is certain.
fn call_and_result(call: &LiveCall, actions: &[(i64, Value)]) -> (Value, Value) {
    let ended_with = |(at, action): &&(i64, Value)| (at - call.end).abs() <= 100 && action["name"] == call.name;
    let near: Vec<&Value> = actions.iter().filter(ended_with).map(|(_, action)| action).collect();
    let input = match near.as_slice() {
        [action] if action["input"].is_object() => action["input"].clone(),
        _ => json!({}),
    };
    let output = match near.first().and_then(|action| action["output"].as_str()) {
        Some(output) if call.output.is_empty() => output,
        _ => &call.output,
    };
    (
        json!({ "type": "tool_use", "call_id": call.id, "name": call.name, "input": input }),
        json!({ "type": "tool_result", "call_id": call.id, "content": output, "is_error": call.failed }),
    )
}

/// Calls whose turn has not been finalized yet: rebuild an assistant/tool row pair per call from
/// tool.state, context.bridge_action (full input, paired by completion time) and reasoning parts.
fn synthesize_inflight(
    db: &Connection,
    session_id: &str,
    windows: &[(i64, i64)],
    known: &HashSet<String>,
    rows: &mut Vec<MsgRow>,
    call_ms: &mut HashMap<String, i64>,
    call_end_ms: &mut HashMap<String, i64>,
    usage: &mut Vec<UsageRow>,
) -> rusqlite::Result<()> {
    let mut calls = live_calls(db, session_id, known)?;
    calls.retain(|call| windows.iter().any(|(start, end)| (*start..=*end).contains(&call.start)));
    if calls.is_empty() {
        return Ok(());
    }
    let actions = events(db, session_id, "context.bridge_action")?;
    let mut parts = events(db, session_id, "message.part")?;
    parts.retain(|(_, part)| part["kind"] == "reasoning" && part["text"].as_str().is_some_and(|text| !text.is_empty()));
    let mut thought_until = 0;
    let mut claimed: HashSet<usize> = HashSet::new();
    for (request, group) in by_request(calls, usage) {
        let first = &group[0];
        let thoughts = parts.iter().filter(|(at, _)| *at > thought_until && *at <= first.start);
        let mut blocks: Vec<Value> =
            thoughts.map(|(_, part)| json!({ "type": "reasoning", "text": part["text"] })).collect();
        thought_until = first.start;
        let mut results = Vec::new();
        for call in &group {
            let (made, result) = call_and_result(call, &actions);
            blocks.push(made);
            results.push(result);
            call_ms.insert(call.id.clone(), call.start);
            call_end_ms.insert(call.id.clone(), call.end);
        }
        let mut body = json!({
            "id": format!("inflight-{}", first.id),
            "synthetic_inflight": true,
            "source": { "kind": "model", "provider_id": first.provider, "model_id": request.map_or("", |index| usage[index].model.as_str()) },
            "blocks": blocks,
        });
        if let Some(index) = request {
            let used = &usage[index];
            body["synthetic_usage"] = json!({ "at_ms": used.at_ms, "prompt": used.prompt, "completion": used.completion, "cached": used.cached });
            claimed.insert(index);
        }
        let end = group.iter().map(|call| call.end).max().unwrap_or(first.start);
        rows.push(MsgRow { role: "assistant".into(), at_ms: first.start, body });
        let body = json!({ "id": format!("inflight-result-{}", first.id), "blocks": results });
        rows.push(MsgRow { role: "tool".into(), at_ms: end, body });
    }
    let mut index = 0;
    usage.retain(|_| {
        index += 1;
        !claimed.contains(&(index - 1))
    });
    Ok(())
}

/// When the session ran on the Claude channel (a backend that starts with claude).
pub fn claude_windows(db: &Connection, session_id: &str) -> rusqlite::Result<Vec<(i64, i64)>> {
    let mut q = db.prepare("SELECT started_at_ms, COALESCE(ended_at_ms, 9000000000000000) FROM run WHERE session_id=?1 AND backend_id LIKE 'claude%' ORDER BY started_at_ms")?;
    let rows = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Pull one session's export data: only messages inside non-Claude run windows.
pub fn fetch_input(
    db: &Connection,
    root_dir: &std::path::Path,
    session_id: &str,
) -> rusqlite::Result<Option<ExportInput>> {
    let windows: Vec<(i64, i64)> = {
        let mut q = db.prepare("SELECT started_at_ms, COALESCE(ended_at_ms, 9000000000000000) FROM run WHERE session_id=?1 AND backend_id NOT LIKE 'claude%' ORDER BY started_at_ms")?;
        let rows = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        rows
    };
    if windows.is_empty() {
        return Ok(None);
    }
    let (parent, cwd): (Option<String>, String) = db.query_row(
        "SELECT s.parent_session_id, COALESCE(w.path_display,'') FROM session s LEFT JOIN workspace w ON w.id=s.workspace_id WHERE s.id=?1",
        [session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut rows = Vec::new();
    let mut row_seqs = Vec::new();
    {
        let mut q = db.prepare(
            "SELECT m.role, COALESCE(e.at_ms,0), m.body_hash, m.finalized_seq FROM message m LEFT JOIN event e ON e.event_id=m.source_event_id WHERE m.session_id=?1 AND m.role IN ('user','assistant','tool') ORDER BY m.finalized_seq",
        )?;
        let it = q.query_map([session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
        })?;
        for item in it {
            let (role, at_ms, hash, seq) = item?;
            if !windows.iter().any(|(a, b)| at_ms >= *a && at_ms <= *b) {
                continue;
            }
            let Ok(Some(bytes)) = harness_store::blobs::get_blob_with_conn(db, root_dir, &hash) else { continue };
            let Ok(body) = serde_json::from_slice::<Value>(&bytes) else { continue };
            // Messages are often stored in batches within one millisecond: the time in the message id (nanoseconds) is the real one.
            let at_ms = id_time_ms(body["id"].as_str().unwrap_or("")).unwrap_or(at_ms);
            rows.push(MsgRow { role, at_ms, body });
            row_seqs.push(seq);
        }
    }
    let mut call_ms = HashMap::new();
    let mut call_end_ms = HashMap::new();
    let mut q = db.prepare("SELECT json_extract(payload_json,'$.call_id'), MIN(at_ms), MAX(at_ms) FROM event WHERE stream_id=?1 AND type='tool.state' AND json_extract(payload_json,'$.call_id') IS NOT NULL GROUP BY 1")?;
    for item in q.query_map([session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))? {
        let (k, a, b) = item?;
        call_ms.insert(k.clone(), a);
        call_end_ms.insert(k, b);
    }
    let mut system_prompts = Vec::new();
    {
        let mut q = db.prepare("SELECT e.at_ms, json_extract(e.payload_json,'$.prompt_hash'), e.seq FROM event e JOIN run r ON r.id=e.run_id WHERE e.stream_id=?1 AND e.type='system.prompt' AND r.backend_id NOT LIKE 'claude%' ORDER BY e.seq")?;
        for item in
            q.query_map([session_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?
        {
            let (at_ms, hash, seq) = item?;
            if let Ok(Some(bytes)) = harness_store::blobs::get_blob_with_conn(db, root_dir, &hash) {
                if let Ok(message) = String::from_utf8(bytes) {
                    let before_row = row_seqs.iter().position(|s| *s > seq).unwrap_or(rows.len());
                    system_prompts.push(SystemPromptRow { at_ms, message, before_row });
                }
            }
        }
    }
    let mut usage = Vec::new();
    let mut q = db.prepare("SELECT u.finalized_at_ms, u.provider_id, u.input_uncached + u.cache_read + COALESCE(u.cache_write_total,0), u.output_total, u.cache_read, u.model_id FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=?1 AND r.backend_id NOT LIKE 'claude%' AND ((?2 AND +u.purpose='subagent' AND json_extract(u.cost_policy_json,'$.covered_by')='parent_subagent_aggregate') OR (NOT ?2 AND +u.purpose='main')) AND u.output_total>0 ORDER BY u.finalized_at_ms, u.id")?;
    for item in
        q.query_map(rusqlite::params![session_id, parent.is_some() && session_id.contains("-subagent-")], |r| {
            Ok(UsageRow {
                at_ms: r.get(0)?,
                provider: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                prompt: r.get(2)?,
                completion: r.get(3)?,
                cached: r.get(4)?,
                model: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            })
        })?
    {
        usage.push(item?);
    }
    // Messages are only finalized in a batch when a turn ends, so a delivery run from inside
    // the turn that wrote the code would see none of it. Rebuild those calls from the events.
    let known: HashSet<String> = rows
        .iter()
        .flat_map(|r| blocks_of(&r.body))
        .filter(|b| b["type"] == "tool_use")
        .filter_map(|b| b["call_id"].as_str().map(str::to_owned))
        .collect();
    synthesize_inflight(db, session_id, &windows, &known, &mut rows, &mut call_ms, &mut call_end_ms, &mut usage)?;
    let changes = load_changes(db, root_dir, session_id, &windows)?;
    Ok(Some(ExportInput {
        session_id: session_id.to_owned(),
        parent_session_id: parent,
        cwd,
        rows,
        call_ms,
        call_end_ms,
        usage,
        system_prompts,
        changes,
    }))
}

#[cfg(test)]
mod tests;
