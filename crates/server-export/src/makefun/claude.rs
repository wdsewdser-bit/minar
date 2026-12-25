//! Claude-channel session -> ATIF-v1.8. The transcript of the Claude SDK (jsonl) is read by code only, never printed or logged, and copied
//! as it is: one step per assistant message (its lines share a message.id) and one per real input of the user, none added, none left out.
//! The file changes that Minar recorded go to the one run_code call that made them.
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::ops::RangeInclusive;
use std::path::Path;

use serde_json::{json, Value};

use super::atif::{iso, ChangeRow};

const MAX_RESULT_CHARS: usize = 1_000_000;

#[derive(Default, Debug, PartialEq)]
pub struct ClaudeStats {
    pub assistant: usize,
    pub user: usize,
    pub derived: usize,
    pub dropped_changes: usize,
}

struct Call {
    id: String,
    name: String,
    input: Value,
    start_ms: i64,
    end_ms: Option<i64>,
}

struct ToolResult {
    call_id: String,
    text: String,
    is_error: bool,
    at_ms: i64,
}

/// One message of the assistant.
#[derive(Default)]
struct Reply {
    message_id: String,
    ts_ms: i64,
    model: String,
    effort: Option<String>,
    usage: Option<Value>,
    texts: Vec<String>,
    reasoning: Vec<String>,
    redacted: usize,
    calls: Vec<Call>,
    results: Vec<ToolResult>,
}

struct Input {
    id: String,
    ts_ms: i64,
    text: String,
    injected: bool,
}

enum Item {
    Input(Input),
    Reply(Reply),
}

impl Item {
    fn ts_ms(&self) -> i64 {
        match self {
            Self::Input(input) => input.ts_ms,
            Self::Reply(reply) => reply.ts_ms,
        }
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn parse_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |a: usize, z: usize| s.get(a..z)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let mut ms = 0;
    if b.get(19) == Some(&b'.') {
        let frac: String = s[20..].chars().take_while(|c| c.is_ascii_digit()).take(3).collect();
        ms = format!("{frac:0<3}").parse::<i64>().ok()?;
    }
    Some((days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se) * 1000 + ms)
}

fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|p| match p["type"].as_str() {
                Some("text") => p["text"].as_str().map(str::to_owned),
                Some("image") => Some("[image]".to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn clip(s: String) -> String {
    if s.chars().count() > MAX_RESULT_CHARS {
        s.chars().take(MAX_RESULT_CHARS).collect()
    } else {
        s
    }
}

/// What a transcript holds, in the order of its lines.
#[derive(Default)]
struct Transcript {
    session_uuid: Option<String>,
    /// The system text of the first request that has one, with its time. The kit takes it from the same record when it reads a transcript.
    system_prompt: Option<(i64, String)>,
    items: Vec<Item>,
    /// Message id -> place in `items`: the SDK writes one message in several lines.
    reply_at: HashMap<String, usize>,
    /// Tool call id -> place of the reply in `items`, and of the call in the reply.
    call_at: HashMap<String, (usize, usize)>,
    last_ms: i64,
}

impl Transcript {
    fn read(lines: impl Iterator<Item = Value>) -> Self {
        let mut transcript = Self::default();
        for line in lines {
            let kind = line["type"].as_str().unwrap_or("");
            if kind == "api-request-shape" {
                transcript.take_system_prompt(&line);
            }
            if kind != "assistant" && kind != "user" {
                continue;
            }
            let Some(ts) = line["timestamp"].as_str().and_then(parse_ms) else { continue };
            // A clock that was set back does not put a line before the one above it.
            let ts = ts.max(transcript.last_ms);
            transcript.last_ms = ts;
            if transcript.session_uuid.is_none() {
                transcript.session_uuid = line["sessionId"].as_str().map(str::to_owned);
            }
            if kind == "assistant" {
                transcript.take_reply(&line, ts);
            } else {
                transcript.take_input(&line, ts);
            }
        }
        transcript
    }

    fn take_system_prompt(&mut self, line: &Value) {
        if self.system_prompt.is_some() {
            return;
        }
        let text = line["shape"]["system"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.as_str().or_else(|| b["text"].as_str()))
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !text.is_empty() {
            self.system_prompt = Some((line["timestamp"].as_str().and_then(parse_ms).unwrap_or(0), text));
        }
    }

    fn take_reply(&mut self, line: &Value, ts: i64) {
        let msg = &line["message"];
        let message_id = msg["id"].as_str().or_else(|| line["uuid"].as_str()).unwrap_or("").to_owned();
        let at = *self.reply_at.entry(message_id).or_insert_with_key(|id| {
            self.items.push(Item::Reply(Reply {
                message_id: id.clone(),
                ts_ms: ts,
                model: msg["model"].as_str().unwrap_or("").to_owned(),
                effort: line["effort"].as_str().map(str::to_owned),
                ..Reply::default()
            }));
            self.items.len() - 1
        });
        let Item::Reply(reply) = &mut self.items[at] else { return };
        if msg["usage"].is_object() {
            reply.usage = Some(msg["usage"].clone());
        }
        for block in msg["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                        reply.texts.push(text.to_owned());
                    }
                }
                Some("thinking") => match block["thinking"].as_str().filter(|t| !t.is_empty()) {
                    Some(text) => reply.reasoning.push(text.to_owned()),
                    None => reply.redacted += 1,
                },
                Some("redacted_thinking") => reply.redacted += 1,
                Some("tool_use") => {
                    let id = block["id"].as_str().unwrap_or("").to_owned();
                    self.call_at.insert(id.clone(), (at, reply.calls.len()));
                    reply.calls.push(Call {
                        id,
                        name: block["name"].as_str().unwrap_or("unknown").to_owned(),
                        input: block["input"].clone(),
                        start_ms: ts,
                        end_ms: None,
                    });
                }
                _ => {}
            }
        }
    }

