//! Claude 通道会话 -> ATIF-v1.8：把 Claude SDK 的 jsonl 在本地用代码解析并按原样搬进 ATIF，
//! 再把 Minar 事件库里的文件改动按时间窗口挂到真正发起它的那次 run_code 调用上。
//! Claude-channel session -> ATIF: the jsonl is parsed by code only (never printed or logged), copied as-is,
//! and Minar's applied file.change events are attached to the single run_code call that owns them.
//! 不新增也不删除任何回合：每个 assistant 消息（按 message.id 合并流式分块）一个 step，每条真实用户输入一个 step。
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::path::Path;

use serde_json::{json, Value};

use crate::makefun_atif::ChangeRow;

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

struct Asst {
    message_id: String,
    ts_ms: i64,
    model: String,
    effort: Option<String>,
    usage: Option<Value>,
    texts: Vec<String>,
    reasoning: Vec<String>,
    redacted: usize,
    calls: Vec<Call>,
    results: Vec<(String, String, bool, i64)>,
}

struct UserItem {
    id: String,
    ts_ms: i64,
    text: String,
    injected: bool,
}

enum Item {
    User(UserItem),
    Asst(Asst),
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

/// 逐行解析 jsonl（只在内存里处理，不输出任何内容）。
pub fn parse_lines(
    lines: impl Iterator<Item = Value>,
    minar_session: &str,
    parent: Option<&str>,
    cwd: &str,
    changes: &[ChangeRow],
) -> Option<(Value, ClaudeStats)> {
    let mut items: Vec<Item> = Vec::new();
    let mut asst_idx: HashMap<String, usize> = HashMap::new();
    let mut call_idx: HashMap<String, (usize, usize)> = HashMap::new();
    let mut session_uuid: Option<String> = None;
    let mut last_ms = 0i64;
    // 系统提示：jsonl 里 api-request-shape 记录的 system 文本（kit 读 Claude 会话时取的也是这里）。原样带过去，不改写。
    let mut system_prompt: Option<(i64, String)> = None;
    for line in lines {
        let kind = line["type"].as_str().unwrap_or("");
        if kind == "api-request-shape" && system_prompt.is_none() {
            let text = line["shape"]["system"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b.as_str().or_else(|| b["text"].as_str()))
                .filter(|t| !t.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if !text.is_empty() {
                system_prompt = Some((line["timestamp"].as_str().and_then(parse_ms).unwrap_or(0), text));
            }
        }
        if kind != "assistant" && kind != "user" {
            continue;
        }
        let Some(ts) = line["timestamp"].as_str().and_then(parse_ms) else { continue };
        let ts = ts.max(last_ms);
        last_ms = ts;
        if session_uuid.is_none() {
            session_uuid = line["sessionId"].as_str().map(str::to_owned);
        }
        let msg = &line["message"];
        if kind == "assistant" {
            let mid = msg["id"].as_str().or_else(|| line["uuid"].as_str()).unwrap_or("").to_owned();
            let idx = *asst_idx.entry(mid.clone()).or_insert_with(|| {
                items.push(Item::Asst(Asst {
                    message_id: mid.clone(),
                    ts_ms: ts,
                    model: msg["model"].as_str().unwrap_or("").to_owned(),
                    effort: line["effort"].as_str().map(str::to_owned),
                    usage: None,
                    texts: vec![],
                    reasoning: vec![],
                    redacted: 0,
                    calls: vec![],
                    results: vec![],
                }));
                items.len() - 1
            });
            let Item::Asst(a) = &mut items[idx] else { continue };
            if msg["usage"].is_object() {
                a.usage = Some(msg["usage"].clone());
            }
            for b in msg["content"].as_array().into_iter().flatten() {
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                            a.texts.push(t.to_owned());
                        }
                    }
                    Some("thinking") => match b["thinking"].as_str().filter(|t| !t.is_empty()) {
                        Some(t) => a.reasoning.push(t.to_owned()),
                        None => a.redacted += 1,
                    },
                    Some("redacted_thinking") => a.redacted += 1,
                    Some("tool_use") => {
                        let id = b["id"].as_str().unwrap_or("").to_owned();
                        call_idx.insert(id.clone(), (idx, a.calls.len()));
                        a.calls.push(Call {
                            id,
                            name: b["name"].as_str().unwrap_or("unknown").to_owned(),
                            input: b["input"].clone(),
                            start_ms: ts,
                            end_ms: None,
                        });
                    }
                    _ => {}
                }
            }
        } else {
            let content = &msg["content"];
            let mut text_parts: Vec<Value> = Vec::new();
            match content {
                Value::String(s) => text_parts.push(json!({"type":"text","text":s})),
                Value::Array(a) => {
                    for b in a {
                        if b["type"] == "tool_result" {
                            let Some(&(ai, ci)) = b["tool_use_id"].as_str().and_then(|id| call_idx.get(id)) else {
                                continue;
                            };
                            if let Item::Asst(asst) = &mut items[ai] {
                                asst.calls[ci].end_ms = Some(asst.calls[ci].end_ms.map_or(ts, |e| e.max(ts)));
                                asst.results.push((
                                    asst.calls[ci].id.clone(),
                                    clip(content_text(&b["content"])),
                                    b["is_error"] == true,
                                    ts,
                                ));
                            }
                        } else if b["type"] == "text" || b["type"] == "image" {
                            text_parts.push(b.clone());
                        }
                    }
                }
                _ => {}
            }
            if !text_parts.is_empty() {
                items.push(Item::User(UserItem {
                    id: line["uuid"].as_str().unwrap_or("").to_owned(),
                    ts_ms: ts,
                    text: content_text(&Value::Array(text_parts)),
                    injected: line["isMeta"] == true,
                }));
            }
        }
    }
    if !items.iter().any(|i| matches!(i, Item::Asst(_))) {
        return None;
    }
    let mut stats = ClaudeStats::default();
    // 派生写入：改动发生在某次 run_code 调用（assistant 消息时间到 tool_result 时间）内，且只命中这一次调用才挂上。
    let mut derived: HashMap<(usize, usize), Vec<&ChangeRow>> = HashMap::new();
    for ch in changes {
        let mut hit: Option<(usize, usize)> = None;
        let mut n = 0;
        for (ii, item) in items.iter().enumerate() {
            let Item::Asst(a) = item else { continue };
            for (ci, c) in a.calls.iter().enumerate() {
                if c.name.ends_with("run_code") && c.end_ms.is_some_and(|e| c.start_ms <= ch.at_ms && ch.at_ms <= e) {
                    n += 1;
                    hit = Some((ii, ci));
                }
            }
        }
        match (n, hit) {
            (1, Some(k)) => {
                derived.entry(k).or_default().push(ch);
                stats.derived += 1;
            }
            _ => stats.dropped_changes += 1,
        }
    }
    let mut steps: Vec<Value> = Vec::new();
    let (mut first, mut last) = (i64::MAX, 0i64);
    if let Some((ts, text)) = &system_prompt {
        let first_item = items
            .iter()
            .map(|i| match i {
                Item::User(u) => u.ts_ms,
                Item::Asst(a) => a.ts_ms,
            })
            .min()
            .unwrap_or(*ts);
        let ts = (*ts).min(first_item);
        first = ts;
        steps.push(json!({"step_id": 1, "timestamp": crate::makefun_atif::iso(ts), "source": "system", "message": text, "extra": {"system_prompt": true, "message_id": "system-prompt"}}));
    }
    let mut models: Vec<String> = Vec::new();
    for (ii, item) in items.iter().enumerate() {
        match item {
            Item::User(u) => {
                stats.user += 1;
                first = first.min(u.ts_ms);
                last = last.max(u.ts_ms);
                let mut step = json!({"step_id": steps.len() + 1, "timestamp": crate::makefun_atif::iso(u.ts_ms), "source": "user", "message": u.text, "extra": {"message_id": u.id}});
                if u.injected {
                    step["extra"]["injected"] = json!(true);
                }
                steps.push(step);
            }
            Item::Asst(a) => {
                stats.assistant += 1;
                first = first.min(a.ts_ms);
                last = last.max(a.ts_ms);
                let mut calls: Vec<Value> = a.calls.iter().map(|c| json!({"tool_call_id": c.id, "function_name": c.name, "arguments": if c.input.is_object() { c.input.clone() } else { json!({}) }})).collect();
                for (ci, c) in a.calls.iter().enumerate() {
                    for ch in derived.get(&(ii, ci)).into_iter().flatten() {
                        calls.push(json!({
                            "tool_call_id": format!("minar-change-{}", ch.change_id),
                            "function_name": "write",
                            "arguments": {"file_path": ch.path, "content": ch.content},
                            "extra": {"derived_from": "minar file.change event", "change_id": ch.change_id, "parent_call_id": c.id, "timestamp": crate::makefun_atif::iso(ch.at_ms)},
                        }));
                    }
                }
                let mut step = json!({
                    "step_id": steps.len() + 1,
                    "timestamp": crate::makefun_atif::iso(a.ts_ms),
                    "source": "agent",
                    "message": a.texts.join("\n\n"),
                    "extra": {"model_provider": "claude", "message_id": a.message_id},
                });
                if !a.model.is_empty() {
                    step["model_name"] = json!(a.model);
                    if !models.contains(&a.model) {
                        models.push(a.model.clone());
                    }
                }
                if !a.reasoning.is_empty() {
                    step["reasoning_content"] = json!(a.reasoning.join("\n\n"));
                }
                if a.redacted > 0 {
                    step["extra"]["makefun"] = json!({"blocks": (0..a.redacted).map(|_| json!({"type":"other","kind":"redacted_thinking"})).collect::<Vec<_>>()});
                }
                if let Some(e) = &a.effort {
                    step["reasoning_effort"] = json!(e);
                }
                if !calls.is_empty() {
                    step["tool_calls"] = json!(calls);
                }
                if !a.results.is_empty() {
                    let results: Vec<Value> = a.results.iter().map(|(id, text, is_err, ms)| {
                        last = last.max(*ms);
                        json!({"source_call_id": id, "content": text, "extra": {"timestamp": crate::makefun_atif::iso((*ms).max(a.ts_ms)), "is_error": is_err}})
                    }).collect();
                    step["observation"] = json!({ "results": results });
                }
                if let Some(u) = &a.usage {
                    let n = |k: &str| u[k].as_i64().unwrap_or(0);
                    let cached = n("cache_read_input_tokens");
                    step["metrics"] = json!({"prompt_tokens": n("input_tokens") + cached + n("cache_creation_input_tokens"), "completion_tokens": n("output_tokens"), "cached_tokens": cached});
                }
                steps.push(step);
            }
        }
    }
    let uuid = session_uuid.unwrap_or_else(|| minar_session.to_owned());
    let mut mk = json!({"cwd": cwd, "first_at": crate::makefun_atif::iso(first), "last_at": crate::makefun_atif::iso(last), "minar_session_id": minar_session});
    if let Some(p) = parent {
        mk["parent_session_id"] = json!(p);
    }
    Some((
        json!({
            "schema_version": "ATIF-v1.8",
            "session_id": uuid,
            "agent": {
                "name": "minar",
                "version": harness_server_core::backend_build_commit(),
                "model_name": models.last().cloned().unwrap_or_default(),
                "extra": {"cwd": cwd, "model_provider": "claude", "channel": "claude-bridge", "models": models.join(",")},
            },
            "steps": steps,
            "extra": {"makefun": mk},
        }),
        stats,
    ))
}

