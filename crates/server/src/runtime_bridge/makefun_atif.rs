//! Minar 会话 -> ATIF-v1.8 轨迹：让 make.fun kit 认得 Minar 自己记录的回合（尤其是中途换了通道、没有 Claude SDK jsonl 的那段）。
//! Minar sessions -> ATIF-v1.8 trajectories that the make.fun kit can read (turns on channels with no Claude SDK jsonl).
//! 只导出已保存的内容：思考取 Minar 里存的 reasoning 块，工具参数原样；不读任何 Claude 会话文件。
use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::{json, Map, Value};

const SCHEMA: &str = "ATIF-v1.8";
const MAX_OBSERVATION_CHARS: usize = 8000;

pub(super) struct MsgRow {
    pub role: String,
    pub at_ms: i64,
    pub body: Value,
}

/// 一个会话导出所需的全部数据（已从库里取出）。
pub(super) struct ExportInput {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub cwd: String,
    pub rows: Vec<MsgRow>,
    pub call_ms: HashMap<String, i64>,
    /// 工具调用结束时间（tool.state 的最后一次变化）。
    pub call_end_ms: HashMap<String, i64>,
    /// 非 Claude 通道的逐请求用量（usage 表，按完成时间排序）。
    pub usage: Vec<UsageRow>,
    /// Minar 记录的、已生效的文件改动（file.change applied 事件及其写入后的内容）。
    pub changes: Vec<ChangeRow>,
}

pub(super) struct UsageRow {
    pub at_ms: i64,
    pub provider: String,
    pub prompt: i64,
    pub completion: i64,
    pub cached: i64,
}

pub(super) struct ChangeRow {
    pub at_ms: i64,
    pub change_id: String,
    pub path: String,
    pub content: String,
    /// 改动发生在 Claude 通道的运行窗口里（该段对话在 Claude 的 jsonl 里，其嵌套的 h.write 等调用 kit 看不到）。
    pub model: Option<String>,
}

fn eligible_provider(row: &MsgRow) -> Option<String> {
    if row.role != "assistant" || row.body["source"]["kind"] != "model" {
        return None;
    }
    let p = row.body["source"]["provider_id"].as_str().unwrap_or("");
    (!is_claude(p)).then(|| p.to_owned())
}