    /// A line of the user: the results of tools go to their calls, the rest is an input of its own.
    fn take_input(&mut self, line: &Value, ts: i64) {
        let mut parts: Vec<Value> = Vec::new();
        match &line["message"]["content"] {
            Value::String(text) => parts.push(json!({"type": "text", "text": text})),
            Value::Array(blocks) => {
                for block in blocks {
                    match block["type"].as_str() {
                        Some("tool_result") => self.take_result(block, ts),
                        Some("text" | "image") => parts.push(block.clone()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if !parts.is_empty() {
            self.items.push(Item::Input(Input {
                id: line["uuid"].as_str().unwrap_or("").to_owned(),
                ts_ms: ts,
                text: content_text(&Value::Array(parts)),
                injected: line["isMeta"] == true,
            }));
        }
    }

    fn take_result(&mut self, block: &Value, ts: i64) {
        let Some(&(at, n)) = block["tool_use_id"].as_str().and_then(|id| self.call_at.get(id)) else { return };
        let Item::Reply(reply) = &mut self.items[at] else { return };
        let call = &mut reply.calls[n];
        call.end_ms = Some(call.end_ms.map_or(ts, |end| end.max(ts)));
        reply.results.push(ToolResult {
            call_id: call.id.clone(),
            text: clip(content_text(&block["content"])),
            is_error: block["is_error"] == true,
            at_ms: ts,
        });
    }
}

/// Place of a reply in the transcript and of the call in the reply -> the changes of that call.
type OwnedChanges<'a> = HashMap<(usize, usize), Vec<&'a ChangeRow>>;

/// A change belongs to a run_code call when it happened between the message with the call and the result. A change that fits no call, or
/// more than one, is left out: a wrong owner is worse than none.
fn changes_by_call<'a>(items: &[Item], changes: &'a [ChangeRow], stats: &mut ClaudeStats) -> OwnedChanges<'a> {
    let mut calls: Vec<((usize, usize), RangeInclusive<i64>)> = Vec::new();
    for (at, item) in items.iter().enumerate() {
        let Item::Reply(reply) = item else { continue };
        for (n, call) in reply.calls.iter().enumerate().filter(|(_, call)| call.name.ends_with("run_code")) {
            if let Some(end_ms) = call.end_ms {
                calls.push(((at, n), call.start_ms..=end_ms));
            }
        }
    }
    let mut owned = OwnedChanges::new();
    for change in changes {
        let mut fits = calls.iter().filter(|(_, span)| span.contains(&change.at_ms));
        if let (Some((call, _)), None) = (fits.next(), fits.next()) {
            owned.entry(*call).or_default().push(change);
            stats.derived += 1;
        } else {
            stats.dropped_changes += 1;
        }
    }
    owned
}

/// The steps of the trajectory, the models they name and the time they cover.
struct Steps {
    list: Vec<Value>,
    models: Vec<String>,
    first_ms: i64,
    last_ms: i64,
}

impl Steps {
    const fn new() -> Self {
        Self { list: Vec::new(), models: Vec::new(), first_ms: i64::MAX, last_ms: 0 }
    }

    const fn next_id(&self) -> usize {
        self.list.len() + 1
    }

    fn cover(&mut self, ts_ms: i64) {
        self.first_ms = self.first_ms.min(ts_ms);
        self.last_ms = self.last_ms.max(ts_ms);
    }

    fn push_system(&mut self, ts_ms: i64, text: &str) {
        self.first_ms = ts_ms;
        self.list.push(json!({"step_id": self.next_id(), "timestamp": iso(ts_ms), "source": "system", "message": text, "extra": {"system_prompt": true, "message_id": "system-prompt"}}));
    }

    fn push_input(&mut self, input: &Input) {
        self.cover(input.ts_ms);
        let mut step = json!({"step_id": self.next_id(), "timestamp": iso(input.ts_ms), "source": "user", "message": input.text, "extra": {"message_id": input.id}});
        if input.injected {
            step["extra"]["injected"] = json!(true);
        }
        self.list.push(step);
    }

    fn push_reply(&mut self, at: usize, reply: &Reply, owned: &OwnedChanges<'_>) {
        self.cover(reply.ts_ms);
        let mut step = json!({
            "step_id": self.next_id(),
            "timestamp": iso(reply.ts_ms),
            "source": "agent",
            "message": reply.texts.join("\n\n"),
            "extra": {"model_provider": "claude", "message_id": reply.message_id},
        });
        if !reply.model.is_empty() {
            step["model_name"] = json!(reply.model);
            if !self.models.contains(&reply.model) {
                self.models.push(reply.model.clone());
            }
        }
        if !reply.reasoning.is_empty() {
            step["reasoning_content"] = json!(reply.reasoning.join("\n\n"));
        }
        if reply.redacted > 0 {
            let blocks: Vec<Value> =
                (0..reply.redacted).map(|_| json!({"type":"other","kind":"redacted_thinking"})).collect();
            step["extra"]["makefun"] = json!({"blocks": blocks});
        }
        if let Some(effort) = &reply.effort {
            step["reasoning_effort"] = json!(effort);
        }
        let calls = tool_calls(at, reply, owned);
        if !calls.is_empty() {
            step["tool_calls"] = json!(calls);
        }
        if !reply.results.is_empty() {
            let results: Vec<Value> = reply.results.iter().map(|r| json!({"source_call_id": r.call_id, "content": r.text, "extra": {"timestamp": iso(r.at_ms.max(reply.ts_ms)), "is_error": r.is_error}})).collect();
            step["observation"] = json!({"results": results});
            self.last_ms = reply.results.iter().map(|r| r.at_ms).fold(self.last_ms, i64::max);
        }
        if let Some(usage) = &reply.usage {
            let n = |k: &str| usage[k].as_i64().unwrap_or(0);
            let cached = n("cache_read_input_tokens");
            step["metrics"] = json!({"prompt_tokens": n("input_tokens") + cached + n("cache_creation_input_tokens"), "completion_tokens": n("output_tokens"), "cached_tokens": cached});
        }
        self.list.push(step);
    }
}

/// The calls of a reply, and after them one write per change that they own.
fn tool_calls(at: usize, reply: &Reply, owned: &OwnedChanges<'_>) -> Vec<Value> {
    let mut calls: Vec<Value> = reply.calls.iter().map(|c| json!({"tool_call_id": c.id, "function_name": c.name, "arguments": if c.input.is_object() { c.input.clone() } else { json!({}) }})).collect();
    for (n, call) in reply.calls.iter().enumerate() {
        for change in owned.get(&(at, n)).into_iter().flatten() {
            calls.push(json!({
                "tool_call_id": format!("minar-change-{}", change.change_id),
                "function_name": "write",
                "arguments": {"file_path": change.path, "content": change.content},
                "extra": {"derived_from": "minar file.change event", "change_id": change.change_id, "parent_call_id": call.id, "timestamp": iso(change.at_ms)},
            }));
        }
    }
    calls
}

/// The trajectory of the lines of a transcript, or None when the assistant says nothing in them.
pub fn parse_lines(
    lines: impl Iterator<Item = Value>,
    minar_session: &str,
    parent: Option<&str>,
    cwd: &str,
    changes: &[ChangeRow],
) -> Option<(Value, ClaudeStats)> {
    let Transcript { session_uuid, system_prompt, items, .. } = Transcript::read(lines);
    if !items.iter().any(|item| matches!(item, Item::Reply(_))) {
        return None;
    }
    let mut stats = ClaudeStats::default();
    let owned = changes_by_call(&items, changes, &mut stats);
    let mut steps = Steps::new();
    if let Some((ts_ms, text)) = &system_prompt {
        steps.push_system(items.iter().map(Item::ts_ms).fold(*ts_ms, i64::min), text);
    }
    for (at, item) in items.iter().enumerate() {
        match item {
            Item::Input(input) => {
                stats.user += 1;
                steps.push_input(input);
            }
            Item::Reply(reply) => {
                stats.assistant += 1;
                steps.push_reply(at, reply, &owned);
            }
        }
    }
    let mut makefun = json!({"cwd": cwd, "first_at": iso(steps.first_ms), "last_at": iso(steps.last_ms), "minar_session_id": minar_session});
    if let Some(parent) = parent {
        makefun["parent_session_id"] = json!(parent);
    }
    let document = json!({
        "schema_version": "ATIF-v1.8",
        "session_id": session_uuid.as_deref().unwrap_or(minar_session),
        "agent": {
            "name": "minar",
            "version": harness_server_core::backend_build_commit(),
            "model_name": steps.models.last().cloned().unwrap_or_default(),
            "extra": {"cwd": cwd, "model_provider": "claude", "channel": "claude-bridge", "models": steps.models.join(",")},
        },
        "steps": steps.list,
        "extra": {"makefun": makefun},
    });
    Some((document, stats))
}

/// Reads and converts a transcript; a line that is no JSON is skipped.
/// `seen` holds the message ids of the assistant that were exported before for this Minar session: a fork of the SDK copies the old history
/// into its new file, and the copy is not exported again.
pub fn build_claude_atif(
    jsonl: &Path,
    minar_session: &str,
    parent: Option<&str>,
    cwd: &str,
    changes: &[ChangeRow],
    seen: &mut HashSet<String>,
) -> Option<(Value, ClaudeStats)> {
    let file = std::fs::File::open(jsonl).ok()?;
    let mut lines: Vec<Value> = std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .collect();
    let id_of =
        |l: &Value| (l["type"] == "assistant").then(|| l["message"]["id"].as_str().map(str::to_owned)).flatten();
    if let Some(last) = lines.iter().rposition(|l| id_of(l).is_some_and(|id| seen.contains(&id))) {
        let mut at = 0;
        lines.retain(|l| {
            at += 1;
            at - 1 > last || (l["type"] != "assistant" && l["type"] != "user")
        });
    }
    seen.extend(lines.iter().filter_map(id_of));
    parse_lines(lines.into_iter(), minar_session, parent, cwd, changes)
}

#[cfg(test)]
mod tests;