/// 读 jsonl 文件并转换；解析失败的行直接跳过。
/// `seen` 是同一 Minar 会话里已导出过的 assistant message.id：SDK 分叉会把旧历史抄进新文件，抄来的前缀不再导出第二遍。
/// `seen` holds assistant message ids already exported for this Minar session; a forked file's copied prefix is skipped.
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
mod tests {
    use super::*;

    fn lines() -> Vec<Value> {
        vec![
            json!({"type":"queue-operation","timestamp":"2026-12-15T05:00:00.000Z"}),
            json!({"type":"user","uuid":"u1","sessionId":"sess-1","timestamp":"2026-12-15T05:00:01.000Z","message":{"role":"user","content":"hello there"}}),
            // 同一条 assistant 消息拆成 3 行（thinking / text / tool_use），message.id 相同
            json!({"type":"assistant","uuid":"a1a","sessionId":"sess-1","timestamp":"2026-12-15T05:00:02.000Z","effort":"high","message":{"id":"msg_1","model":"claude-x","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":7},"content":[{"type":"thinking","thinking":"plan it","signature":"sig"}]}}),
            json!({"type":"assistant","uuid":"a1b","sessionId":"sess-1","timestamp":"2026-12-15T05:00:02.500Z","message":{"id":"msg_1","model":"claude-x","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":9},"content":[{"type":"text","text":"on it"}]}}),
            json!({"type":"assistant","uuid":"a1c","sessionId":"sess-1","timestamp":"2026-12-15T05:00:03.000Z","message":{"id":"msg_1","model":"claude-x","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,"output_tokens":9},"content":[{"type":"tool_use","id":"toolu_1","name":"mcp__harness__run_code","input":{"code":"h.write('a.js','x')","rationale":"r"}}]}}),
            json!({"type":"user","uuid":"u2","sessionId":"sess-1","timestamp":"2026-12-15T05:00:10.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"ok"},{"type":"image","source":{}}],"is_error":false}]}}),
            json!({"type":"assistant","uuid":"a2","sessionId":"sess-1","timestamp":"2026-12-15T05:00:11.000Z","message":{"id":"msg_2","model":"claude-x","usage":{"input_tokens":6,"cache_read_input_tokens":120,"output_tokens":3},"content":[{"type":"thinking","thinking":"","signature":"abc"},{"type":"text","text":"done"}]}}),
            json!({"type":"user","uuid":"u3","isMeta":true,"sessionId":"sess-1","timestamp":"2026-12-15T05:00:12.000Z","message":{"role":"user","content":[{"type":"text","text":"reminder"}]}}),
            json!({"type":"system","timestamp":"2026-12-15T05:00:13.000Z"}),
        ]
    }

    fn change(at: &str, id: &str) -> ChangeRow {
        ChangeRow {
            at_ms: parse_ms(at).unwrap(),
            change_id: id.into(),
            path: "D:/w/repo/a.js".into(),
            content: "x\n".into(),
        }
    }

    #[test]
    fn step_counts_match_the_jsonl_messages_and_inputs_are_verbatim() {
        let (doc, stats) = parse_lines(lines().into_iter(), "ses_x", Some("root"), "D:/w", &[]).unwrap();
        let steps = doc["steps"].as_array().unwrap();
        // jsonl：2 条 assistant 消息（按 message.id 合并 4 行）+ 2 条用户输入（tool_result 不算）
        assert_eq!((stats.assistant, stats.user), (2, 2));
        assert_eq!(steps.len(), 4);
        assert_eq!(doc["session_id"], "sess-1");
        let a = &steps[1];
        assert_eq!(a["model_name"], "claude-x");
        assert_eq!(a["reasoning_content"], "plan it");
        assert_eq!(a["message"], "on it");
        assert_eq!(a["reasoning_effort"], "high");
        assert_eq!(a["metrics"]["prompt_tokens"], 115);
        assert_eq!(a["metrics"]["completion_tokens"], 9);
        let call = &a["tool_calls"][0];
        assert_eq!(call["tool_call_id"], "toolu_1");
        assert_eq!(call["function_name"], "mcp__harness__run_code");
        assert_eq!(call["arguments"], json!({"code":"h.write('a.js','x')","rationale":"r"}));
        assert_eq!(a["observation"]["results"][0]["content"], "ok\n\n[image]");
        assert_eq!(a["observation"]["results"][0]["extra"]["timestamp"], "2026-12-15T05:00:10.000Z");
        // redacted thinking：没有文本，用 kit 支持的 other 块标出
        assert!(steps[2].get("reasoning_content").is_none());
        assert_eq!(steps[2]["extra"]["makefun"]["blocks"][0]["kind"], "redacted_thinking");
        assert_eq!(steps[3]["extra"]["injected"], true);
        let ts: Vec<&str> = steps.iter().map(|s| s["timestamp"].as_str().unwrap()).collect();
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn system_prompt_from_request_shape_becomes_a_system_step_without_changing_counts() {
        let mut ls = lines();
        ls.insert(1, json!({"type":"api-request-shape","timestamp":"2026-12-15T05:00:00.500Z","shape":{"system":[{"type":"text","text":"You are a harness."},{"type":"text","text":"Be brief."}]}}));
        let (doc, stats) = parse_lines(ls.into_iter(), "ses_x", None, "D:/w", &[]).unwrap();
        assert_eq!((stats.assistant, stats.user), (2, 2));
        let steps = doc["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[0]["source"], "system");
        assert_eq!(steps[0]["extra"]["system_prompt"], true);
        assert_eq!(steps[0]["message"], "You are a harness.\n\nBe brief.");
        assert_eq!(steps[1]["step_id"], 2);
    }

    #[test]
    fn derived_writes_attach_only_to_the_single_owning_run_code_call() {
        let owned = change("2026-12-15T05:00:05.000Z", "c1");
        let outside = change("2026-12-15T05:30:00.000Z", "c2");
        let (doc, stats) = parse_lines(lines().into_iter(), "ses_x", None, "D:/w", &[owned, outside]).unwrap();
        assert_eq!((stats.derived, stats.dropped_changes), (1, 1));
        assert_eq!(doc["steps"].as_array().unwrap().len(), 4); // 不增加 step
        let calls = doc["steps"][1]["tool_calls"].as_array().unwrap();
        let w: Vec<&Value> = calls.iter().filter(|c| c["function_name"] == "write").collect();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0]["extra"]["derived_from"], "minar file.change event");
        assert_eq!(w[0]["extra"]["parent_call_id"], "toolu_1");
        // 其它步骤里没有 write
        assert!(doc["steps"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .all(|(i, s)| i == 1 || s["tool_calls"].as_array().is_none()));
    }

    #[test]
    fn ambiguous_windows_are_dropped_and_non_run_code_calls_never_own_writes() {
        let mut ls = lines();
        // 第二个 run_code 调用，窗口与第一个重叠
        ls.insert(5, json!({"type":"assistant","uuid":"a9","sessionId":"sess-1","timestamp":"2026-12-15T05:00:04.000Z","message":{"id":"msg_9","model":"claude-x","usage":{"input_tokens":1,"output_tokens":1},"content":[{"type":"tool_use","id":"toolu_9","name":"mcp__harness__run_code","input":{}}]}}));
        ls.insert(6, json!({"type":"user","uuid":"u9","sessionId":"sess-1","timestamp":"2026-12-15T05:00:09.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_9","content":"x"}]}}));
        let (_, stats) =
            parse_lines(ls.into_iter(), "ses_x", None, "D:/w", &[change("2026-12-15T05:00:05.000Z", "c1")]).unwrap();
        assert_eq!((stats.derived, stats.dropped_changes), (0, 1));
        let mut other = lines();
        other[4]["message"]["content"][0]["name"] = json!("mcp__harness__bash");
        let (_, stats) =
            parse_lines(other.into_iter(), "ses_x", None, "D:/w", &[change("2026-12-15T05:00:05.000Z", "c1")]).unwrap();
        assert_eq!(stats.derived, 0);
    }

    #[test]
    fn parse_ms_handles_millis_and_plain_seconds() {
        assert_eq!(parse_ms("2026-12-15T09:46:30.442Z"), Some(1_797_327_990_442));
        assert_eq!(parse_ms("2026-12-15T09:46:30Z"), Some(1_797_327_990_000));
    }
}
