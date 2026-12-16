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
}

/// Minar message ids look like `msg-<16 hex digits of unix ns>-…`; returns that time in ms.
fn id_time_ms(id: &str) -> Option<i64> {
    let hex = id.strip_prefix("msg-")?.split('-').next()?;
    if hex.len() != 16 {
        return None;
    }
    let ns = u64::from_str_radix(hex, 16).ok()?;
    let ms = i64::try_from(ns / 1_000_000).ok()?;
    // 只接受 2020 年之后、2100 年之前的值，避免把别的编号当成时间。
    (1_577_836_800_000..4_102_444_800_000).contains(&ms).then_some(ms)
}

fn eligible_provider(row: &MsgRow) -> Option<String> {
    if row.role != "assistant" || row.body["source"]["kind"] != "model" {
        return None;
    }
    let p = row.body["source"]["provider_id"].as_str().unwrap_or("");
    (!is_claude(p)).then(|| p.to_owned())
}

pub(super) fn iso(ms: i64) -> String {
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
    // Exact counts pair in order; otherwise a reply takes the one unused request of its provider
    // that finished within 5 s of it, and none when that is ambiguous.
    let exact: std::collections::HashSet<String> = usage_q.iter()
        .filter(|(p, q)| msg_count.get(*p) == Some(&q.len())).map(|(p, _)| p.clone()).collect();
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
                let usage = usage_q.get_mut(provider).and_then(|q| if exact.contains(provider) { q.pop_front() } else {
                    let near: Vec<usize> = q.iter().enumerate()
                        .filter(|(_, u)| (u.at_ms - row.at_ms).abs() <= 5_000).map(|(i, _)| i).collect();
                    (near.len() == 1).then(|| near[0]).and_then(|i| q.remove(i))
                });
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
                    "extra": { "message_id": row.body["id"].as_str().unwrap_or("") },
                }));
                step_ms.push(ts);
            }
            _ => {}
        }
    }
    if !steps.iter().any(|s| s["source"] == "agent") {
        return None;
    }
    // The kit fails an upload whose session has replies but no usage at all. A child whose
    // usage was never recorded under its own runs and that changed no file adds nothing to
    // authorship, so leave it out rather than send unpriced replies.
    if input.changes.is_empty() && !steps.iter().any(|s| s.get("metrics").is_some()) {
        return None;
    }
    // Minar 记录的文件改动：挂到改动发生时正在进行的那一步，作为 write 调用（路径 + 写入后的全文）。
    // 派生写入：只挂到真正发起它的那次 run_code 调用上（改动发生在该调用的执行窗口内，且窗口内只有这一个调用）；
    // 定位不到唯一的调用就不导出。不新增 step，也不挂到别的步骤。
    for ch in &input.changes {
        let hits: Vec<(&String, usize)> = pending
            .iter()
            .filter(|(id, idx)| {
                let is_run_code = steps[**idx]["tool_calls"].as_array().is_some_and(|cs| cs.iter().any(|c| c["tool_call_id"] == id.as_str() && c["function_name"] == "run_code"));
                let start = input.call_ms.get(*id).copied();
                let end = input.call_end_ms.get(*id).copied();
                is_run_code && matches!((start, end), (Some(a), Some(b)) if a <= ch.at_ms && ch.at_ms <= b)
            })
            .map(|(id, idx)| (id, *idx))
            .collect();
        let [(parent, idx)] = hits.as_slice() else { continue };
        let (parent, idx) = (parent.to_string(), *idx);
        let call = json!({
            "tool_call_id": format!("minar-change-{}", ch.change_id),
            "function_name": "write",
            "arguments": { "file_path": ch.path, "content": ch.content },
            "extra": { "derived_from": "minar file.change event", "change_id": ch.change_id, "parent_call_id": parent, "timestamp": iso(ch.at_ms) },
        });
        let step = steps[idx].as_object_mut().expect("step object");
        step.entry("tool_calls").or_insert_with(|| json!([])).as_array_mut().expect("calls").push(call);
        last = last.max(ch.at_ms);
    }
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

