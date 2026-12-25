//! What a resumed child is told of its earlier work when its own conversation cannot be restored.

use super::*;

/// 兜底摘要的字符预算：一半留给原任务，一半留给最近的进展。
/// Character budget of the fallback summary: half for the original task, half for the latest progress.
const FALLBACK_SUMMARY_CHARS: usize = 8000;
/// 兜底摘要读取的最近事件条数 / How many recent events the fallback summary reads.
const FALLBACK_RECENT_EVENTS: usize = 48;
const FALLBACK_GAP_MARKER: &str = "[… earlier entries omitted …]";

pub(crate) fn build_child_history_fallback_summary(
    store: &Store,
    child_id: &str,
    legacy_events: &[(String, String, i64)],
) -> String {
    let mut parts = Vec::new();
    let mut gap_after_first = false;
    if !legacy_events.is_empty() {
        for (etype, raw, _) in legacy_events {
            let Ok(v) = serde_json::from_str::<Value>(raw) else { continue };
            match etype.as_str() {
                "subagent.started" => {
                    if let Some(tr) = v["trigger_reason"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Trigger reason: {}", tr.chars().take(300).collect::<String>()));
                    }
                }
                "tool.state" => {
                    if let Some(b) = v["brief"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Previous task: {}", b.chars().take(800).collect::<String>()));
                    }
                    if let Some(out) = v["output"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Previous output: {}", out.chars().take(1800).collect::<String>()));
                    }
                }
                "subagent.completed" => {
                    if let Some(sum) = v["summary"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Completed summary: {}", sum.chars().take(1800).collect::<String>()));
                    }
                }
                "subagent.failed" => {
                    if let Some(err) = v["error"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Previous failure: {}", err.chars().take(600).collect::<String>()));
                    }
                }
                _ => {}
            }
        }
    } else {
        let sid = child_id.to_owned();
        // 只读首条消息（原任务）和最近若干条：子会话可能有上万条工具事件。
        // Read only the first message (the original task) and the newest entries: a child can hold tens of thousands of tool events.
        if let Ok((first, mut recent)) = store.read_with(move |c| {
            let mut first: Option<(i64, String, String)> = None;
            let mut q = c.prepare("SELECT seq, type, payload_json FROM event WHERE stream_id=?1 AND type='message.finalized' ORDER BY seq ASC LIMIT 1")?;
            let mut rs = q.query([&sid])?;
            if let Some(r) = rs.next()? {
                first = Some((r.get(0)?, r.get(1)?, r.get(2)?));
            }
            let mut recent: Vec<(i64, String, String)> = Vec::new();
            let mut q = c.prepare(
                "SELECT seq, type, payload_json FROM event WHERE stream_id=?1 AND type IN ('message.finalized','tool.state','error.recorded')
                 AND NOT (type='tool.state' AND COALESCE(json_extract(payload_json,'$.state'),'')='running')
                 ORDER BY seq DESC LIMIT ?2",
            )?;
            let mut rs = q.query((&sid, FALLBACK_RECENT_EVENTS as i64 + 1))?;
            while let Some(r) = rs.next()? {
                recent.push((r.get(0)?, r.get(1)?, r.get(2)?));
            }
            Ok((first, recent))
        }) {
            // 多取的一条只用来判断更早处是否还有内容 / The extra row only tells whether anything older exists.
            let dropped: Option<i64> = if recent.len() > FALLBACK_RECENT_EVENTS { recent.pop().map(|r| r.0) } else { None };
            recent.reverse();
            let oldest = recent.first().map(|r| r.0);
            let lead_seq = first.as_ref().map(|l| l.0);
            let lead = first.filter(|f| oldest.is_none_or(|seq| f.0 < seq));
            gap_after_first = dropped.is_some_and(|seq| lead.as_ref().is_none_or(|l| l.0 != seq));
            // 首条是派给子代理的任务，实际常有几千字，给它预算的一半；其余消息仍按 1000 字截。
            // The first message is the brief, often several thousand characters: it may take half the budget; later messages keep the 1000 cap.
            for (seq, etype, raw) in lead.into_iter().chain(recent) {
                let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
                match etype.as_str() {
                    "message.finalized" => {
                        let role = v["role"].as_str().unwrap_or("unknown");
                        let text = finalized_text(store, &v);
                        let cap = if lead_seq == Some(seq) { FALLBACK_SUMMARY_CHARS / 2 } else { 1000 };
                        if !text.trim().is_empty() {
                            parts.push(format!("[{role}] {}", fallback_excerpt(&text, cap)));
                        }
                    }
                    "tool.state" if v["state"] != "running" => {
                        let name = v["name"].as_str().unwrap_or("tool");
                        let summary = v["output"].as_str().or_else(|| v["error"].as_str()).unwrap_or("");
                        if !summary.is_empty() {
                            parts.push(format!("[tool:{name}] {}", summary.chars().take(350).collect::<String>()));
                        }
                    }
                    "error.recorded" => {
                        if let Some(msg) = v["message_key"].as_str() {
                            parts.push(format!("[error] {}", msg.chars().take(400).collect::<String>()));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fit_fallback_summary(&parts, gap_after_first, FALLBACK_SUMMARY_CHARS)
}

/// 落库的定稿消息正文在 content_ref 指向的 blob 里；只有少数事件内联 text。
/// A stored finalized message keeps its body in the content_ref blob; only some events inline the text.
pub(in crate::runtime_bridge) fn finalized_text(store: &Store, event: &Value) -> String {
    if let Some(text) = event["text"].as_str() {
        return text.to_owned();
    }
    let bytes = event["content_ref"]["blake3"].as_str().and_then(|hash| store.get_blob(hash).ok().flatten());
    let Some(bytes) = bytes else { return String::new() };
    match serde_json::from_slice::<Message>(&bytes) {
        Ok(message) => message
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Err(_) => crate::attachments::decode_text(&bytes),
    }
}

fn fallback_excerpt(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_owned();
    }
    let marker = " [… omitted …] ";
    let keep = cap - marker.chars().count();
    let mut excerpt: String = text.chars().take(keep / 2).collect();
    excerpt.push_str(marker);
    let tail = text.char_indices().rev().nth(keep - keep / 2 - 1).unwrap().0;
    excerpt.push_str(&text[tail..]);
    excerpt
}

/// 超出预算时保留首条（原任务）并从最新的往回装，中间标出省略：重开的子代理最需要知道任务是什么、上次停在哪。
/// Over budget, keep the first entry (the original task) and fill backwards from the newest, marking the cut:
/// a resumed subagent most needs the task and where the last attempt stopped.
fn fit_fallback_summary(parts: &[String], gap_after_first: bool, budget: usize) -> String {
    let chars = |s: &str| s.chars().count();
    let marker = chars(FALLBACK_GAP_MARKER) + 1;
    let Some((first, rest)) = parts.split_first() else { return String::new() };
    let gap_after_first = gap_after_first && !rest.is_empty();
    let total = parts.iter().map(|p| chars(p) + 1).sum::<usize>() - 1 + if gap_after_first { marker } else { 0 };
    let (head, tail, cut) = if total <= budget {
        (first.clone(), rest.iter().collect::<Vec<_>>(), gap_after_first)
    } else {
        let head = fallback_excerpt(first, budget / 2);
        let mut used = chars(&head) + marker;
        let mut tail = Vec::new();
        for part in rest.iter().rev() {
            let need = chars(part) + 1;
            if used + need > budget {
                break;
            }
            used += need;
            tail.push(part);
        }
        tail.reverse();
        let cut = gap_after_first || tail.len() < rest.len();
        (head, tail, cut)
    };
    let mut out = vec![head.as_str()];
    if cut {
        out.push(FALLBACK_GAP_MARKER);
    }
    out.extend(tail.into_iter().map(String::as_str));
    out.join("\n")
}