fn iso(ms: i64) -> String {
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

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn tool_result_text(b: &Value) -> String {
    match &b["content"] {
        Value::String(s) => clip(s, MAX_OBSERVATION_CHARS),
        Value::Null => String::new(),
        other => clip(&other.to_string(), MAX_OBSERVATION_CHARS),
    }
}

/// 纯函数：把一个会话里非 Claude 通道的回合做成一条 ATIF 轨迹；没有可导出的回合返回 None。
/// Claude 通道的回合不导出（它们在 Claude 的 jsonl 里），保证同一段时间不重复。
pub(super) fn build_atif(input: &ExportInput) -> Option<Value> {
    let mut steps: Vec<Value> = Vec::new();
    let mut pending: HashMap<String, usize> = HashMap::new();
    let mut last_ts = 0i64;
    let mut models: Vec<String> = Vec::new();
    let mut providers: Vec<String> = Vec::new();
    let (mut first, mut last) = (i64::MAX, 0i64);
    let mut step_ms: Vec<i64> = Vec::new();
    // 用量按提供方配对：只有该提供方的请求数与模型消息数一致时才配（不猜）。
    let mut usage_q: HashMap<String, std::collections::VecDeque<&UsageRow>> = HashMap::new();
    let mut msg_count: HashMap<String, usize> = HashMap::new();
    for r in &input.rows {
        if let Some(p) = eligible_provider(r) {
            *msg_count.entry(p).or_default() += 1;
        }
    }
    for u in &input.usage {
        usage_q.entry(u.provider.clone()).or_default().push_back(u);
    }
    usage_q.retain(|p, q| msg_count.get(p) == Some(&q.len()));
    for row in &input.rows {
        let blocks = blocks_of(&row.body);
        match row.role.as_str() {
            "assistant" => {
                let src = &row.body["source"];
                if src["kind"] != "model" {
                    continue;
                }
                let provider = src["provider_id"].as_str().unwrap_or("");
                if is_claude(provider) {
                    continue;
                }
                let model = src["model_id"].as_str().unwrap_or("").to_owned();
                let reasoning = join_text(&blocks, &["reasoning", "thinking"]);
                let text = join_text(&blocks, &["text"]);
                let calls: Vec<Value> = blocks
                    .iter()
                    .filter(|b| b["type"] == "tool_use")
                    .map(|b| json!({
                        "tool_call_id": b["call_id"].as_str().unwrap_or(""),
                        "function_name": b["name"].as_str().unwrap_or("unknown"),
                        "arguments": if b["input"].is_object() { b["input"].clone() } else { json!({}) },
                    }))
                    .collect();
                if reasoning.is_empty() && text.is_empty() && calls.is_empty() {
                    continue;
                }
                let call_t = calls.iter().filter_map(|c| input.call_ms.get(c["tool_call_id"].as_str()?).copied()).min();
                let usage = usage_q.get_mut(provider).and_then(|q| q.pop_front());
                // 真实时间：请求完成时间 > 工具调用开始时间 > 消息落库时间。
                let ts = usage.map(|u| u.at_ms).or(call_t).unwrap_or(row.at_ms).max(last_ts);
                last_ts = ts;
                first = first.min(ts);
                last = last.max(ts);
                let mut step = Map::new();
                step.insert("step_id".into(), json!(steps.len() + 1));
                step.insert("timestamp".into(), json!(iso(ts)));
                step.insert("source".into(), json!("agent"));
                if !model.is_empty() {
                    step.insert("model_name".into(), json!(model));
                }
                step.insert("message".into(), json!(text));
                if !reasoning.is_empty() {
                    step.insert("reasoning_content".into(), json!(reasoning));
                }
                if let Some(u) = usage {
                    step.insert("metrics".into(), json!({ "prompt_tokens": u.prompt, "completion_tokens": u.completion, "cached_tokens": u.cached }));
                }
                if let Some(tier) = src["tier"].as_str() {
                    step.insert("reasoning_effort".into(), json!(tier));
                }
                if !calls.is_empty() {
                    for c in &calls {
                        pending.insert(c["tool_call_id"].as_str().unwrap_or("").to_owned(), steps.len());
                    }
                    step.insert("tool_calls".into(), json!(calls));
                }
                step.insert("extra".into(), json!({ "model_provider": provider, "message_id": row.body["id"].as_str().unwrap_or("") }));
                if !model.is_empty() && !models.contains(&model) {
                    models.push(model);
                }
                if !providers.iter().any(|p| p == provider) {
                    providers.push(provider.to_owned());
                }
                steps.push(Value::Object(step));
                step_ms.push(ts);
            }
            "tool" => {
                for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                    let Some(id) = b["call_id"].as_str() else { continue };
                    let Some(&idx) = pending.get(id) else { continue };
                    let step = steps[idx].as_object_mut().expect("step object");
                    let obs = step.entry("observation").or_insert_with(|| json!({ "results": [] }));
                    let end = input.call_end_ms.get(id).copied().unwrap_or(row.at_ms).max(step_ms[idx]);
                    last_ts = last_ts.max(end);
                    last = last.max(end);
                    obs["results"].as_array_mut().expect("results").push(json!({
                        "source_call_id": id,
                        "content": tool_result_text(b),
                        "extra": { "timestamp": iso(end), "is_error": b["is_error"] == true },
                    }));
                }
            }
            "user" => {
                let kind = row.body["source"]["kind"].as_str().unwrap_or("");
                if kind == "core_synthetic" {
                    continue;
                }
                let text = join_text(&blocks, &["text"]);
                if text.trim().is_empty() {
                    continue;
                }
                let ts = row.at_ms.max(last_ts);
                last_ts = ts;
                first = first.min(ts);
                last = last.max(ts);
                steps.push(json!({
                    "step_id": steps.len() + 1,
                    "timestamp": iso(ts),
                    "source": "user",
                    "message": text,
                }));
                step_ms.push(ts);
            }
            _ => {}
        }
    }
    if !steps.iter().any(|s| s["source"] == "agent") {
        return None;
    }
    // Minar 记录的文件改动：挂到改动发生时正在进行的那一步，作为 write 调用（路径 + 写入后的全文）。
    // Claude 窗口里的改动：没有对应的 ATIF 回合，按相隔不超过 60 秒的连续改动归成一步，只含这些写入调用。
    let mut cluster_end = i64::MIN;
    for ch in input.changes.iter().filter(|c| c.model.is_some()) {
        let call = json!({
            "tool_call_id": format!("minar-change-{}", ch.change_id),
            "function_name": "write",
            "arguments": { "file_path": ch.path, "content": ch.content },
            "extra": { "derived_from": "minar file.change event", "change_id": ch.change_id, "timestamp": iso(ch.at_ms) },
        });
        if cluster_end != i64::MIN && ch.at_ms - cluster_end <= 60_000 {
            if let Some(last_step) = steps.last_mut() {
                last_step["tool_calls"].as_array_mut().expect("calls").push(call);
                cluster_end = ch.at_ms;
                continue;
            }
        }
        cluster_end = ch.at_ms;
        steps.push(json!({
            "step_id": 0,
            "timestamp": iso(ch.at_ms),
            "source": "agent",
            "model_name": ch.model.clone().unwrap_or_default(),
            "message": "",
            "tool_calls": [call],
            "extra": { "model_provider": "claude-bridge", "derived_from": "minar file.change events" },
        }));
        step_ms.push(ch.at_ms);
        last = last.max(ch.at_ms);
        first = first.min(ch.at_ms);
    }
    for ch in input.changes.iter().filter(|c| c.model.is_none()) {
        let Some(idx) = (0..steps.len()).rev().find(|&i| steps[i]["source"] == "agent" && step_ms[i] <= ch.at_ms) else { continue };
        let call = json!({
            "tool_call_id": format!("minar-change-{}", ch.change_id),
            "function_name": "write",
            "arguments": { "file_path": ch.path, "content": ch.content },
            "extra": { "derived_from": "minar file.change event", "change_id": ch.change_id, "timestamp": iso(ch.at_ms) },
        });
        let step = steps[idx].as_object_mut().expect("step object");
        step.entry("tool_calls").or_insert_with(|| json!([])).as_array_mut().expect("calls").push(call);
        last = last.max(ch.at_ms);
    }
    // 按时间排序后重新编号（排序稳定；观察结果已挂在各自的步骤上）。
    let mut order: Vec<usize> = (0..steps.len()).collect();
    order.sort_by_key(|&i| step_ms[i]);
    let mut sorted: Vec<Value> = Vec::with_capacity(steps.len());
    for (n, &i) in order.iter().enumerate() {
        let mut s = steps[i].take();
        s["step_id"] = json!(n + 1);
        sorted.push(s);
    }
    let steps = sorted;
    let mut mk = json!({ "cwd": input.cwd, "first_at": iso(first), "last_at": iso(last) });
    if let Some(p) = &input.parent_session_id {
        mk["parent_session_id"] = json!(p);
    }
    Some(json!({
        "schema_version": SCHEMA,
        "session_id": input.session_id,
        "agent": {
            "name": "minar",
            "version": env!("HARNESS_BUILD_COMMIT"),
            "model_name": models.last().cloned().unwrap_or_default(),
            "extra": { "cwd": input.cwd, "model_provider": providers.last().cloned().unwrap_or_default(), "model_providers": providers.join(","), "models": models.join(",") },
        },
        "steps": steps,
        "extra": { "makefun": mk },
    }))
}

