//! The `h.history` helper of run_code: reads and searches the events of a session.

use super::*;
use harness_tools::ToolsError;

/// Shared run_code `h.history` handler: safe transcript search or bounded seq read within `session_id`.
pub(in crate::runtime_bridge) fn history_tool_from_store(
    store: &Store,
    session_id: &str,
    args: &Value,
) -> std::result::Result<Value, ToolsError> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or_else(|| {
        if args.get("seq").is_some() {
            "read"
        } else {
            "search"
        }
    });
    match action {
        "search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolsError::InvalidArgument("h.history search requires non-empty 'query'".into()))?;
            let mut search_params = json!({
                "session_id": session_id,
                "query": query,
            });
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                search_params["limit"] = json!(limit.clamp(1, 50));
            }
            if let Some(cursor) = args.get("cursor").and_then(Value::as_str) {
                search_params["cursor"] = json!(cursor);
            }
            // Also support before_seq / short queries cleanly via session transcript scan if query < 2 chars
            if query.chars().count() >= 2 && args.get("before_seq").is_none() {
                return crate::rpc::history::search(store, search_params)
                    .map_err(|e| ToolsError::InvalidArgument(format!("h.history search failed: {}", e.message)));
            }
            let before_seq = args.get("before_seq").and_then(Value::as_u64).unwrap_or(u64::MAX);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 50) as usize;
            let needle = query.to_lowercase();
            let sid = session_id.to_owned();
            let hits = store
                .read_with(move |c| {
                    let mut q = c.prepare(
                        "SELECT e.seq, e.type, e.at_ms, e.payload_json, m.body_hash, COALESCE(m.is_squashed, 0)
                         FROM event e
                         LEFT JOIN message m ON m.source_event_id = e.event_id AND m.session_id = e.stream_id
                         WHERE e.stream_id = ?1
                           AND e.seq < ?2
                           AND e.type IN ('input.enqueued', 'message.finalized', 'note.recorded')
                         ORDER BY e.seq DESC
                         LIMIT 500",
                    )?;
                    let mut rows = q.query((&sid, before_seq.min(i64::MAX as u64) as i64))?;
                    let mut out = Vec::new();
                    while let Some(r) = rows.next()? {
                        let seq: u64 = r.get(0)?;
                        let kind: String = r.get(1)?;
                        let at_ms: i64 = r.get(2)?;
                        let raw: String = r.get(3)?;
                        let body_hash: Option<String> = r.get(4)?;
                        let archived: bool = r.get::<_, i64>(5)? != 0;
                        let text = if let Some(hash) = body_hash {
                            harness_store::blobs::get_blob_with_conn(c, store.root_dir(), &hash)?
                                .and_then(|b| String::from_utf8(b).ok())
                                .unwrap_or(raw)
                        } else {
                            raw
                        };
                        let lower = text.to_lowercase();
                        if let Some(pos) = lower.find(&needle) {
                            let start = text.floor_char_boundary(pos.saturating_sub(60));
                            let end = text.floor_char_boundary((pos + needle.len() + 140).min(text.len()));
                            out.push(json!({
                                "seq": seq.to_string(),
                                "kind": kind,
                                "at_ms": at_ms,
                                "archived": archived,
                                "snippet": &text[start..end],
                                "offset_bytes": start,
                                "total_bytes": text.len(),
                            }));
                            if out.len() >= limit {
                                break;
                            }
                        }
                    }
                    Ok(out)
                })
                .map_err(|e| ToolsError::InvalidArgument(format!("h.history search failed: {e}")))?;
            Ok(json!({ "hits": hits }))
        }
        "read" => {
            let seq = args
                .get("seq")
                .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .filter(|&n| n > 0 && n <= i64::MAX as u64)
                .ok_or_else(|| ToolsError::InvalidArgument("h.history read requires positive integer 'seq'".into()))?;
            let offset = args.get("offset_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max_bytes = args.get("max_bytes").and_then(Value::as_u64).unwrap_or(4096).clamp(4, 32 * 1024) as usize;
            let sid = session_id.to_owned();
            let record = store
                .read_with(move |c| {
                    let mut q = c.prepare(
                        "SELECT e.seq, e.type, e.at_ms, e.payload_json, m.body_hash
                         FROM event e
                         LEFT JOIN message m ON m.source_event_id = e.event_id AND m.session_id = e.stream_id
                         WHERE e.stream_id = ?1 AND e.seq = ?2
                           AND e.type IN ('input.enqueued', 'message.finalized', 'note.recorded', 'tool.state', 'context.bridge_action')",
                    )?;
                    let mut rows = q.query((&sid, seq as i64))?;
                    let Some(r) = rows.next()? else {
                        return Ok(None);
                    };
                    let seq_val: u64 = r.get(0)?;
                    let kind: String = r.get(1)?;
                    let at_ms: i64 = r.get(2)?;
                    let raw: String = r.get(3)?;
                    let body_hash: Option<String> = r.get(4)?;
                    let resolved_hash = body_hash.or_else(|| {
                        let parsed = serde_json::from_str::<Value>(&raw).ok()?;
                        parsed
                            .pointer("/display_content_ref/blake3")
                            .or_else(|| parsed.pointer("/content_ref/blake3"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    });
                    let text = if let Some(hash) = resolved_hash {
                        harness_store::blobs::get_blob_with_conn(c, store.root_dir(), &hash)?
                            .and_then(|b| String::from_utf8(b).ok())
                            .unwrap_or(raw)
                    } else {
                        raw
                    };
                    Ok(Some((seq_val, kind, at_ms, text)))
                })
                .map_err(|e| ToolsError::InvalidArgument(format!("h.history read failed: {e}")))?;
            let Some((seq_val, kind, at_ms, text)) = record else {
                return Err(ToolsError::InvalidArgument(format!("history seq {seq} not found in session")));
            };
            if offset > text.len() || !text.is_char_boundary(offset) {
                return Err(ToolsError::InvalidArgument(format!(
                    "offset_bytes {offset} is not a valid UTF-8 boundary in 0..={}",
                    text.len()
                )));
            }
            let end = text.floor_char_boundary(offset.saturating_add(max_bytes).min(text.len()));
            let next_offset = (end < text.len()).then_some(end);
            Ok(json!({
                "seq": seq_val.to_string(),
                "kind": kind,
                "at_ms": at_ms,
                "excerpt": &text[offset..end],
                "offset_bytes": offset,
                "total_bytes": text.len(),
                "next_offset_bytes": next_offset,
            }))
        }
        other => Err(ToolsError::InvalidArgument(format!(
            "unsupported h.history action '{other}'; expected 'search' or 'read'"
        ))),
    }
}

#[cfg(test)]
mod tests;