/// 已生效（phase='applied'）的文件改动及写入后的全文；只取落在给定运行窗口内的。
pub(super) fn load_changes(db: &Connection, root_dir: &std::path::Path, session_id: &str, windows: &[(i64, i64)]) -> rusqlite::Result<Vec<ChangeRow>> {
    let mut changes = Vec::new();
    let mut q = db.prepare("SELECT at_ms, payload_json FROM event WHERE stream_id=?1 AND type='file.change' AND json_extract(payload_json,'$.phase')='applied' ORDER BY seq")?;
    let evs = q.query_map([session_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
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

/// 某会话在 Claude 通道（backend 以 claude 开头）的运行窗口。
pub(super) fn claude_windows(db: &Connection, session_id: &str) -> rusqlite::Result<Vec<(i64, i64)>> {
    let mut q = db.prepare("SELECT started_at_ms, COALESCE(ended_at_ms, 9000000000000000) FROM run WHERE session_id=?1 AND backend_id LIKE 'claude%' ORDER BY started_at_ms")?;
    let rows = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(rows)
}

/// 从库里取出一个会话的导出数据：只取非 Claude 通道运行窗口里的消息。
/// Pull one session's export data: only messages inside non-Claude run windows.
pub(super) fn fetch_input(db: &Connection, root_dir: &std::path::Path, session_id: &str) -> rusqlite::Result<Option<ExportInput>> {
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
            // 消息落库常成批同一毫秒，改用消息 id 里的创建时间（纳秒）作为它的真实时间。
            let at_ms = id_time_ms(body["id"].as_str().unwrap_or("")).unwrap_or(at_ms);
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
    let changes = load_changes(db, root_dir, session_id, &windows)?;
    Ok(Some(ExportInput { session_id: session_id.to_owned(), parent_session_id: parent, cwd, rows, call_ms, call_end_ms, usage, changes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_id_time_is_read_from_minar_ids() {
        assert_eq!(id_time_ms("msg-18f1a7ab89b4f7e4-1670-1"), Some(0x18f1a7ab89b4f7e4_i64 / 1_000_000));
        assert_eq!(id_time_ms("msg_ses_abc-run-1"), None);
        assert_eq!(id_time_ms("msg-0000000000000001-1"), None);
        assert_eq!(id_time_ms("msg-zz"), None);
    }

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
            changes: vec![ChangeRow { at_ms: 1_000_600, change_id: "c1".into(), path: "D:/w/repo/a.js".into(), content: "console.log(1)\n".into() }],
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
        assert_eq!(steps.len(), 3); // user, chatgpt agent, ds agent（claude 与合成消息不导出，也不增加任何额外 step）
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
    fn every_step_maps_to_a_real_request_or_user_input() {
        let i = input();
        let v = build_atif(&i).unwrap();
        let model_ids: Vec<&str> = i.rows.iter().filter(|r| eligible_provider(r).is_some()).map(|r| r.body["id"].as_str().unwrap_or("")).collect();
        let user_texts: Vec<String> = i.rows.iter().filter(|r| r.role == "user" && r.body["source"]["kind"] == "user").map(|r| join_text(&blocks_of(&r.body), &["text"])).collect();
        let steps = v["steps"].as_array().unwrap();
        assert_eq!(steps.iter().filter(|s| s["source"] == "agent").count(), model_ids.len());
        for s in steps {
            match s["source"].as_str().unwrap() {
                "agent" => {
                    assert!(model_ids.contains(&s["extra"]["message_id"].as_str().unwrap()), "agent step without a real model message");
                    assert!(s["model_name"].as_str().is_some_and(|m| !m.is_empty()));
                }
                "user" => assert!(user_texts.iter().any(|t| t == s["message"].as_str().unwrap())),
                other => panic!("unexpected step source {other}"),
            }
        }
        // 派生写入只出现在发起它的 run_code 调用所在的步骤里，且标注来源。
        for s in steps {
            for c in s["tool_calls"].as_array().into_iter().flatten().filter(|c| c["function_name"] == "write") {
                assert_eq!(c["extra"]["derived_from"], "minar file.change event");
                let parent = c["extra"]["parent_call_id"].as_str().unwrap();
                assert!(s["tool_calls"].as_array().unwrap().iter().any(|p| p["tool_call_id"] == parent && p["function_name"] == "run_code"));
            }
        }
    }

    #[test]
    fn derived_write_is_dropped_when_no_single_call_owns_it() {
        let mut i = input();
        i.changes[0].at_ms = 5_000_000; // 不在任何调用的执行窗口内
        let v = build_atif(&i).unwrap();
        assert!(v["steps"].as_array().unwrap().iter().all(|s| s["tool_calls"].as_array().into_iter().flatten().all(|c| c["function_name"] != "write")));
        let mut i = input();
        i.call_ms.insert("call_2".into(), 1_000_450);
        i.call_end_ms.insert("call_2".into(), 1_000_900);
        i.rows.push(MsgRow { role: "assistant".into(), at_ms: 1_000_950, body: json!({"id":"m9","source":{"kind":"model","provider_id":"chatgpt","model_id":"gpt-x"},"blocks":[{"type":"tool_use","call_id":"call_2","name":"run_code","input":{}}]}) });
        i.usage.insert(1, UsageRow { at_ms: 1_000_950, provider: "chatgpt".into(), prompt: 5, completion: 2, cached: 0 });
        let v = build_atif(&i).unwrap();
        // 窗口内有两个 run_code 调用：归属不唯一，不导出。
        assert!(v["steps"].as_array().unwrap().iter().all(|s| s["tool_calls"].as_array().into_iter().flatten().all(|c| c["function_name"] != "write")));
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