/// 从库里取出一个会话的导出数据：只取非 Claude 通道运行窗口里的消息。
/// Pull one session's export data: only messages inside non-Claude run windows.
pub(super) fn fetch_input(db: &Connection, root_dir: &std::path::Path, session_id: &str) -> rusqlite::Result<Option<ExportInput>> {
    let windows: Vec<(i64, i64)> = {
        let mut q = db.prepare("SELECT started_at_ms, COALESCE(ended_at_ms, 9000000000000000) FROM run WHERE session_id=?1 AND backend_id NOT LIKE 'claude%' ORDER BY started_at_ms")?;
        let rows = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        rows
    };
    let claude_windows: Vec<(i64, i64, String)> = {
        let mut q = db.prepare("SELECT started_at_ms, COALESCE(ended_at_ms, 9000000000000000), model_id FROM run WHERE session_id=?1 AND backend_id LIKE 'claude%' ORDER BY started_at_ms")?;
        let rows = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
        rows
    };
    if windows.is_empty() && claude_windows.is_empty() {
        return Ok(None);
    }
    let (parent, cwd): (Option<String>, String) = db.query_row(
        "SELECT s.parent_session_id, COALESCE(w.path_display,'') FROM session s LEFT JOIN workspace w ON w.id=s.workspace_id WHERE s.id=?1",
        [session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut rows = Vec::new();
    {
        let mut q = db.prepare(
            "SELECT m.role, COALESCE(e.at_ms,0), m.body_hash FROM message m LEFT JOIN event e ON e.event_id=m.source_event_id WHERE m.session_id=?1 AND m.role IN ('user','assistant','tool') ORDER BY m.finalized_seq",
        )?;
        let it = q.query_map([session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?;
        for item in it {
            let (role, at_ms, hash) = item?;
            if !windows.iter().any(|(a, b)| at_ms >= *a && at_ms <= *b) {
                continue;
            }
            let Ok(Some(bytes)) = harness_store::blobs::get_blob_with_conn(db, root_dir, &hash) else { continue };
            let Ok(body) = serde_json::from_slice::<Value>(&bytes) else { continue };
            rows.push(MsgRow { role, at_ms, body });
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
    let mut usage = Vec::new();
    let mut q = db.prepare("SELECT u.finalized_at_ms, u.provider_id, u.input_uncached + u.cache_read + COALESCE(u.cache_write_total,0), u.output_total, u.cache_read FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=?1 AND r.backend_id NOT LIKE 'claude%' AND u.output_total>0 ORDER BY u.finalized_at_ms, u.id")?;
    for item in q.query_map([session_id], |r| Ok(UsageRow { at_ms: r.get(0)?, provider: r.get::<_, Option<String>>(1)?.unwrap_or_default(), prompt: r.get(2)?, completion: r.get(3)?, cached: r.get(4)? }))? {
        usage.push(item?);
    }
    let mut changes = Vec::new();
    let mut q = db.prepare("SELECT at_ms, payload_json FROM event WHERE stream_id=?1 AND type='file.change' AND json_extract(payload_json,'$.phase')='applied' ORDER BY seq")?;
    let evs = q.query_map([session_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    for (at_ms, raw) in evs {
        let in_plain = windows.iter().any(|(a, b)| at_ms >= *a && at_ms <= *b);
        let model = claude_windows.iter().find(|(a, b, _)| at_ms >= *a && at_ms <= *b).map(|(_, _, m)| m.clone());
        if !in_plain && model.is_none() {
            continue;
        }
        let model = if in_plain { None } else { model };
        let Ok(p) = serde_json::from_str::<Value>(&raw) else { continue };
        let (Some(after), Some(key)) = (p["after_blake3"].as_str(), p["path_key"].as_str()) else { continue };
        let Ok(Some(bytes)) = harness_store::blobs::get_blob_with_conn(db, root_dir, after) else { continue };
        let Ok(content) = String::from_utf8(bytes) else { continue };
        let base = p["workspace_id"].as_str().unwrap_or("").replace('\\', "/");
        let path = format!("{}/{}", base.trim_end_matches('/'), key.replace('\\', "/"));
        changes.push(ChangeRow { at_ms, change_id: p["change_id"].as_str().unwrap_or("").to_owned(), path, content, model });
    }
    Ok(Some(ExportInput { session_id: session_id.to_owned(), parent_session_id: parent, cwd, rows, call_ms, call_end_ms, usage, changes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> ExportInput {
        let row = |role: &str, at_ms: i64, body: Value| MsgRow { role: role.into(), at_ms, body };
        ExportInput {
            session_id: "s1".into(),
            parent_session_id: Some("root".into()),
            cwd: "D:/w".into(),
            call_ms: HashMap::from([("call_1".to_owned(), 1_000_500)]),
            call_end_ms: HashMap::from([("call_1".to_owned(), 1_000_800)]),
            usage: vec![
                UsageRow { at_ms: 1_000_400, provider: "chatgpt".into(), prompt: 100, completion: 10, cached: 40 },
                UsageRow { at_ms: 1_004_100, provider: "ds".into(), prompt: 7, completion: 3, cached: 0 },
            ],
            changes: vec![ChangeRow { at_ms: 1_000_600, change_id: "c1".into(), path: "D:/w/repo/a.js".into(), content: "console.log(1)\n".into(), model: None }],
            rows: vec![
                row("user", 1_000_000, json!({"source":{"kind":"user"},"blocks":[{"type":"text","text":"hi"}]})),
                row("assistant", 1_000_900, json!({"id":"m1","source":{"kind":"model","provider_id":"chatgpt","model_id":"gpt-x","tier":"high"},"blocks":[
                    {"type":"reasoning","text":"think it over"},
                    {"type":"tool_use","call_id":"call_1","name":"run_code","input":{"code":"h.apply_patch('*** Begin Patch\n*** Add File: a.js\n+1\n*** End Patch')"}}]})),
                row("tool", 1_001_000, json!({"blocks":[{"type":"tool_result","call_id":"call_1","content":"ok"}]})),
                row("assistant", 1_002_000, json!({"source":{"kind":"model","provider_id":"claude-bridge","model_id":"opus"},"blocks":[{"type":"text","text":"skip me"}]})),
                row("assistant", 1_003_000, json!({"source":{"kind":"core_synthetic"},"blocks":[{"type":"text","text":"cancelled"}]})),
                row("assistant", 1_004_000, json!({"source":{"kind":"model","provider_id":"ds","model_id":"deepseek-flash"},"blocks":[{"type":"reasoning","text":"r2"},{"type":"text","text":"done"}]})),
            ],
        }
    }

    #[test]
    fn atif_structure_matches_what_the_kit_reads() {
        let v = build_atif(&input()).unwrap();
        assert_eq!(v["schema_version"], "ATIF-v1.8");
        assert_eq!(v["agent"]["name"], "minar");
        assert!(!v["agent"]["version"].as_str().unwrap().is_empty());
        assert_eq!(v["agent"]["extra"]["model_providers"], "chatgpt,ds");
        let steps = v["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3); // user, chatgpt agent, ds agent（claude 与合成消息不导出）
        for (i, s) in steps.iter().enumerate() {
            assert_eq!(s["step_id"], i + 1);
            assert!(["user", "agent"].contains(&s["source"].as_str().unwrap()));
            assert!(s["timestamp"].as_str().unwrap().ends_with('Z'));
        }
        let a = &steps[1];
        assert_eq!(a["model_name"], "gpt-x");
        assert_eq!(a["extra"]["model_provider"], "chatgpt");
        assert_eq!(a["reasoning_content"], "think it over");
        assert_eq!(a["timestamp"], "1970-01-01T00:16:40.400Z"); // 取请求完成时间
        assert_eq!(a["metrics"]["prompt_tokens"], 100);
        assert_eq!(a["metrics"]["completion_tokens"], 10);
        assert_eq!(steps[2]["metrics"]["completion_tokens"], 3);
        assert_eq!(a["observation"]["results"][0]["extra"]["timestamp"], "1970-01-01T00:16:40.800Z");
        let w = a["tool_calls"].as_array().unwrap().iter().find(|c| c["function_name"] == "write").unwrap();
        assert_eq!(w["arguments"]["file_path"], "D:/w/repo/a.js");
        assert_eq!(w["arguments"]["content"], "console.log(1)\n");
        let call = &a["tool_calls"][0];
        assert_eq!(call["tool_call_id"], "call_1");
        assert_eq!(call["function_name"], "run_code");
        assert!(call["arguments"]["code"].as_str().unwrap().contains("*** Begin Patch\n*** Add File: a.js"));
        assert_eq!(a["observation"]["results"][0]["source_call_id"], "call_1");
        assert_eq!(steps[2]["model_name"], "deepseek-flash");
        assert_eq!(v["extra"]["makefun"]["parent_session_id"], "root");
        // 时间戳不倒退
        let ts: Vec<&str> = steps.iter().map(|s| s["timestamp"].as_str().unwrap()).collect();
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn usage_is_not_guessed_when_counts_differ() {
        let mut i = input();
        i.usage.push(UsageRow { at_ms: 1_000_450, provider: "chatgpt".into(), prompt: 1, completion: 1, cached: 0 });
        let v = build_atif(&i).unwrap();
        assert!(v["steps"][1].get("metrics").is_none());
        assert!(v["steps"][2].get("metrics").is_some());
    }

    #[test]
    fn claude_only_session_exports_nothing() {
        let mut i = input();
        i.rows.retain(|r| r.body["source"]["provider_id"] == "claude-bridge");
        assert!(build_atif(&i).is_none());
    }

    #[test]
    fn iso_formats_milliseconds() {
        assert_eq!(iso(1_797_327_990_442), "2026-12-15T09:46:30.442Z");
    }
}
